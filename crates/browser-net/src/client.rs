//! Manual bounded redirect following and per-tab network client.
//!
//! `reqwest` auto-redirect stays OFF; [`NetClient::fetch_with_redirects`]
//! follows hops itself: every hop URL is re-validated, sensitive
//! headers are stripped when the origin changes, the `Cookie` header
//! is always recomputed from the jar, and following stops after
//! `limits.max_redirects`. [`TabbedNetClient`] layers per-tab cookie
//! isolation ([`super::cookie_jar::TabCookieJars`]) and the byte-bounded
//! [`super::cache::ByteLruCache`] on the same rules.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use browser_core::{
    CancellationToken, CspPolicy, DownloadEvent, DownloadId, DownloadObserver, DownloadProgress,
    DownloadRequest, FetchRequest, FetchResponse, HttpMethod, Origin, ResourceLimits, TabId,
    TabMode, Url,
};
use futures_util::StreamExt;

use super::blocker::{BlockerResource, HostBlocker};
use super::cache::ByteLruCache;
use super::cookie_jar::TabCookieJars;
use super::cors::{
    build_preflight_request, cors_check_preflight, cors_check_response, is_simple_request,
    requested_header_names, serialize_origin, CorsError, CredentialsMode,
};
use super::csp::{parse_csp_headers, CspChecker};
use super::download::{
    next_download_id, response_filename, DownloadTarget, ProgressThrottle, StreamingHttpTransport,
    StreamingResponse,
};
use super::hsts::HstsStore;
use super::{
    is_sensitive_header, now_unix_ms, parse_max_age, validate_http_url, CacheEntry, HttpTransport,
    NetClient, NetError,
};

