//! Manual bounded redirect following and per-tab network client.
//!
//! `reqwest` auto-redirect stays OFF; [`NetClient::fetch_with_redirects`]
//! follows hops itself: every hop URL is re-validated, sensitive
//! headers are stripped when the origin changes, the `Cookie` header
//! is always recomputed from the jar, and following stops after
//! `limits.max_redirects`. [`TabbedNetClient`] layers per-tab cookie
//! isolation ([`super::cookie_jar::TabCookieJars`]) and the byte-bounded
//! [`super::cache::ByteLruCache`] on the same rules.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};

use browser_core::{
    CancellationToken, FetchRequest, FetchResponse, HttpMethod, ResourceLimits, TabId, Url,
};

use super::cache::ByteLruCache;
use super::cookie_jar::TabCookieJars;
use super::{
    is_sensitive_header, now_unix_ms, parse_max_age, validate_http_url, CacheEntry, HttpTransport,
    NetClient, NetError,
};

fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn redirect_target(response: &FetchResponse) -> Option<Url> {
    let location = response.header("location")?;
    response.final_url.join(location).ok()
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

fn next_request(current: &FetchRequest, response: &FetchResponse, next_url: Url) -> FetchRequest {
    let cross_origin = !same_origin(&current.url, &next_url);
    let (method, body) = match response.status {
        303 => {
            if matches!(current.method, HttpMethod::Head) {
                (HttpMethod::Head, None)
            } else {
                (HttpMethod::Get, None)
            }
        }
        301 | 302 if matches!(current.method, HttpMethod::Post) => (HttpMethod::Get, None),
        _ => (current.method.clone(), current.body.clone()),
    };
    // Entity headers describe the OLD body; when the body is dropped or
    // changed they must not survive onto the next hop.
    let body_changed = body != current.body;
    let headers: Vec<(String, String)> = current
        .headers
        .iter()
        .filter(|(name, _)| {
            if name.eq_ignore_ascii_case("cookie") {
                return false;
            }
            if body_changed
                && (name.eq_ignore_ascii_case("content-length")
                    || name.eq_ignore_ascii_case("content-type")
                    || name.eq_ignore_ascii_case("transfer-encoding"))
            {
                return false;
            }
            if cross_origin && is_sensitive_header(name) {
                return false;
            }
            true
        })
        .cloned()
        .collect();
    FetchRequest {
        url: next_url,
        method,
        headers,
        body,
    }
}

/// Who initiated a fetch. Only page-initiated fetches (scripts,
/// subresources, redirects they trigger) pass the SSRF guard;
/// user-initiated navigations are trusted to reach whatever host
/// the user asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FetchContext {
    /// Fetch started directly by the user (navigation, typed URL).
    #[default]
    UserInitiated,
    /// Fetch started by page content (script, subresource, redirect).
    PageInitiated,
}

fn ipv4_is_blocked(ip: Ipv4Addr) -> bool {
    let [a, b, c, _d] = ip.octets();
    a == 0
        || a == 10
        || a == 127
        || a >= 224
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 169 && b == 254)
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 100 && (64..=127).contains(&b))
}

/// True when `ip` is not a public unicast address: loopback,
/// private, link-local, documentation/benchmark ranges, multicast,
/// unspecified, or reserved. IPv4-mapped IPv6 addresses are judged
/// by their embedded IPv4 address.
pub(crate) fn ip_is_blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => ipv4_is_blocked(v4),
        IpAddr::V6(v6) => {
            let [s0, s1, s2, s3, s4, s5, s6, s7] = v6.segments();
            if s0 == 0 && s1 == 0 && s2 == 0 && s3 == 0 && s4 == 0 && s5 == 0xffff {
                let embedded = Ipv4Addr::new((s6 >> 8) as u8, s6 as u8, (s7 >> 8) as u8, s7 as u8);
                return ipv4_is_blocked(embedded);
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s0 & 0xffc0) == 0xfe80
                || (s0 & 0xfe00) == 0xfc00
        }
    }
}