/// Maps a CORS policy rejection onto the network error type.
fn cors_blocked(error: CorsError) -> NetError {
    NetError::Transport(format!("CORS blocked: {error}"))
}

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
            let embedded = |hi: u16, lo: u16| {
                Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8)
            };
            // IPv4-mapped (::ffff:0:0/96) and IPv4-compatible (::/96).
            if s0 == 0
                && s1 == 0
                && s2 == 0
                && s3 == 0
                && s4 == 0
                && (s5 == 0 || s5 == 0xffff)
                && ipv4_is_blocked(embedded(s6, s7))
            {
                return true;
            }
            // 6to4: 2002:<ipv4>::/16.
            if s0 == 0x2002 && ipv4_is_blocked(embedded(s1, s2)) {
                return true;
            }
            // NAT64: 64:ff9b::/96.
            if s0 == 0x0064
                && s1 == 0xff9b
                && s2 == 0
                && s3 == 0
                && s4 == 0
                && s5 == 0
                && ipv4_is_blocked(embedded(s6, s7))
            {
                return true;
            }
            // Teredo: 2001:0::/32, client IPv4 is the last 32 bits XOR 0xffffffff.
            if s0 == 0x2001 && s1 == 0 {
                let client = (!((u32::from(s6) << 16) | u32::from(s7))).to_be_bytes();
                if ipv4_is_blocked(Ipv4Addr::new(client[0], client[1], client[2], client[3])) {
                    return true;
                }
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
/// The validated addresses are returned to the caller and passed to the
/// transport through `fetch_pinned`/`fetch_stream_pinned`. The production
/// `ReqwestTransport` pins them with `resolve_to_addrs`, closing the DNS
/// rebinding window. A custom transport that ignores the default pinned
/// methods would still have the check-then-connect race.
async fn validate_page_target(
    url: &Url,
    limits: &ResourceLimits,
) -> Result<Vec<SocketAddr>, NetError> {
    let Some(host) = url.host_str() else {
        return Ok(Vec::new());
    };
    if host.is_empty() {
        return Ok(Vec::new());
    }
    let port = url
        .port_or_known_default()
        .unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
    // Url::host_str returns IPv6 literals bracketed ("[::1]").
    let bare_host = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = bare_host.parse::<IpAddr>() {
        if ip_is_blocked(ip) {
            return Err(NetError::BlockedAddress(host.to_owned()));
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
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
    let mut pinned = Vec::new();
    for addr in addrs {
        if ip_is_blocked(addr.ip()) {
            return Err(NetError::BlockedAddress(addr.ip().to_string()));
        }
        pinned.push(addr);
    }
    if pinned.is_empty() {
        return Err(dns_error());
    }
    Ok(pinned)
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
            let pinned = if context == FetchContext::PageInitiated {
                validate_page_target(&current.url, &self.limits).await?
            } else {
                Vec::new()
            };
            let response = if pinned.is_empty() {
                self.fetch(&current).await?
            } else {
                self.fetch_pinned(&current, pinned).await?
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

const fn cache_budget_bytes(limits: &ResourceLimits) -> usize {
    limits.max_response_bytes.saturating_mul(4)
}

/// Network client with per-tab cookie jars and a byte-bounded cache.
pub struct TabbedNetClient {
    transport: Arc<dyn HttpTransport>,
    stream_transport: Mutex<Option<Arc<dyn StreamingHttpTransport>>>,
    limits: ResourceLimits,
    cache: Mutex<ByteLruCache>,
    jars: TabCookieJars,
    tab_modes: Mutex<BTreeMap<TabId, TabMode>>,
    private_caches: Mutex<BTreeMap<TabId, ByteLruCache>>,
    hsts: Mutex<HstsStore>,
    blocker: Mutex<HostBlocker>,
    csp_policies: Mutex<BTreeMap<TabId, (Origin, Vec<CspPolicy>)>>,
    tab_generations: Mutex<BTreeMap<TabId, u64>>,
}

impl TabbedNetClient {
    /// Creates a client. The cache budget is 4x the single-response cap.
    #[must_use]
    pub fn new(transport: Arc<dyn HttpTransport>, limits: ResourceLimits) -> Self {
        Self {
            cache: Mutex::new(ByteLruCache::new(cache_budget_bytes(&limits), limits)),
            transport,
            stream_transport: Mutex::new(None),
            limits,
            jars: TabCookieJars::new(),
            tab_modes: Mutex::new(BTreeMap::new()),
            private_caches: Mutex::new(BTreeMap::new()),
            hsts: Mutex::new(HstsStore::new(super::hsts::MAX_HSTS_ENTRIES)),
            blocker: Mutex::new(HostBlocker::new()),
            csp_policies: Mutex::new(BTreeMap::new()),
            tab_generations: Mutex::new(BTreeMap::new()),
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

    /// Registers a tab's privacy mode. A [`TabMode::Private`] tab gets
    /// its own RAM-only [`ByteLruCache`] (never the shared cache), so
    /// closing it discards everything it fetched.
    pub fn open_tab(&self, tab: TabId, mode: TabMode) {
        let previous = match self.tab_modes.lock() {
            Ok(mut modes) => modes.insert(tab, mode).unwrap_or_default(),
            Err(_) => TabMode::Normal,
        };
        // A mode switch must not carry cookies across the boundary:
        // normal-mode cookies would otherwise be sent by a private
        // tab (and vice versa), defeating the isolation. Unregistered
        // tabs read as Normal, matching `tab_mode`.
        if previous != mode {
            let _removed = self.jars.remove_tab(tab);
        }
        match mode {
            TabMode::Private => {
                if let Ok(mut caches) = self.private_caches.lock() {
                    let limits = self.limits;
                    caches
                        .entry(tab)
                        .or_insert_with(|| ByteLruCache::new(cache_budget_bytes(&limits), limits));
                }
            }
            TabMode::Normal => {
                self.drop_private_cache(tab);
            }
        }
    }

    fn drop_private_cache(&self, tab: TabId) {
        if let Ok(mut caches) = self.private_caches.lock() {
            if let Some(mut cache) = caches.remove(&tab) {
                cache.clear();
            }
        }
    }

    /// Privacy mode of `tab`; unregistered tabs are normal.
    #[must_use]
    pub fn tab_mode(&self, tab: TabId) -> TabMode {
        match self.tab_modes.lock() {
            Ok(modes) => modes.get(&tab).copied().unwrap_or_default(),
            // Fail closed: a poisoned mode map must not silently
            // downgrade a private tab to shared/disk state.
            Err(_) => TabMode::Private,
        }
    }

    /// Current generation of `tab` (bumped on close). Fetches snapshot
    /// it so late completions from a closed tab cannot resurrect
    /// cookies or cache entries.
    fn tab_generation(&self, tab: TabId) -> u64 {
        match self.tab_generations.lock() {
            Ok(generations) => generations.get(&tab).copied().unwrap_or(0),
            Err(_) => 0,
        }
    }

    /// Closes a tab: clears and drops its cookie jar and private cache,
    /// leaving no residual data behind. Returns true when anything was
    /// removed. Cancel in-flight fetches (via their
    /// [`CancellationToken`]) before closing when a late response must
    /// not re-create the tab's jar.
    pub fn close_tab(&self, tab: TabId) -> bool {
        let cookies_removed = self.jars.remove_tab(tab);
        let cache_removed = match self.private_caches.lock() {
            Ok(mut caches) => match caches.remove(&tab) {
                Some(mut cache) => {
                    cache.clear();
                    true
                }
                None => false,
            },
            Err(_) => false,
        };
        let mode_removed = match self.tab_modes.lock() {
            Ok(mut modes) => modes.remove(&tab).is_some(),
            Err(_) => false,
        };
        if let Ok(mut blocker) = self.blocker.lock() {
            blocker.clear_tab(tab);
        }
        let csp_removed = match self.csp_policies.lock() {
            Ok(mut policies) => policies.remove(&tab).is_some(),
            Err(_) => false,
        };
        if let Ok(mut generations) = self.tab_generations.lock() {
            let next = generations
                .get(&tab)
                .copied()
                .unwrap_or(0)
                .saturating_add(1);
            generations.insert(tab, next);
        }
        cookies_removed || cache_removed || mode_removed || csp_removed
    }

    /// Enables or disables the tracker blocker for all tabs (Fase 9).
    pub fn set_blocker_global_enabled(&self, enabled: bool) {
        if let Ok(mut blocker) = self.blocker.lock() {
            blocker.set_global_enabled(enabled);
        }
    }

    /// Enables or disables the tracker blocker for one tab (Fase 9).
    pub fn set_blocker_tab_enabled(&self, tab: TabId, enabled: bool) {
        if let Ok(mut blocker) = self.blocker.lock() {
            blocker.set_tab_enabled(tab, enabled);
        }
    }

    /// Whether the tracker blocker applies to `tab` (Fase 9).
    #[must_use]
    pub fn blocker_enabled_for(&self, tab: TabId) -> bool {
        match self.blocker.lock() {
            Ok(blocker) => blocker.is_enabled_for(tab),
            Err(_) => true,
        }
    }

    /// Number of live HSTS entries (Fase 9; exposed for tests).
    #[must_use]
    pub fn hsts_len(&self) -> usize {
        self.hsts.lock().map_or(0, |store| store.len())
    }

    /// CSP policies captured for `tab`'s current document, with the
    /// document origin (Fase 9). `None` when the document sent no
    /// policy or the tab is unknown.
    #[must_use]
    pub fn csp_for_tab(&self, tab: TabId) -> Option<(Origin, Vec<CspPolicy>)> {
        match self.csp_policies.lock() {
            Ok(policies) => policies.get(&tab).cloned(),
            // Fail closed on a poisoned map: deny every connect/script
            // rather than silently dropping the stored policy.
            Err(_) => Some((
                Origin {
                    scheme: "https".to_owned(),
                    host: String::new(),
                    port: 443,
                },
                vec![CspPolicy {
                    directives: BTreeMap::from([(
                        browser_core::CspDirective::DefaultSrc,
                        vec!["'none'".to_owned()],
                    )]),
                }],
            )),
        }
    }

    /// Replaces `tab`'s captured CSP policies from a navigation
    /// response (Fase 9). A response without CSP headers clears any
    /// previous policy, matching a fresh document.
    fn store_csp(&self, tab: TabId, response: &FetchResponse) {
        let Some(origin) = Origin::from_url(&response.final_url) else {
            return;
        };
        let values: Vec<&str> = response
            .headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("content-security-policy"))
            .map(|(_, value)| value.as_str())
            .collect();
        let policies = parse_csp_headers(values.iter().copied());
        if let Ok(mut stored) = self.csp_policies.lock() {
            if policies.is_empty() {
                stored.remove(&tab);
            } else {
                stored.insert(tab, (origin, policies));
            }
        }
    }

    /// Number of entries held by `tab`'s private cache (0 for normal
    /// tabs). Exposed for lifecycle tests.
    #[must_use]
    pub fn private_cache_len(&self, tab: TabId) -> usize {
        match self.private_caches.lock() {
            Ok(caches) => caches.get(&tab).map_or(0, ByteLruCache::len),
            Err(_) => 0,
        }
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

    /// Configures the streaming transport used by
    /// [`TabbedNetClient::download_for_tab`]. Downloads fail with
    /// [`NetError::Transport`] until one is set.
    pub fn set_streaming_transport(&self, transport: Arc<dyn StreamingHttpTransport>) {
        if let Ok(mut slot) = self.stream_transport.lock() {
            *slot = Some(transport);
        }
    }

    /// Downloads a response body for `tab` to disk as it streams.
    ///
    /// The body is written chunk by chunk to a temporary file in
    /// `request.directory`, progress is throttled to one event per
    /// 64 KiB or 100 ms, and the file is renamed to a sanitized,
    /// collision-free final name. Requires
    /// [`TabbedNetClient::set_streaming_transport`].
    ///
    /// # Errors
    /// Returns [`NetError::Cancelled`] when `token` is cancelled (the
    /// temporary file is removed), [`NetError::ResponseTooLarge`]
    /// beyond `limits.max_response_bytes`, and transport or validation
    /// errors otherwise.
    pub async fn download_for_tab(
        &self,
        tab: TabId,
        request: &DownloadRequest,
        observer: &mut dyn DownloadObserver,
        token: &CancellationToken,
    ) -> Result<PathBuf, NetError> {
        self.download_for_tab_ctx(
            tab,
            request,
            FetchContext::UserInitiated,
            None,
            observer,
            token,
        )
        .await
    }

    /// Page-triggered download: [`FetchContext::PageInitiated`] (SSRF
    /// guard on every hop) with redirects pinned to the download URL's
    /// origin.
    ///
    /// # Errors
    /// Returns the errors of [`TabbedNetClient::download_for_tab_ctx`].
    pub async fn download_for_tab_page(
        &self,
        tab: TabId,
        request: &DownloadRequest,
        observer: &mut dyn DownloadObserver,
        token: &CancellationToken,
    ) -> Result<PathBuf, NetError> {
        self.download_for_tab_ctx(
            tab,
            request,
            FetchContext::PageInitiated,
            Some(&request.url),
            observer,
            token,
        )
        .await
    }

    /// Like [`TabbedNetClient::download_for_tab`] under an explicit
    /// [`FetchContext`]. `allowed_origin` pins every hop (including
    /// redirects) to one origin before the request is sent.
    ///
    /// # Errors
    /// Returns the errors of [`TabbedNetClient::download_for_tab`] plus
    /// [`NetError::CrossOriginBlocked`] for a cross-origin hop.
    pub async fn download_for_tab_ctx(
        &self,
        tab: TabId,
        request: &DownloadRequest,
        context: FetchContext,
        allowed_origin: Option<&Url>,
        observer: &mut dyn DownloadObserver,
        token: &CancellationToken,
    ) -> Result<PathBuf, NetError> {
        let transport = match self.stream_transport.lock() {
            Ok(slot) => slot.clone(),
            Err(_) => None,
        };
        let Some(transport) = transport else {
            return Err(NetError::Transport(
                "no streaming transport configured for downloads".to_owned(),
            ));
        };
        let id = next_download_id();
        let outcome = self
            .download_loop(
                transport.as_ref(),
                id,
                tab,
                request,
                context,
                allowed_origin,
                observer,
                token,
            )
            .await;
        if let Err(error) = &outcome {
            match error {
                NetError::Cancelled => observer.on_event(&DownloadEvent::Cancelled { id }),
                other => observer.on_event(&DownloadEvent::Failed {
                    id,
                    message: other.to_string(),
                }),
            }
        }
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_loop(
        &self,
        transport: &dyn StreamingHttpTransport,
        id: DownloadId,
        tab: TabId,
        request: &DownloadRequest,
        context: FetchContext,
        allowed_origin: Option<&Url>,
        observer: &mut dyn DownloadObserver,
        token: &CancellationToken,
    ) -> Result<PathBuf, NetError> {
        let generation = self.tab_generation(tab);
        let csp_snapshot = if context == FetchContext::PageInitiated {
            self.csp_for_tab(tab)
        } else {
            None
        };
        let mut current_url = request.url.clone();
        let mut followed: u32 = 0;
        loop {
            if token.is_cancelled() {
                return Err(NetError::Cancelled);
            }
            validate_http_url(&current_url)?;
            if let Some(origin) = allowed_origin {
                if !same_origin(origin, &current_url) {
                    return Err(NetError::CrossOriginBlocked {
                        from: origin.to_string(),
                        to: current_url.to_string(),
                    });
                }
            }
            if current_url.scheme() == "http" {
                if let Ok(store) = self.hsts.lock() {
                    if let Some(upgraded) = store.upgrade_url(&current_url, now_unix_ms()) {
                        current_url = upgraded;
                    }
                }
            }
            let mut pinned = Vec::new();
            if context == FetchContext::PageInitiated {
                let blocked = match self.blocker.lock() {
                    Ok(blocker) => {
                        blocker.should_block(tab, &current_url, BlockerResource::Subresource)
                    }
                    Err(_) => true,
                };
                if blocked {
                    return Err(NetError::Transport(format!(
                        "blocked by tracker blocker: {}",
                        current_url.host_str().unwrap_or("")
                    )));
                }
                if let Some((doc_origin, policies)) = &csp_snapshot {
                    let checker = CspChecker::new(policies, doc_origin);
                    if !checker.allows_connect(&current_url) {
                        return Err(NetError::Transport(format!(
                            "blocked by CSP connect-src: {}",
                            current_url.host_str().unwrap_or("")
                        )));
                    }
                }
                pinned = validate_page_target(&current_url, &self.limits).await?;
            }
            let mut wire = FetchRequest::get(current_url.clone());
            let cookie_header = self.jars.header_for(tab, &current_url);
            if !cookie_header.is_empty() {
                wire.headers.push(("Cookie".to_owned(), cookie_header));
            }
            let response = tokio::time::timeout(
                self.limits.request_timeout,
                if pinned.is_empty() {
                    transport.fetch_stream(wire)
                } else {
                    transport.fetch_stream_pinned(wire, pinned)
                },
            )
            .await
            .map_err(|_| NetError::Timeout(self.limits.request_timeout))??;
            // The tab may have been closed while this hop was in flight;
            // drop every side effect for the stale generation.
            if self.tab_generation(tab) != generation {
                return Err(NetError::Cancelled);
            }
            for (name, value) in &response.headers {
                if name.eq_ignore_ascii_case("set-cookie") {
                    self.jars.set_from_header(tab, value, &response.final_url)?;
                }
            }
            if let Ok(mut store) = self.hsts.lock() {
                store.observe_headers(&response.final_url, &response.headers, now_unix_ms());
            }
            if !is_redirect_status(response.status) {
                if !(200..=299).contains(&response.status) {
                    return Err(NetError::Transport(format!(
                        "download failed with HTTP status {}",
                        response.status
                    )));
                }
                return self
                    .save_download(id, request, response, observer, token)
                    .await;
            }
            let Some(location) = response.header("location").map(str::to_owned) else {
                return Err(NetError::Transport(
                    "redirect response without Location".to_owned(),
                ));
            };
            if followed >= self.limits.max_redirects {
                return Err(NetError::TooManyRedirects {
                    max: self.limits.max_redirects,
                });
            }
            let target = match response.final_url.join(&location) {
                Ok(target) => target,
                Err(_) => {
                    return Err(NetError::Transport(format!(
                        "invalid redirect Location: {location}"
                    )))
                }
            };
            validate_http_url(&target)?;
            current_url = target;
            followed = followed.saturating_add(1);
        }
    }

    async fn save_download(
        &self,
        id: DownloadId,
        request: &DownloadRequest,
        response: StreamingResponse,
        observer: &mut dyn DownloadObserver,
        token: &CancellationToken,
    ) -> Result<PathBuf, NetError> {
        let total = response.content_length();
        if let Some(total) = total {
            if total > self.limits.max_response_bytes as u64 {
                return Err(NetError::ResponseTooLarge {
                    max: self.limits.max_response_bytes,
                });
            }
        }
        let name = response_filename(
            &response.headers,
            &response.final_url,
            &request.suggested_name,
        );
        let directory = PathBuf::from(&request.directory);
        let mut target = DownloadTarget::create(&directory, &name)?;
        let path_text = target.final_path().to_string_lossy().into_owned();
        observer.on_event(&DownloadEvent::Started {
            id,
            path: path_text.clone(),
        });
        let mut throttle = ProgressThrottle::new();
        let mut body = response.body;
        loop {
            if token.is_cancelled() {
                return Err(NetError::Cancelled);
            }
            let next = tokio::time::timeout(self.limits.request_timeout, body.next()).await;
            let chunk = match next {
                Err(_) => return Err(NetError::Timeout(self.limits.request_timeout)),
                Ok(None) => break,
                Ok(Some(Err(error))) => return Err(error),
                Ok(Some(Ok(chunk))) => chunk,
            };
            let written = target.write_chunk(&chunk, self.limits.max_response_bytes)?;
            if throttle.should_report(written) {
                observer.on_event(&DownloadEvent::Progress(DownloadProgress {
                    id,
                    downloaded: written,
                    total,
                    path: path_text.clone(),
                }));
            }
        }
        let path = target.finalize()?;
        observer.on_event(&DownloadEvent::Completed {
            id,
            path: path.to_string_lossy().into_owned(),
        });
        Ok(path)
    }

    /// CORS-aware fetch for page-initiated requests (scripts calling
    /// `fetch`/XHR).
    ///
    /// Same-origin requests reuse
    /// [`TabbedNetClient::fetch_for_tab_ctx_same_origin`], so a
    /// cross-origin redirect is still rejected before it is sent.
    /// Cross-origin requests are SSRF-checked on every hop, preflighted
    /// when non-simple, sent with the document `Origin`, and their
    /// responses must pass [`cors_check_response`]. Cookies travel only
    /// with [`CredentialsMode::Include`] and `Set-Cookie` is honored
    /// only then. CORS responses bypass the response cache, so a
    /// `Vary: Origin` mix-up cannot leak one origin's body to another.
    ///
    /// # Errors
    /// Returns [`NetError`] for transport/limit failures, and
    /// [`NetError::Transport`] carrying the CORS reason when the
    /// response or preflight is rejected.
    pub async fn fetch_for_tab_cors(
        &self,
        tab: TabId,
        request: &FetchRequest,
        document_origin: &Origin,
        credentials: CredentialsMode,
        token: &CancellationToken,
    ) -> Result<FetchResponse, NetError> {
        // Fase 9: captured CSP `connect-src` gates page fetch/XHR on
        // every hop target below (snapshot taken once at entry).
        let csp_snapshot = match self.csp_for_tab(tab) {
            Some((csp_origin, policies)) if &csp_origin == document_origin => Some(policies),
            _ => None,
        };
        let generation = self.tab_generation(tab);
        let same_origin_request =
            Origin::from_url(&request.url).is_some_and(|origin| &origin == document_origin);
        if same_origin_request {
            return self
                .fetch_for_tab_ctx_same_origin(
                    tab,
                    request,
                    FetchContext::PageInitiated,
                    token,
                    &request.url,
                )
                .await;
        }

        let origin_value = serialize_origin(document_origin);
        let mut current = request.clone();
        let mut followed: u32 = 0;
        loop {
            if token.is_cancelled() {
                return Err(NetError::Cancelled);
            }
            validate_http_url(&current.url)?;
            if current.url.scheme() == "http" {
                if let Ok(store) = self.hsts.lock() {
                    if let Some(upgraded) = store.upgrade_url(&current.url, now_unix_ms()) {
                        current.url = upgraded;
                    }
                }
            }
            let blocked = match self.blocker.lock() {
                Ok(blocker) => {
                    blocker.should_block(tab, &current.url, BlockerResource::Subresource)
                }
                Err(_) => true,
            };
            if blocked {
                return Err(NetError::Transport(format!(
                    "blocked by tracker blocker: {}",
                    current.url.host_str().unwrap_or("")
                )));
            }
            if let Some(policies) = &csp_snapshot {
                let checker = CspChecker::new(policies, document_origin);
                if !checker.allows_connect(&current.url) {
                    return Err(NetError::Transport(format!(
                        "blocked by CSP connect-src: {}",
                        current.url.host_str().unwrap_or("")
                    )));
                }
            }
            let pinned = validate_page_target(&current.url, &self.limits).await?;

            if !is_simple_request(&current) {
                let preflight = build_preflight_request(&current, &origin_value);
                let raw_preflight = tokio::time::timeout(
                    self.limits.request_timeout,
                    self.transport.fetch_pinned(preflight, pinned.clone()),
                )
                .await
                .map_err(|_| NetError::Timeout(self.limits.request_timeout))??;
                let preflight_response = FetchResponse {
                    status: raw_preflight.status,
                    headers: raw_preflight.headers,
                    body: Vec::new(),
                    final_url: raw_preflight.final_url,
                };
                let requested = requested_header_names(&current);
                cors_check_preflight(
                    document_origin,
                    credentials,
                    current.method.as_str(),
                    &requested,
                    &preflight_response,
                )
                .map_err(cors_blocked)?;
            }

            let mut wire = current.clone();
            wire.headers.retain(|(name, _)| {
                !name.eq_ignore_ascii_case("origin") && !name.eq_ignore_ascii_case("cookie")
            });
            wire.headers
                .push(("Origin".to_owned(), origin_value.clone()));
            if credentials == CredentialsMode::Include {
                let cookie_header = self.jars.header_for(tab, &current.url);
                if !cookie_header.is_empty() {
                    wire.headers.push(("Cookie".to_owned(), cookie_header));
                }
            }

            let raw = tokio::time::timeout(
                self.limits.request_timeout,
                if pinned.is_empty() {
                    self.transport.fetch(wire)
                } else {
                    self.transport.fetch_pinned(wire, pinned)
                },
            )
            .await
            .map_err(|_| NetError::Timeout(self.limits.request_timeout))??;
            if raw.body.len() > self.limits.max_response_bytes {
                return Err(NetError::ResponseTooLarge {
                    max: self.limits.max_response_bytes,
                });
            }
            if self.tab_generation(tab) != generation {
                return Err(NetError::Cancelled);
            }
            if let Ok(mut store) = self.hsts.lock() {
                store.observe_headers(&raw.final_url, &raw.headers, now_unix_ms());
            }

            let response = FetchResponse {
                status: raw.status,
                headers: raw.headers,
                body: raw.body,
                final_url: raw.final_url,
            };
            // CORS verdict before any cookie is stored from this response.
            cors_check_response(document_origin, credentials, &response).map_err(cors_blocked)?;
            if credentials == CredentialsMode::Include {
                for (name, value) in &response.headers {
                    if name.eq_ignore_ascii_case("set-cookie") {
                        self.jars.set_from_header(tab, value, &response.final_url)?;
                    }
                }
            }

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
            if credentials == CredentialsMode::Include && !same_origin(&current.url, &target) {
                return Err(NetError::Transport(
                    "CORS redirect to another origin with credentials blocked".to_owned(),
                ));
            }
            current = next_request(&current, &response, target);
            followed = followed.saturating_add(1);
        }
    }

    async fn fetch_for_tab_inner(
        &self,
        tab: TabId,
        request: &FetchRequest,
        context: FetchContext,
        token: Option<&CancellationToken>,
        allowed_origin: Option<&Url>,
    ) -> Result<FetchResponse, NetError> {
        let mode = self.tab_mode(tab);
        let generation = self.tab_generation(tab);
        let csp_snapshot = if context == FetchContext::PageInitiated {
            self.csp_for_tab(tab)
        } else {
            None
        };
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
            // Fase 9: HSTS upgrade (after the same-origin gate so an
            // http document origin still matches its pre-upgrade URL),
            // then the tracker blocker for page subresources — before
            // SSRF DNS resolution, so blocked hosts are never queried.
            if current.url.scheme() == "http" {
                if let Ok(store) = self.hsts.lock() {
                    if let Some(upgraded) = store.upgrade_url(&current.url, now_unix_ms()) {
                        current.url = upgraded;
                    }
                }
            }
            let mut pinned = Vec::new();
            if context == FetchContext::PageInitiated {
                let blocked = match self.blocker.lock() {
                    Ok(blocker) => {
                        blocker.should_block(tab, &current.url, BlockerResource::Subresource)
                    }
                    // Fail closed on a poisoned blocker map.
                    Err(_) => true,
                };
                if blocked {
                    return Err(NetError::Transport(format!(
                        "blocked by tracker blocker: {}",
                        current.url.host_str().unwrap_or("")
                    )));
                }
                // Fase 9 audit: CSP connect-src on the real fetch path,
                // re-checked per hop against the captured policy.
                if let Some((doc_origin, policies)) = &csp_snapshot {
                    let checker = CspChecker::new(policies, doc_origin);
                    if !checker.allows_connect(&current.url) {
                        return Err(NetError::Transport(format!(
                            "blocked by CSP connect-src: {}",
                            current.url.host_str().unwrap_or("")
                        )));
                    }
                }
                pinned = validate_page_target(&current.url, &self.limits).await?;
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
            // Private tabs read only their own cache.
            let cached_entry = if hop_is_get {
                let now = now_unix_ms();
                match mode {
                    TabMode::Normal => {
                        let mut cache = super::lock(&self.cache)?;
                        cache.get(&current.url, &snapshot_headers, now)
                    }
                    TabMode::Private => match self.private_caches.lock() {
                        Ok(mut caches) => caches
                            .get_mut(&tab)
                            .and_then(|cache| cache.get(&current.url, &snapshot_headers, now)),
                        Err(_) => None,
                    },
                }
            } else {
                None
            };
            if let Some(entry) = cached_entry {
                let response = FetchResponse {
                    status: entry.status,
                    headers: entry.headers,
                    body: entry.body,
                    final_url: entry.url,
                };
                if context == FetchContext::UserInitiated {
                    self.store_csp(tab, &response);
                }
                return Ok(response);
            }

            let raw = tokio::time::timeout(
                self.limits.request_timeout,
                if pinned.is_empty() {
                    self.transport.fetch(wire)
                } else {
                    self.transport.fetch_pinned(wire, pinned)
                },
            )
            .await
            .map_err(|_| NetError::Timeout(self.limits.request_timeout))??;

            if raw.body.len() > self.limits.max_response_bytes {
                return Err(NetError::ResponseTooLarge {
                    max: self.limits.max_response_bytes,
                });
            }

            // The tab may have been closed while this hop was in
            // flight; drop every side effect for the stale generation.
            if self.tab_generation(tab) != generation {
                return Err(NetError::Cancelled);
            }
            for (name, value) in &raw.headers {
                if name.eq_ignore_ascii_case("set-cookie") {
                    self.jars.set_from_header(tab, value, &raw.final_url)?;
                }
            }
            if let Ok(mut store) = self.hsts.lock() {
                store.observe_headers(&raw.final_url, &raw.headers, now_unix_ms());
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
                    match mode {
                        TabMode::Normal => {
                            let mut cache = super::lock(&self.cache)?;
                            cache.put(entry, &snapshot_headers);
                        }
                        TabMode::Private => {
                            if let Ok(mut caches) = self.private_caches.lock() {
                                if let Some(cache) = caches.get_mut(&tab) {
                                    cache.put(entry, &snapshot_headers);
                                }
                            }
                        }
                    }
                }
            }

            let response = FetchResponse {
                status: raw.status,
                headers: raw.headers,
                body: raw.body,
                final_url: raw.final_url,
            };

            if !is_redirect_status(response.status) {
                if context == FetchContext::UserInitiated {
                    self.store_csp(tab, &response);
                }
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
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use bytes::Bytes;
    use futures_util::{stream, StreamExt};

    use super::super::mock::MockHttpTransport;
    use super::*;
    use crate::BoxFuture;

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

    #[test]
    fn ipv6_transition_addresses_to_private_v4_are_blocked() {
        for text in [
            "2002:7f00:1::",
            "64:ff9b::7f00:1",
            "::127.0.0.1",
            "2001:0:0:0:0:0:80ff:fffe",
        ] {
            if let Ok(ip) = text.parse::<IpAddr>() {
                assert!(ip_is_blocked(ip), "{text} should be blocked");
            }
        }
    }

    struct PinnedTransport {
        seen: Mutex<Vec<Vec<SocketAddr>>>,
    }

    impl PinnedTransport {
        fn new() -> Self {
            Self {
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    impl HttpTransport for PinnedTransport {
        fn fetch<'a>(
            &'a self,
            request: FetchRequest,
        ) -> BoxFuture<'a, Result<super::super::RawHttpResponse, NetError>> {
            Box::pin(async move {
                Ok(super::super::RawHttpResponse {
                    status: 200,
                    headers: Vec::new(),
                    body: b"ok".to_vec(),
                    final_url: request.url,
                })
            })
        }

        fn fetch_pinned<'a>(
            &'a self,
            request: FetchRequest,
            resolved: Vec<SocketAddr>,
        ) -> BoxFuture<'a, Result<super::super::RawHttpResponse, NetError>> {
            if let Ok(mut seen) = self.seen.lock() {
                seen.push(resolved);
            }
            self.fetch(request)
        }
    }

    #[tokio::test]
    async fn page_initiated_pins_validated_addresses() {
        let transport = Arc::new(PinnedTransport::new());
        let client = NetClient::new(transport.clone(), ResourceLimits::default());
        let Some(url) = parse_url("http://8.8.8.8/x") else {
            return;
        };
        let result = client
            .fetch_with_context(&FetchRequest::get(url), FetchContext::PageInitiated)
            .await;
        assert!(result.is_ok());
        let seen = transport
            .seen
            .lock()
            .map(|seen| seen.clone())
            .unwrap_or_default();
        assert!(seen
            .iter()
            .any(|addrs| addrs.iter().any(|addr| addr.ip().to_string() == "8.8.8.8")));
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

    #[tokio::test]
    async fn private_tab_cache_is_isolated_and_cleared_on_close() {
        let cacheable = |body: &[u8]| {
            raw(
                200,
                vec![("Cache-Control".to_owned(), "max-age=60".to_owned())],
                body.to_vec(),
                "https://example.com/a",
            )
        };
        let (Some(first), Some(second)) = (cacheable(b"one"), cacheable(b"two")) else {
            return;
        };
        let transport = Arc::new(RecordingTransport::new(vec![first, second]));
        let client = TabbedNetClient::new(transport.clone(), ResourceLimits::default());
        let private = TabId::new(1);
        client.open_tab(private, TabMode::Private);
        let Some(url) = parse_url("https://example.com/a") else {
            return;
        };

        assert!(client
            .fetch_for_tab(private, &FetchRequest::get(url.clone()))
            .await
            .is_ok());
        // Second fetch is served by the tab's private cache.
        assert!(client
            .fetch_for_tab(private, &FetchRequest::get(url.clone()))
            .await
            .is_ok());
        assert_eq!(transport.recorded().len(), 1);
        assert_eq!(client.private_cache_len(private), 1);

        assert!(client.close_tab(private));
        assert_eq!(client.private_cache_len(private), 0);
        assert_eq!(client.tab_mode(private), TabMode::Normal);

        // Shared cache never saw the private response: a normal tab
        // goes back to the transport.
        let normal = TabId::new(2);
        client.open_tab(normal, TabMode::Normal);
        assert!(client
            .fetch_for_tab(normal, &FetchRequest::get(url))
            .await
            .is_ok());
        assert_eq!(transport.recorded().len(), 2);
    }

    #[tokio::test]
    async fn private_tab_cookies_are_dropped_on_close() {
        let Some(set_cookie) = raw(
            200,
            vec![("Set-Cookie".to_owned(), "sid=secret; Path=/".to_owned())],
            Vec::new(),
            "https://example.com/set",
        ) else {
            return;
        };
        let transport = Arc::new(RecordingTransport::new(vec![set_cookie]));
        let client = TabbedNetClient::new(transport, ResourceLimits::default());
        let tab = TabId::new(7);
        client.open_tab(tab, TabMode::Private);
        let (Some(set_url), Some(page)) = (
            parse_url("https://example.com/set"),
            parse_url("https://example.com/page"),
        ) else {
            return;
        };
        assert!(client
            .fetch_for_tab(tab, &FetchRequest::get(set_url))
            .await
            .is_ok());
        assert!(client.jars.header_for(tab, &page).contains("sid=secret"));

        assert!(client.close_tab(tab));
        assert_eq!(client.jars.header_for(tab, &page), "");
        assert_eq!(client.tab_count(), 0);
        assert_eq!(client.tab_mode(tab), TabMode::Normal);
    }

    fn cors_response(
        status: u16,
        headers: Vec<(String, String)>,
        body: &[u8],
    ) -> Option<super::super::RawHttpResponse> {
        raw(status, headers, body.to_vec(), "http://8.8.8.8/data")
    }

    #[tokio::test]
    async fn cors_fetch_rejects_missing_allow_origin() {
        let Some(blocked) = cors_response(200, Vec::new(), b"secret") else {
            return;
        };
        let transport = Arc::new(RecordingTransport::new(vec![blocked]));
        let client = TabbedNetClient::new(transport, ResourceLimits::default());
        let (Some(document), Some(target)) = (
            parse_url("http://1.1.1.1/"),
            parse_url("http://8.8.8.8/data"),
        ) else {
            return;
        };
        let Some(document_origin) = Origin::from_url(&document) else {
            return;
        };
        let token = CancellationToken::new();
        let result = client
            .fetch_for_tab_cors(
                TabId::new(1),
                &FetchRequest::get(target),
                &document_origin,
                CredentialsMode::Omit,
                &token,
            )
            .await;
        assert!(matches!(result, Err(NetError::Transport(_))));
    }

    #[tokio::test]
    async fn cors_fetch_allows_wildcard_response() {
        let Some(allowed) = cors_response(
            200,
            vec![("Access-Control-Allow-Origin".to_owned(), "*".to_owned())],
            b"data",
        ) else {
            return;
        };
        let transport = Arc::new(RecordingTransport::new(vec![allowed]));
        let client = TabbedNetClient::new(transport, ResourceLimits::default());
        let (Some(document), Some(target)) = (
            parse_url("http://1.1.1.1/"),
            parse_url("http://8.8.8.8/data"),
        ) else {
            return;
        };
        let Some(document_origin) = Origin::from_url(&document) else {
            return;
        };
        let token = CancellationToken::new();
        let result = client
            .fetch_for_tab_cors(
                TabId::new(1),
                &FetchRequest::get(target),
                &document_origin,
                CredentialsMode::Omit,
                &token,
            )
            .await;
        assert!(result.is_ok());
        if let Ok(response) = result {
            assert_eq!(response.body, b"data".to_vec());
        }
    }

    #[tokio::test]
    async fn cors_preflight_is_sent_for_non_simple_request() {
        let Some(preflight) = cors_response(
            204,
            vec![
                (
                    "Access-Control-Allow-Origin".to_owned(),
                    "http://1.1.1.1".to_owned(),
                ),
                ("Access-Control-Allow-Methods".to_owned(), "PUT".to_owned()),
                (
                    "Access-Control-Allow-Headers".to_owned(),
                    "x-token".to_owned(),
                ),
                ("Vary".to_owned(), "Origin".to_owned()),
            ],
            b"",
        ) else {
            return;
        };
        let Some(actual) = cors_response(
            200,
            vec![
                (
                    "Access-Control-Allow-Origin".to_owned(),
                    "http://1.1.1.1".to_owned(),
                ),
                ("Vary".to_owned(), "Origin".to_owned()),
            ],
            b"ok",
        ) else {
            return;
        };
        let transport = Arc::new(RecordingTransport::new(vec![preflight, actual]));
        let client = TabbedNetClient::new(transport.clone(), ResourceLimits::default());
        let (Some(document), Some(target)) = (
            parse_url("http://1.1.1.1/"),
            parse_url("http://8.8.8.8/data"),
        ) else {
            return;
        };
        let Some(document_origin) = Origin::from_url(&document) else {
            return;
        };
        let request = FetchRequest {
            url: target,
            method: HttpMethod::Put,
            headers: vec![("X-Token".to_owned(), "abc".to_owned())],
            body: Some(b"{}".to_vec()),
        };
        let token = CancellationToken::new();
        let result = client
            .fetch_for_tab_cors(
                TabId::new(1),
                &request,
                &document_origin,
                CredentialsMode::Omit,
                &token,
            )
            .await;
        assert!(result.is_ok());

        let recorded = transport.recorded();
        assert_eq!(recorded.len(), 2);
        if let Some(preflight_request) = recorded.first() {
            assert_eq!(preflight_request.method.as_str(), "OPTIONS");
            assert_eq!(
                preflight_request.header("access-control-request-method"),
                Some("PUT")
            );
            assert_eq!(
                preflight_request.header("access-control-request-headers"),
                Some("x-token")
            );
            assert_eq!(preflight_request.header("origin"), Some("http://1.1.1.1"));
        }
        if let Some(actual_request) = recorded.get(1) {
            assert_eq!(actual_request.method, HttpMethod::Put);
            assert_eq!(actual_request.header("origin"), Some("http://1.1.1.1"));
        }
    }

    #[tokio::test]
    async fn cors_preflight_denial_blocks_actual_request() {
        let Some(preflight) = cors_response(
            204,
            vec![
                (
                    "Access-Control-Allow-Origin".to_owned(),
                    "http://1.1.1.1".to_owned(),
                ),
                ("Vary".to_owned(), "Origin".to_owned()),
            ],
            b"",
        ) else {
            return;
        };
        let transport = Arc::new(RecordingTransport::new(vec![preflight]));
        let client = TabbedNetClient::new(transport.clone(), ResourceLimits::default());
        let (Some(document), Some(target)) = (
            parse_url("http://1.1.1.1/"),
            parse_url("http://8.8.8.8/data"),
        ) else {
            return;
        };
        let Some(document_origin) = Origin::from_url(&document) else {
            return;
        };
        let request = FetchRequest {
            url: target,
            method: HttpMethod::Put,
            headers: Vec::new(),
            body: None,
        };
        let token = CancellationToken::new();
        let result = client
            .fetch_for_tab_cors(
                TabId::new(1),
                &request,
                &document_origin,
                CredentialsMode::Omit,
                &token,
            )
            .await;
        assert!(matches!(result, Err(NetError::Transport(_))));
        assert_eq!(transport.recorded().len(), 1);
    }

    #[tokio::test]
    async fn cors_same_origin_request_skips_preflight() {
        let Some(ok) = raw(200, Vec::new(), b"same".to_vec(), "http://1.1.1.1/data") else {
            return;
        };
        let transport = Arc::new(RecordingTransport::new(vec![ok]));
        let client = TabbedNetClient::new(transport.clone(), ResourceLimits::default());
        let (Some(document), Some(target)) = (
            parse_url("http://1.1.1.1/"),
            parse_url("http://1.1.1.1/data"),
        ) else {
            return;
        };
        let Some(document_origin) = Origin::from_url(&document) else {
            return;
        };
        let request = FetchRequest {
            url: target,
            method: HttpMethod::Put,
            headers: Vec::new(),
            body: None,
        };
        let token = CancellationToken::new();
        let result = client
            .fetch_for_tab_cors(
                TabId::new(1),
                &request,
                &document_origin,
                CredentialsMode::Omit,
                &token,
            )
            .await;
        assert!(result.is_ok());
        let recorded = transport.recorded();
        assert_eq!(recorded.len(), 1);
        if let Some(sent) = recorded.first() {
            assert_eq!(sent.method, HttpMethod::Put);
        }
    }

    #[tokio::test]
    async fn cors_fetch_keeps_ssrf_guard() {
        let Some(ok_response) = raw(200, Vec::new(), b"x".to_vec(), "http://127.0.0.1:9/x") else {
            return;
        };
        let transport = Arc::new(RecordingTransport::new(vec![ok_response]));
        let client = TabbedNetClient::new(transport, ResourceLimits::default());
        let (Some(document), Some(target)) = (
            parse_url("http://1.1.1.1/"),
            parse_url("http://127.0.0.1:9/x"),
        ) else {
            return;
        };
        let Some(document_origin) = Origin::from_url(&document) else {
            return;
        };
        let token = CancellationToken::new();
        let result = client
            .fetch_for_tab_cors(
                TabId::new(1),
                &FetchRequest::get(target),
                &document_origin,
                CredentialsMode::Omit,
                &token,
            )
            .await;
        assert!(matches!(result, Err(NetError::BlockedAddress(_))));
    }

    #[tokio::test]
    async fn tracker_blocker_rejects_page_subresource_until_tab_disabled() {
        let mock = MockHttpTransport::new();
        if let Some(response) = raw(
            200,
            vec![("Content-Type".to_owned(), "text/javascript".to_owned())],
            b"ad".to_vec(),
            "https://doubleclick.net/ad.js",
        ) {
            mock.respond_with("https://doubleclick.net/ad.js", response);
        }
        let client = TabbedNetClient::new(Arc::new(mock), ResourceLimits::default());
        let tab = TabId::new(3);
        let Some(url) = parse_url("https://doubleclick.net/ad.js") else {
            return;
        };
        let token = CancellationToken::new();
        let blocked = client
            .fetch_for_tab_ctx(
                tab,
                &FetchRequest::get(url.clone()),
                FetchContext::PageInitiated,
                &token,
            )
            .await;
        assert!(matches!(
            &blocked,
            Err(NetError::Transport(message)) if message.contains("tracker blocker")
        ));
        client.set_blocker_tab_enabled(tab, false);
        let allowed = client
            .fetch_for_tab_ctx(
                tab,
                &FetchRequest::get(url),
                FetchContext::PageInitiated,
                &token,
            )
            .await;
        // SSRF guard resolves the host; offline it may fail differently,
        // but it must no longer be the blocker verdict.
        if let Err(NetError::Transport(message)) = &allowed {
            assert!(!message.contains("tracker blocker"), "got: {message}");
        }
        client.close_tab(tab);
        assert!(client.blocker_enabled_for(tab));
    }

    #[tokio::test]
    async fn hsts_header_upgrades_later_http_fetch() {
        let mock = MockHttpTransport::new();
        if let Some(response) = raw(
            200,
            vec![(
                "Strict-Transport-Security".to_owned(),
                "max-age=63072000".to_owned(),
            )],
            b"secure".to_vec(),
            "https://example.com/",
        ) {
            mock.respond_with("https://example.com/", response);
        }
        let client = TabbedNetClient::new(Arc::new(mock), ResourceLimits::default());
        let tab = TabId::new(4);
        let (Some(https_url), Some(http_url)) = (
            parse_url("https://example.com/"),
            parse_url("http://example.com/"),
        ) else {
            return;
        };
        assert!(client
            .fetch_for_tab(tab, &FetchRequest::get(https_url))
            .await
            .is_ok());
        assert_eq!(client.hsts_len(), 1);
        let upgraded = client
            .fetch_for_tab(tab, &FetchRequest::get(http_url))
            .await;
        assert!(
            upgraded.is_ok(),
            "http fetch should upgrade to the mocked https URL"
        );
    }

    #[tokio::test]
    async fn csp_connect_src_blocks_page_fetch() {
        let mock = MockHttpTransport::new();
        if let Some(response) = raw(
            200,
            vec![(
                "Content-Security-Policy".to_owned(),
                "connect-src 'none'".to_owned(),
            )],
            b"page".to_vec(),
            "https://1.1.1.1/page",
        ) {
            mock.respond_with("https://1.1.1.1/page", response);
        }
        let client = TabbedNetClient::new(Arc::new(mock), ResourceLimits::default());
        let tab = TabId::new(5);
        let (Some(document), Some(target)) = (
            parse_url("https://1.1.1.1/page"),
            parse_url("https://8.8.8.8/data"),
        ) else {
            return;
        };
        assert!(client
            .fetch_for_tab(tab, &FetchRequest::get(document.clone()))
            .await
            .is_ok());
        let Some(document_origin) = Origin::from_url(&document) else {
            return;
        };
        assert!(client.csp_for_tab(tab).is_some());
        let token = CancellationToken::new();
        let result = client
            .fetch_for_tab_cors(
                tab,
                &FetchRequest::get(target),
                &document_origin,
                CredentialsMode::Omit,
                &token,
            )
            .await;
        assert!(matches!(
            &result,
            Err(NetError::Transport(message)) if message.contains("connect-src")
        ));
    }

    #[tokio::test]
    async fn mode_switch_clears_tab_cookies() {
        let Some(set_cookie) = raw(
            200,
            vec![("Set-Cookie".to_owned(), "sid=secret; Path=/".to_owned())],
            Vec::new(),
            "https://example.com/set",
        ) else {
            return;
        };
        let transport = Arc::new(RecordingTransport::new(vec![set_cookie]));
        let client = TabbedNetClient::new(transport, ResourceLimits::default());
        let tab = TabId::new(9);
        let (Some(set_url), Some(page)) = (
            parse_url("https://example.com/set"),
            parse_url("https://example.com/page"),
        ) else {
            return;
        };
        assert!(client
            .fetch_for_tab(tab, &FetchRequest::get(set_url))
            .await
            .is_ok());
        assert!(client.jars.header_for(tab, &page).contains("sid=secret"));
        client.open_tab(tab, TabMode::Private);
        assert_eq!(client.jars.header_for(tab, &page), "");
    }

    #[derive(Clone)]
    struct MockStreamReply {
        status: u16,
        headers: Vec<(String, String)>,
        chunks: Vec<Vec<u8>>,
    }

    #[derive(Clone, Default)]
    struct MockStreamingTransport {
        replies: Arc<Mutex<BTreeMap<String, MockStreamReply>>>,
        calls: Arc<Mutex<Vec<String>>>,
        polled: Arc<AtomicUsize>,
        cancel_after: Arc<Mutex<Option<(usize, CancellationToken)>>>,
    }

    impl MockStreamingTransport {
        fn new() -> Self {
            Self::default()
        }

        fn respond(
            &self,
            url: &str,
            status: u16,
            headers: Vec<(String, String)>,
            chunks: Vec<Vec<u8>>,
        ) {
            if let Ok(mut replies) = self.replies.lock() {
                replies.insert(
                    url.to_owned(),
                    MockStreamReply {
                        status,
                        headers,
                        chunks,
                    },
                );
            }
        }

        fn cancel_after(&self, polls: usize, token: &CancellationToken) {
            if let Ok(mut slot) = self.cancel_after.lock() {
                *slot = Some((polls, token.clone()));
            }
        }
    }

    impl StreamingHttpTransport for MockStreamingTransport {
        fn fetch_stream<'a>(
            &'a self,
            request: FetchRequest,
        ) -> BoxFuture<'a, Result<StreamingResponse, NetError>> {
            Box::pin(async move {
                if let Ok(mut calls) = self.calls.lock() {
                    calls.push(request.url.to_string());
                }
                let reply = {
                    let replies = self.replies.lock().map_err(|_| {
                        NetError::Transport("mock streaming lock poisoned".to_owned())
                    })?;
                    replies.get(&request.url.to_string()).cloned()
                };
                let Some(reply) = reply else {
                    return Err(NetError::Transport(format!(
                        "no streamed mock response for {}",
                        request.url
                    )));
                };
                let polled = Arc::clone(&self.polled);
                let cancel = self.cancel_after.lock().ok().and_then(|slot| slot.clone());
                let chunks = reply
                    .chunks
                    .into_iter()
                    .map(|chunk| Ok::<Bytes, NetError>(Bytes::from(chunk)));
                let body = stream::iter(chunks)
                    .inspect(move |_| {
                        let count = polled.fetch_add(1, Ordering::SeqCst) + 1;
                        if let Some((after, token)) = &cancel {
                            if count == *after {
                                token.cancel();
                            }
                        }
                    })
                    .boxed();
                Ok(StreamingResponse {
                    status: reply.status,
                    headers: reply.headers,
                    final_url: request.url,
                    body,
                })
            })
        }
    }

    #[derive(Default)]
    struct RecordingObserver {
        events: Vec<DownloadEvent>,
        polled_at_first_progress: Option<usize>,
        polled: Option<Arc<AtomicUsize>>,
    }

    impl DownloadObserver for RecordingObserver {
        fn on_event(&mut self, event: &DownloadEvent) {
            if matches!(event, DownloadEvent::Progress(_))
                && self.polled_at_first_progress.is_none()
            {
                if let Some(polled) = &self.polled {
                    self.polled_at_first_progress = Some(polled.load(Ordering::SeqCst));
                }
            }
            self.events.push(event.clone());
        }
    }

    fn temp_download_dir(label: &str) -> Option<PathBuf> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "browser-net-download-{label}-{}-{counter}",
            std::process::id()
        ));
        match std::fs::create_dir_all(&directory) {
            Ok(()) => Some(directory),
            Err(_) => None,
        }
    }

    fn download_request(url: &str, directory: &std::path::Path) -> Option<DownloadRequest> {
        parse_url(url).map(|url| DownloadRequest {
            url,
            suggested_name: "suggested.bin".to_owned(),
            directory: directory.to_string_lossy().into_owned(),
        })
    }

    fn download_client(
        transport: MockStreamingTransport,
        limits: ResourceLimits,
    ) -> TabbedNetClient {
        let client = TabbedNetClient::new(Arc::new(MockHttpTransport::new()), limits);
        client.set_streaming_transport(Arc::new(transport));
        client
    }

    fn entry_count(directory: &std::path::Path) -> usize {
        std::fs::read_dir(directory)
            .map(|entries| entries.count())
            .unwrap_or(usize::MAX)
    }

    #[tokio::test]
    async fn download_streams_chunks_with_monotonic_progress() {
        let Some(directory) = temp_download_dir("progress") else {
            return;
        };
        let Some(request) = download_request("https://a.example/files/report.bin", &directory)
        else {
            let _ = std::fs::remove_dir_all(&directory);
            return;
        };
        let transport = MockStreamingTransport::new();
        let chunk = vec![b'x'; 64 * 1024];
        let total = 4 * chunk.len();
        transport.respond(
            "https://a.example/files/report.bin",
            200,
            vec![("Content-Length".to_owned(), total.to_string())],
            vec![chunk.clone(), chunk.clone(), chunk.clone(), chunk],
        );
        let polled = Arc::clone(&transport.polled);
        let client = download_client(transport, ResourceLimits::default());
        let mut observer = RecordingObserver {
            polled: Some(polled),
            ..RecordingObserver::default()
        };
        let token = CancellationToken::new();
        let result = client
            .download_for_tab(TabId::new(1), &request, &mut observer, &token)
            .await;
        let Ok(path) = result else {
            let _ = std::fs::remove_dir_all(&directory);
            return;
        };
        assert_eq!(
            std::fs::metadata(&path)
                .map(|metadata| metadata.len())
                .unwrap_or(0),
            total as u64
        );
        let progress: Vec<u64> = observer
            .events
            .iter()
            .filter_map(|event| match event {
                DownloadEvent::Progress(progress) => Some(progress.downloaded),
                _ => None,
            })
            .collect();
        assert!(!progress.is_empty());
        assert!(progress.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(matches!(
            observer.polled_at_first_progress,
            Some(polled) if polled < 4
        ));
        assert!(matches!(
            observer.events.last(),
            Some(DownloadEvent::Completed { .. })
        ));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn cancelled_download_removes_temporary_and_reserved_files() {
        let Some(directory) = temp_download_dir("cancel") else {
            return;
        };
        let Some(request) = download_request("https://a.example/cancel.bin", &directory) else {
            let _ = std::fs::remove_dir_all(&directory);
            return;
        };
        let transport = MockStreamingTransport::new();
        let chunk = vec![b'y'; 64 * 1024];
        transport.respond(
            "https://a.example/cancel.bin",
            200,
            Vec::new(),
            vec![chunk.clone(), chunk.clone(), chunk],
        );
        let token = CancellationToken::new();
        transport.cancel_after(2, &token);
        let client = download_client(transport, ResourceLimits::default());
        let mut observer = RecordingObserver::default();
        let result = client
            .download_for_tab(TabId::new(2), &request, &mut observer, &token)
            .await;
        assert!(matches!(result, Err(NetError::Cancelled)));
        assert_eq!(entry_count(&directory), 0);
        assert!(observer
            .events
            .iter()
            .any(|event| matches!(event, DownloadEvent::Cancelled { .. })));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn existing_name_gets_numeric_suffix_without_overwrite() {
        let Some(directory) = temp_download_dir("collision") else {
            return;
        };
        let existing = directory.join("report.txt");
        if std::fs::write(&existing, b"keep").is_err() {
            let _ = std::fs::remove_dir_all(&directory);
            return;
        }
        let Some(request) = download_request("https://a.example/report.txt", &directory) else {
            let _ = std::fs::remove_dir_all(&directory);
            return;
        };
        let transport = MockStreamingTransport::new();
        transport.respond(
            "https://a.example/report.txt",
            200,
            vec![(
                "Content-Disposition".to_owned(),
                "attachment; filename=report.txt".to_owned(),
            )],
            vec![b"new".to_vec()],
        );
        let client = download_client(transport, ResourceLimits::default());
        let token = CancellationToken::new();
        let mut observer = RecordingObserver::default();
        let first = client
            .download_for_tab(TabId::new(3), &request, &mut observer, &token)
            .await;
        let Ok(first) = first else {
            let _ = std::fs::remove_dir_all(&directory);
            return;
        };
        assert_eq!(
            first.file_name().and_then(|name| name.to_str()),
            Some("report-1.txt")
        );
        assert_eq!(std::fs::read(&existing).ok(), Some(b"keep".to_vec()));
        assert_eq!(std::fs::read(&first).ok(), Some(b"new".to_vec()));
        let second = client
            .download_for_tab(TabId::new(3), &request, &mut observer, &token)
            .await;
        let Ok(second) = second else {
            let _ = std::fs::remove_dir_all(&directory);
            return;
        };
        assert_eq!(
            second.file_name().and_then(|name| name.to_str()),
            Some("report-2.txt")
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn download_stops_at_response_size_cap() {
        let Some(directory) = temp_download_dir("size-cap") else {
            return;
        };
        let Some(request) = download_request("https://a.example/big.bin", &directory) else {
            let _ = std::fs::remove_dir_all(&directory);
            return;
        };
        let transport = MockStreamingTransport::new();
        transport.respond(
            "https://a.example/big.bin",
            200,
            Vec::new(),
            vec![vec![b'a'; 8], vec![b'b'; 8]],
        );
        let limits = ResourceLimits {
            max_response_bytes: 10,
            ..ResourceLimits::default()
        };
        let client = download_client(transport, limits);
        let token = CancellationToken::new();
        let mut observer = RecordingObserver::default();
        let result = client
            .download_for_tab(TabId::new(4), &request, &mut observer, &token)
            .await;
        assert!(matches!(
            result,
            Err(NetError::ResponseTooLarge { max: 10 })
        ));
        assert_eq!(entry_count(&directory), 0);
        assert!(observer
            .events
            .iter()
            .any(|event| matches!(event, DownloadEvent::Failed { .. })));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn page_initiated_download_blocks_loopback() {
        let Some(directory) = temp_download_dir("ssrf") else {
            return;
        };
        let Some(request) = download_request("http://127.0.0.1/file.bin", &directory) else {
            let _ = std::fs::remove_dir_all(&directory);
            return;
        };
        let client = download_client(MockStreamingTransport::new(), ResourceLimits::default());
        let token = CancellationToken::new();
        let mut observer = RecordingObserver::default();
        let result = client
            .download_for_tab_ctx(
                TabId::new(5),
                &request,
                FetchContext::PageInitiated,
                None,
                &mut observer,
                &token,
            )
            .await;
        assert!(matches!(result, Err(NetError::BlockedAddress(_))));
        assert_eq!(entry_count(&directory), 0);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn same_origin_download_rejects_cross_origin_redirect() {
        let Some(directory) = temp_download_dir("same-origin") else {
            return;
        };
        let Some(request) = download_request("https://a.example/start", &directory) else {
            let _ = std::fs::remove_dir_all(&directory);
            return;
        };
        let transport = MockStreamingTransport::new();
        transport.respond(
            "https://a.example/start",
            302,
            vec![("Location".to_owned(), "https://b.example/file".to_owned())],
            Vec::new(),
        );
        let calls = Arc::clone(&transport.calls);
        let client = download_client(transport, ResourceLimits::default());
        let Some(origin) = parse_url("https://a.example/start") else {
            let _ = std::fs::remove_dir_all(&directory);
            return;
        };
        let token = CancellationToken::new();
        let mut observer = RecordingObserver::default();
        let result = client
            .download_for_tab_ctx(
                TabId::new(6),
                &request,
                FetchContext::UserInitiated,
                Some(&origin),
                &mut observer,
                &token,
            )
            .await;
        assert!(matches!(result, Err(NetError::CrossOriginBlocked { .. })));
        assert_eq!(calls.lock().map(|calls| calls.len()).unwrap_or(0), 1);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[tokio::test]
    async fn download_redirects_stay_bounded() {
        let Some(directory) = temp_download_dir("redirects") else {
            return;
        };
        let Some(request) = download_request("https://a.example/start", &directory) else {
            let _ = std::fs::remove_dir_all(&directory);
            return;
        };
        let transport = MockStreamingTransport::new();
        transport.respond(
            "https://a.example/start",
            302,
            vec![("Location".to_owned(), "https://b.example/next".to_owned())],
            Vec::new(),
        );
        transport.respond(
            "https://b.example/next",
            302,
            vec![("Location".to_owned(), "https://a.example/start".to_owned())],
            Vec::new(),
        );
        let limits = ResourceLimits {
            max_redirects: 2,
            ..ResourceLimits::default()
        };
        let client = download_client(transport, limits);
        let token = CancellationToken::new();
        let mut observer = RecordingObserver::default();
        let result = client
            .download_for_tab(TabId::new(7), &request, &mut observer, &token)
            .await;
        assert!(matches!(result, Err(NetError::TooManyRedirects { max: 2 })));
        let _ = std::fs::remove_dir_all(&directory);
    }
}