/// SSRF guard for page-initiated fetches: rejects IP-literal targets
/// that are not public, and hostnames that resolve (any answer) to a
/// non-public address.
///
/// Residual TOCTOU race: this is a check-then-connect guard. DNS is
/// resolved here for validation, then the transport resolves again
/// when connecting, so an attacker-controlled resolver can return a
/// public answer first and a private answer at connect time (DNS
/// rebinding). The guard narrows that window but does not pin the
/// validated address; full pinning needs a connector resolve
/// override in the transport, which is deferred.
async fn validate_page_target(url: &Url, limits: &ResourceLimits) -> Result<(), NetError> {
    let Some(host) = url.host_str() else {
        return Ok(());
    };
    if host.is_empty() {
        return Ok(());
    }
    // Url::host_str returns IPv6 literals bracketed ("[::1]").
    let bare_host = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = bare_host.parse::<IpAddr>() {
        if ip_is_blocked(ip) {
            return Err(NetError::BlockedAddress(host.to_owned()));
        }
        return Ok(());
    }
    let port = match url.port_or_known_default() {
        Some(port) => port,
        None => {
            if url.scheme() == "https" {
                443
            } else {
                80
            }
        }
    };
    let dns_error = || NetError::Transport(format!("DNS resolution failed for host {host}"));
    let resolved = tokio::time::timeout(
        limits.request_timeout,
        tokio::net::lookup_host((host.to_owned(), port)),
    )
    .await;
    let addrs = match resolved {
        Ok(Ok(addrs)) => addrs,
        Ok(Err(_)) => return Err(dns_error()),
        Err(_) => return Err(NetError::Timeout(limits.request_timeout)),
    };
    let mut seen_any = false;
    for addr in addrs {
        seen_any = true;
        let ip = addr.ip();
        if ip_is_blocked(ip) {
            return Err(NetError::BlockedAddress(ip.to_string()));
        }
    }
    if !seen_any {
        return Err(dns_error());
    }
    Ok(())
}

impl NetClient {
    /// Fetches with a manual redirect loop on top of [`NetClient::fetch`].
    ///
    /// Follows at most `limits.max_redirects` hops. Every hop URL is
    /// re-validated (so `file:`/`javascript:` redirect targets are
    /// rejected), sensitive headers are stripped on cross-origin hops,
    /// and the `Cookie` header is recomputed per hop by the jar.
    ///
    /// # Errors
    /// Returns [`NetError`] per [`NetClient::fetch`], plus
    /// [`NetError::TooManyRedirects`] when the hop budget is exhausted.
    pub async fn fetch_with_redirects(
        &self,
        request: &FetchRequest,
    ) -> Result<FetchResponse, NetError> {
        self.fetch_loop(request, FetchContext::UserInitiated, None)
            .await
    }

    /// Fetches with a manual redirect loop, under an explicit
    /// [`FetchContext`]. Page-initiated fetches pass the SSRF guard
    /// on every hop before [`NetClient::fetch`] runs; its root
    /// response cache is unchanged.
    ///
    /// # Errors
    /// Returns [`NetError`] per [`NetClient::fetch`], plus
    /// [`NetError::BlockedAddress`] for page-initiated fetches to
    /// non-public addresses and [`NetError::TooManyRedirects`] when
    /// the hop budget is exhausted.
    pub async fn fetch_with_context(
        &self,
        request: &FetchRequest,
        context: FetchContext,
    ) -> Result<FetchResponse, NetError> {
        self.fetch_loop(request, context, None).await
    }

    /// Like [`NetClient::fetch_with_context`], but polls `token`
    /// before every hop and returns [`NetError::Cancelled`] when it
    /// has been cancelled.
    ///
    /// # Errors
    /// Returns [`NetError::Cancelled`] when `token` is cancelled,
    /// plus the errors of [`NetClient::fetch_with_context`].
    pub async fn fetch_with_context_cancellable(
        &self,
        request: &FetchRequest,
        context: FetchContext,
        token: &CancellationToken,
    ) -> Result<FetchResponse, NetError> {
        self.fetch_loop(request, context, Some(token)).await
    }

    async fn fetch_loop(
        &self,
        request: &FetchRequest,
        context: FetchContext,
        token: Option<&CancellationToken>,
    ) -> Result<FetchResponse, NetError> {
        let mut current = request.clone();
        let mut followed: u32 = 0;
        loop {
            if token.map(|tok| tok.is_cancelled()) == Some(true) {
                return Err(NetError::Cancelled);
            }
            validate_http_url(&current.url)?;
            if context == FetchContext::PageInitiated {
                validate_page_target(&current.url, &self.limits).await?;
            }
            let response = self.fetch(&current).await?;
            if !is_redirect_status(response.status) {
                return Ok(response);
            }
            let Some(location) = response.header("location").map(str::to_owned) else {
                return Ok(response);
            };
            if followed >= self.limits.max_redirects {
                return Err(NetError::TooManyRedirects {
                    max: self.limits.max_redirects,
                });
            }
            let Some(target) = redirect_target(&response) else {
                return Err(NetError::Transport(format!(
                    "invalid redirect Location: {location}"
                )));
            };
            validate_http_url(&target)?;
            current = next_request(&current, &response, target);
            followed = followed.saturating_add(1);
        }
    }
}

const fn cache_budget_bytes(limits: &ResourceLimits) -> usize {
    limits.max_response_bytes.saturating_mul(4)
}

/// Network client with per-tab cookie jars and a byte-bounded cache.
pub struct TabbedNetClient {
    transport: Arc<dyn HttpTransport>,
    limits: ResourceLimits,
    cache: Mutex<ByteLruCache>,
    jars: TabCookieJars,
}

impl TabbedNetClient {
    /// Creates a client. The cache budget is 4x the single-response cap.
    #[must_use]
    pub fn new(transport: Arc<dyn HttpTransport>, limits: ResourceLimits) -> Self {
        Self {
            cache: Mutex::new(ByteLruCache::new(cache_budget_bytes(&limits), limits)),
            transport,
            limits,
            jars: TabCookieJars::new(),
        }
    }

    /// Resource limits applied by this client.
    #[must_use]
    pub const fn limits(&self) -> ResourceLimits {
        self.limits
    }

    /// Drops one tab's cookies.
    pub fn clear_tab_cookies(&self, tab: TabId) {
        let _removed = self.jars.remove_tab(tab);
    }

    /// Number of tabs with cookie jars.
    #[must_use]
    pub fn tab_count(&self) -> usize {
        self.jars.tab_count()
    }

    /// Fetches for one tab: manual redirect loop with per-tab cookies,
    /// byte-bounded LRU cache (GET), timeout, and streaming-era size
    /// enforcement via the transport's accumulated-body check.
    ///
    /// # Errors
    /// Returns [`NetError`] on validation, redirect overflow,
    /// timeout, transport, or oversized-response failures.
    pub async fn fetch_for_tab(
        &self,
        tab: TabId,
        request: &FetchRequest,
    ) -> Result<FetchResponse, NetError> {
        self.fetch_for_tab_inner(tab, request, FetchContext::UserInitiated, None, None)
            .await
    }

    /// Fetches for one tab under an explicit [`FetchContext`],
    /// polling `token` before every hop ([`NetError::Cancelled`]
    /// when cancelled). Page-initiated fetches pass the SSRF guard
    /// before the cache lookup on every hop.
    ///
    /// # Errors
    /// Returns [`NetError::Cancelled`] when `token` is cancelled,
    /// plus the errors of [`TabbedNetClient::fetch_for_tab`].
    pub async fn fetch_for_tab_ctx(
        &self,
        tab: TabId,
        request: &FetchRequest,
        context: FetchContext,
        token: &CancellationToken,
    ) -> Result<FetchResponse, NetError> {
        self.fetch_for_tab_inner(tab, request, context, Some(token), None)
            .await
    }

    /// Like [`TabbedNetClient::fetch_for_tab_ctx`], but every hop must stay
    /// on `origin`'s origin. Cross-origin redirects are rejected before the
    /// target request is sent, so target cookies and credentials are never
    /// attached to the redirected hop.
    ///
    /// # Errors
    /// Returns [`NetError::CrossOriginBlocked`] for a cross-origin hop,
    /// plus the errors of [`TabbedNetClient::fetch_for_tab_ctx`].
    pub async fn fetch_for_tab_ctx_same_origin(
        &self,
        tab: TabId,
        request: &FetchRequest,
        context: FetchContext,
        token: &CancellationToken,
        origin: &Url,
    ) -> Result<FetchResponse, NetError> {
        self.fetch_for_tab_inner(tab, request, context, Some(token), Some(origin))
            .await
    }

    async fn fetch_for_tab_inner(
        &self,
        tab: TabId,
        request: &FetchRequest,
        context: FetchContext,
        token: Option<&CancellationToken>,
        allowed_origin: Option<&Url>,
    ) -> Result<FetchResponse, NetError> {
        let mut current = request.clone();
        let mut followed: u32 = 0;
        loop {
            if token.map(|tok| tok.is_cancelled()) == Some(true) {
                return Err(NetError::Cancelled);
            }
            validate_http_url(&current.url)?;
            if let Some(origin) = allowed_origin {
                if !same_origin(origin, &current.url) {
                    return Err(NetError::CrossOriginBlocked {
                        from: origin.to_string(),
                        to: current.url.to_string(),
                    });
                }
            }
            if context == FetchContext::PageInitiated {
                validate_page_target(&current.url, &self.limits).await?;
            }
            let hop_is_get = matches!(current.method, HttpMethod::Get);

            // Build the wire request before the cache lookup so the
            // `Vary` snapshot is taken from the headers actually sent.
            let mut wire = current.clone();
            wire.headers
                .retain(|(name, _)| !name.eq_ignore_ascii_case("cookie"));
            let cookie_header = self.jars.header_for(tab, &current.url);
            let sent_cookie = !cookie_header.is_empty();
            if sent_cookie {
                wire.headers.push(("Cookie".to_owned(), cookie_header));
            }
            let snapshot_headers = wire.headers.clone();

            // Cache lookup (GET only); guard released before any await.
            // A hit is a final response: `put` never stores redirects.
            let cached_entry = if hop_is_get {
                let mut cache = super::lock(&self.cache)?;
                cache.get(&current.url, &snapshot_headers, now_unix_ms())
            } else {
                None
            };
            if let Some(entry) = cached_entry {
                return Ok(FetchResponse {
                    status: entry.status,
                    headers: entry.headers,
                    body: entry.body,
                    final_url: entry.url,
                });
            }

            let raw = tokio::time::timeout(self.limits.request_timeout, self.transport.fetch(wire))
                .await
                .map_err(|_| NetError::Timeout(self.limits.request_timeout))??;

            if raw.body.len() > self.limits.max_response_bytes {
                return Err(NetError::ResponseTooLarge {
                    max: self.limits.max_response_bytes,
                });
            }

            for (name, value) in &raw.headers {
                if name.eq_ignore_ascii_case("set-cookie") {
                    self.jars.set_from_header(tab, value, &raw.final_url)?;
                }
            }

            // Never cache redirects (a hit would short-circuit the loop),
            // responses that set cookies, or responses to credentialed
            // requests — the cache is shared across tabs.
            let response_sets_cookie = raw
                .headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("set-cookie"));
            let request_has_auth = current.header("authorization").is_some();
            if hop_is_get
                && !is_redirect_status(raw.status)
                && !sent_cookie
                && !response_sets_cookie
                && !request_has_auth
            {
                let max_age = parse_max_age(&raw.headers);
                if max_age > 0 {
                    let entry = CacheEntry {
                        url: current.url.clone(),
                        status: raw.status,
                        headers: raw.headers.clone(),
                        body: raw.body.clone(),
                        stored_at_unix_ms: now_unix_ms(),
                        max_age_secs: max_age,
                    };
                    let mut cache = super::lock(&self.cache)?;
                    cache.put(entry, &snapshot_headers);
                }
            }

            let response = FetchResponse {
                status: raw.status,
                headers: raw.headers,
                body: raw.body,
                final_url: raw.final_url,
            };

            if !is_redirect_status(response.status) {
                return Ok(response);
            }
            let Some(location) = response.header("location").map(str::to_owned) else {
                return Ok(response);
            };
            if followed >= self.limits.max_redirects {
                return Err(NetError::TooManyRedirects {
                    max: self.limits.max_redirects,
                });
            }
            let Some(target) = redirect_target(&response) else {
                return Err(NetError::Transport(format!(
                    "invalid redirect Location: {location}"
                )));
            };
            validate_http_url(&target)?;
            current = next_request(&current, &response, target);
            followed = followed.saturating_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::super::mock::MockHttpTransport;
    use super::*;

    fn parse_url(text: &str) -> Option<Url> {
        Url::parse(text).ok()
    }

    fn raw(
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        final_url: &str,
    ) -> Option<super::super::RawHttpResponse> {
        parse_url(final_url).map(|parsed| super::super::RawHttpResponse {
            status,
            headers,
            body,
            final_url: parsed,
        })
    }

    fn redirect_limits() -> ResourceLimits {
        ResourceLimits {
            max_redirects: 3,
            ..ResourceLimits::default()
        }
    }

    #[tokio::test]
    async fn fetch_with_redirects_follows_chain() {
        let (Some(one), Some(two)) = (
            raw(
                301,
                vec![("Location".into(), "https://b.example/two".into())],
                Vec::new(),
                "https://a.example/one",
            ),
            raw(200, Vec::new(), b"done".to_vec(), "https://b.example/two"),
        ) else {
            return;
        };
        let mock = MockHttpTransport::new();
        mock.respond_with("https://a.example/one", one);
        mock.respond_with("https://b.example/two", two);
        let client = NetClient::new(Arc::new(mock), redirect_limits());
        let Some(start) = parse_url("https://a.example/one") else {
            return;
        };
        let result = client.fetch_with_redirects(&FetchRequest::get(start)).await;
        assert!(result.is_ok());
        if let Ok(response) = result {
            assert_eq!(response.body, b"done".to_vec());
            assert_eq!(response.final_url.to_string(), "https://b.example/two");
        }
    }

    #[tokio::test]
    async fn fetch_with_redirects_bounds_loop() {
        let (Some(to_b), Some(to_a)) = (
            raw(
                302,
                vec![("Location".into(), "https://b.example/".into())],
                Vec::new(),
                "https://a.example/",
            ),
            raw(
                302,
                vec![("Location".into(), "https://a.example/".into())],
                Vec::new(),
                "https://b.example/",
            ),
        ) else {
            return;
        };
        let mock = MockHttpTransport::new();
        mock.respond_with("https://a.example/", to_b);
        mock.respond_with("https://b.example/", to_a);
        let client = NetClient::new(Arc::new(mock), redirect_limits());
        let Some(start) = parse_url("https://a.example/") else {
            return;
        };
        let result = client.fetch_with_redirects(&FetchRequest::get(start)).await;
        assert!(matches!(result, Err(NetError::TooManyRedirects { max: 3 })));
    }

    #[tokio::test]
    async fn forbidden_schemes_rejected_before_transport() {
        let client = NetClient::new(
            Arc::new(MockHttpTransport::new()),
            ResourceLimits::default(),
        );
        let Some(file_url) = parse_url("file:///etc/passwd") else {
            return;
        };
        let result = client
            .fetch_with_redirects(&FetchRequest::get(file_url))
            .await;
        assert!(matches!(result, Err(NetError::UnsupportedScheme(_))));

        let Some(jump) = raw(
            302,
            vec![("Location".to_owned(), "file:///etc/passwd".to_owned())],
            Vec::new(),
            "https://a.example/",
        ) else {
            return;
        };
        let mock = MockHttpTransport::new();
        mock.respond_with("https://a.example/", jump);
        let client = NetClient::new(Arc::new(mock), ResourceLimits::default());
        let Some(start) = parse_url("https://a.example/") else {
            return;
        };
        let result = client.fetch_with_redirects(&FetchRequest::get(start)).await;
        assert!(matches!(result, Err(NetError::UnsupportedScheme(_))));
    }

    #[tokio::test]
    async fn oversize_body_rejected() {
        let Some(big) = raw(200, Vec::new(), vec![b'x'; 100], "https://a.example/") else {
            return;
        };
        let mock = MockHttpTransport::new();
        mock.respond_with("https://a.example/", big);
        let limits = ResourceLimits {
            max_response_bytes: 10,
            ..ResourceLimits::default()
        };
        let client = NetClient::new(Arc::new(mock), limits);
        let Some(start) = parse_url("https://a.example/") else {
            return;
        };
        let result = client.fetch_with_redirects(&FetchRequest::get(start)).await;
        assert!(matches!(
            result,
            Err(NetError::ResponseTooLarge { max: 10 })
        ));
    }

    fn fake_response(status: u16, url_text: &str) -> Option<FetchResponse> {
        parse_url(url_text).map(|url| FetchResponse {
            status,
            headers: Vec::new(),
            body: Vec::new(),
            final_url: url,
        })
    }

    #[test]
    fn next_request_strips_sensitive_cross_origin() {
        let (Some(from), Some(cross), Some(same)) = (
            parse_url("https://a.example/form"),
            parse_url("https://other.example/next"),
            parse_url("https://a.example/next"),
        ) else {
            return;
        };
        let current = FetchRequest {
            url: from.clone(),
            method: HttpMethod::Post,
            headers: vec![
                ("Authorization".to_owned(), "Bearer x".to_owned()),
                ("Cookie".to_owned(), "sid=1".to_owned()),
                ("Content-Length".to_owned(), "3".to_owned()),
                ("Content-Type".to_owned(), "text/plain".to_owned()),
                ("X-Keep".to_owned(), "1".to_owned()),
            ],
            body: Some(vec![1, 2, 3]),
        };

        // Cross-origin 302: Authorization+Cookie stripped, POST->GET.
        let (Some(resp302), Some(resp307_same)) = (
            fake_response(302, "https://a.example/form"),
            fake_response(307, "https://a.example/form"),
        ) else {
            return;
        };
        let next = next_request(&current, &resp302, cross);
        assert_eq!(next.method, HttpMethod::Get);
        assert!(next.body.is_none());
        assert!(next.header("authorization").is_none());
        assert!(next.header("cookie").is_none());
        // Body dropped: stale entity headers must not survive.
        assert!(next.header("content-length").is_none());
        assert!(next.header("content-type").is_none());
        assert_eq!(next.header("x-keep"), Some("1"));

        // Same-origin 307: method/body/Authorization preserved, Cookie dropped.
        let next = next_request(&current, &resp307_same, same);
        assert_eq!(next.method, HttpMethod::Post);
        assert_eq!(next.body, Some(vec![1, 2, 3]));
        assert!(next.header("authorization").is_some());
        assert!(next.header("cookie").is_none());
        // Body preserved: entity headers describe it correctly, keep them.
        assert_eq!(next.header("content-length"), Some("3"));
        let _ = from;
    }

    /// Transport double that records requests and replays a queue.
    struct RecordingTransport {
        requests: Mutex<Vec<FetchRequest>>,
        queue: Mutex<VecDeque<super::super::RawHttpResponse>>,
    }

    impl RecordingTransport {
        fn new(responses: Vec<super::super::RawHttpResponse>) -> Self {
            Self {
                requests: Mutex::new(Vec::new()),
                queue: Mutex::new(responses.into()),
            }
        }

        fn recorded(&self) -> Vec<FetchRequest> {
            match self.requests.lock() {
                Ok(requests) => requests.clone(),
                Err(_) => Vec::new(),
            }
        }
    }

    impl HttpTransport for RecordingTransport {
        fn fetch<'a>(
            &'a self,
            request: FetchRequest,
        ) -> super::super::BoxFuture<'a, Result<super::super::RawHttpResponse, NetError>> {
            Box::pin(async move {
                if let Ok(mut requests) = self.requests.lock() {
                    requests.push(request);
                }
                let next = match self.queue.lock() {
                    Ok(mut queue) => queue.pop_front(),
                    Err(_) => None,
                };
                match next {
                    Some(response) => Ok(response),
                    None => Err(NetError::Transport("no canned response".to_owned())),
                }
            })
        }
    }

    #[tokio::test]
    async fn tabbed_client_isolates_cookies() {
        let parts = (
            raw(
                200,
                vec![("Set-Cookie".into(), "sid=one; Path=/".into())],
                b"s1".to_vec(),
                "https://example.com/set",
            ),
            raw(200, Vec::new(), b"p1".to_vec(), "https://example.com/page"),
            raw(200, Vec::new(), b"p2".to_vec(), "https://example.com/page"),
            raw(
                200,
                vec![("Set-Cookie".into(), "sid=two; Path=/".into())],
                b"s2".to_vec(),
                "https://example.com/set",
            ),
            raw(200, Vec::new(), b"p3".to_vec(), "https://example.com/page"),
            raw(200, Vec::new(), b"p4".to_vec(), "https://example.com/page"),
        );
        let (Some(r1), Some(r2), Some(r3), Some(r4), Some(r5), Some(r6)) = parts else {
            return;
        };
        let transport = Arc::new(RecordingTransport::new(vec![r1, r2, r3, r4, r5, r6]));
        let client = TabbedNetClient::new(transport.clone(), ResourceLimits::default());
        let tab_a = TabId::new(1);
        let tab_b = TabId::new(2);
        let (Some(set_url), Some(page_url)) = (
            parse_url("https://example.com/set"),
            parse_url("https://example.com/page"),
        ) else {
            return;
        };

        assert!(client
            .fetch_for_tab(tab_a, &FetchRequest::get(set_url.clone()))
            .await
            .is_ok());
        assert!(client
            .fetch_for_tab(tab_a, &FetchRequest::get(page_url.clone()))
            .await
            .is_ok());
        assert!(client
            .fetch_for_tab(tab_b, &FetchRequest::get(page_url.clone()))
            .await
            .is_ok());
        assert!(client
            .fetch_for_tab(tab_b, &FetchRequest::get(set_url))
            .await
            .is_ok());
        assert!(client
            .fetch_for_tab(tab_a, &FetchRequest::get(page_url.clone()))
            .await
            .is_ok());
        assert!(client
            .fetch_for_tab(tab_b, &FetchRequest::get(page_url))
            .await
            .is_ok());

        let recorded = transport.recorded();
        assert_eq!(recorded.len(), 6);
        if let Some(second) = recorded.get(1) {
            assert_eq!(second.header("cookie"), Some("sid=one"));
        }
        if let Some(third) = recorded.get(2) {
            assert_eq!(third.header("cookie"), None);
        }
        if let Some(fifth) = recorded.get(4) {
            assert_eq!(fifth.header("cookie"), Some("sid=one"));
        }
        if let Some(sixth) = recorded.get(5) {
            assert_eq!(sixth.header("cookie"), Some("sid=two"));
        }
        assert_eq!(client.tab_count(), 2);
        client.clear_tab_cookies(tab_a);
        assert_eq!(client.tab_count(), 1);
    }

    #[tokio::test]
    async fn tabbed_redirect_not_cached_as_final() {
        // 301 with max-age must NOT be cached as a final response: a
        // repeat fetch must re-follow the redirect, not return the 301.
        let redirect_headers = || {
            vec![
                ("Location".to_owned(), "/target".to_owned()),
                ("Cache-Control".to_owned(), "max-age=60".to_owned()),
            ]
        };
        let parts = (
            raw(
                301,
                redirect_headers(),
                Vec::new(),
                "https://example.com/old",
            ),
            raw(
                200,
                Vec::new(),
                b"target".to_vec(),
                "https://example.com/target",
            ),
            raw(
                301,
                redirect_headers(),
                Vec::new(),
                "https://example.com/old",
            ),
            raw(
                200,
                Vec::new(),
                b"target".to_vec(),
                "https://example.com/target",
            ),
        );
        let (Some(r1), Some(r2), Some(r3), Some(r4)) = parts else {
            return;
        };
        let transport = Arc::new(RecordingTransport::new(vec![r1, r2, r3, r4]));
        let client = TabbedNetClient::new(transport.clone(), ResourceLimits::default());
        let Some(old_url) = parse_url("https://example.com/old") else {
            return;
        };
        for _ in 0..2 {
            let result = client
                .fetch_for_tab(TabId::new(1), &FetchRequest::get(old_url.clone()))
                .await;
            assert!(result.is_ok());
            if let Ok(response) = result {
                assert_eq!(response.status, 200);
                assert_eq!(response.body, b"target".to_vec());
            }
        }
        // Both fetches hit the transport for both hops.
        assert_eq!(transport.recorded().len(), 4);
    }

    #[tokio::test]
    async fn same_origin_fetch_blocks_cross_origin_redirect_before_second_hop() {
        let Some(redirect) = raw(
            302,
            vec![("Location".to_owned(), "https://evil.test/target".to_owned())],
            Vec::new(),
            "https://example.com/start",
        ) else {
            return;
        };
        let transport = Arc::new(RecordingTransport::new(vec![redirect]));
        let client = TabbedNetClient::new(transport.clone(), ResourceLimits::default());
        let Some(start) = parse_url("https://example.com/start") else {
            return;
        };
        let origin = start.clone();
        let token = CancellationToken::new();
        let result = client
            .fetch_for_tab_ctx_same_origin(
                TabId::new(1),
                &FetchRequest::get(start),
                FetchContext::PageInitiated,
                &token,
                &origin,
            )
            .await;
        assert!(matches!(result, Err(NetError::CrossOriginBlocked { .. })));
        assert_eq!(transport.recorded().len(), 1);
    }

    #[tokio::test]
    async fn page_initiated_blocks_loopback_literal() {
        let Some(ok_response) = raw(200, Vec::new(), b"x".to_vec(), "http://127.0.0.1:9/x") else {
            return;
        };
        let mock = MockHttpTransport::new();
        mock.respond_with("http://127.0.0.1:9/x", ok_response);
        let client = NetClient::new(Arc::new(mock), ResourceLimits::default());
        let Some(start) = parse_url("http://127.0.0.1:9/x") else {
            return;
        };
        let blocked = client
            .fetch_with_context(
                &FetchRequest::get(start.clone()),
                FetchContext::PageInitiated,
            )
            .await;
        assert!(matches!(blocked, Err(NetError::BlockedAddress(_))));
        // Control: the same fetch as user-initiated reaches the mock.
        let allowed = client
            .fetch_with_context(&FetchRequest::get(start), FetchContext::UserInitiated)
            .await;
        assert!(allowed.is_ok());
    }

    #[tokio::test]
    async fn redirect_to_private_blocked() {
        // First hop is a public IP literal so the page-initiated
        // guard passes without DNS; the redirect target is private.
        let Some(redirect) = raw(
            301,
            vec![("Location".to_owned(), "http://10.0.0.1/".to_owned())],
            Vec::new(),
            "http://8.8.8.8/",
        ) else {
            return;
        };
        let mock = MockHttpTransport::new();
        mock.respond_with("http://8.8.8.8/", redirect);
        let client = NetClient::new(Arc::new(mock), ResourceLimits::default());
        let Some(start) = parse_url("http://8.8.8.8/") else {
            return;
        };
        let result = client
            .fetch_with_context(&FetchRequest::get(start), FetchContext::PageInitiated)
            .await;
        assert!(matches!(result, Err(NetError::BlockedAddress(_))));
    }

    #[tokio::test]
    async fn ipv6_loopback_blocked() {
        let Some(ok_response) = raw(200, Vec::new(), b"x".to_vec(), "http://[::1]:9/x") else {
            return;
        };
        let mock = MockHttpTransport::new();
        mock.respond_with("http://[::1]:9/x", ok_response);
        let client = NetClient::new(Arc::new(mock), ResourceLimits::default());
        let Some(start) = parse_url("http://[::1]:9/x") else {
            return;
        };
        let result = client
            .fetch_with_context(&FetchRequest::get(start), FetchContext::PageInitiated)
            .await;
        assert!(matches!(result, Err(NetError::BlockedAddress(_))));
    }

    #[tokio::test]
    async fn page_initiated_blocks_cgnat_metadata() {
        let Some(ok_response) = raw(200, Vec::new(), b"x".to_vec(), "http://100.100.100.200/x")
        else {
            return;
        };
        let mock = MockHttpTransport::new();
        mock.respond_with("http://100.100.100.200/x", ok_response);
        let client = NetClient::new(Arc::new(mock), ResourceLimits::default());
        let Some(start) = parse_url("http://100.100.100.200/x") else {
            return;
        };
        let result = client
            .fetch_with_context(&FetchRequest::get(start), FetchContext::PageInitiated)
            .await;
        assert!(matches!(result, Err(NetError::BlockedAddress(_))));
    }

    #[tokio::test]
    async fn cancelled_token_aborts_before_fetch() {
        let Some(ok_response) = raw(200, Vec::new(), b"x".to_vec(), "https://example.com/x") else {
            return;
        };
        let mock = MockHttpTransport::new();
        mock.respond_with("https://example.com/x", ok_response);
        let client = TabbedNetClient::new(Arc::new(mock), ResourceLimits::default());
        let Some(start) = parse_url("https://example.com/x") else {
            return;
        };
        let token = CancellationToken::new();
        token.cancel();
        let result = client
            .fetch_for_tab_ctx(
                TabId::new(1),
                &FetchRequest::get(start),
                FetchContext::UserInitiated,
                &token,
            )
            .await;
        assert!(matches!(result, Err(NetError::Cancelled)));
    }
}
