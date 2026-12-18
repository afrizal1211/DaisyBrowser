//! HTTP transport, cookie jar, response cache and image decoding.
//!
//! Security posture: only `http`/`https` URLs without embedded
//! credentials are accepted ([`validate_http_url`]); sensitive headers
//! ([`is_sensitive_header`]) are stripped from cross-origin redirects
//! by the manual redirect loop in [`client`]. Response sizes, redirect
//! counts, and timeouts are governed by
//! [`browser_core::ResourceLimits`].

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use browser_core::{DecodedImage, FetchRequest, FetchResponse, ResourceLimits, Url};
use thiserror::Error;

/// Tracker host blocker (Fase 9).
pub mod blocker;
/// Byte-bounded LRU response cache (Fase 1).
pub mod cache;
/// Manual redirect loop and per-tab client (Fase 1).
pub mod client;
/// Per-tab cookie isolation (Fase 1).
pub mod cookie_jar;
/// CORS preflight/response checks for page-initiated fetch (Fase 9).
pub mod cors;
/// Content-Security-Policy parser and checker (Fase 9).
pub mod csp;
/// Streaming download manager and filename helpers (Fase 10).
pub mod download;
/// In-memory HSTS upgrade store (Fase 9).
pub mod hsts;
/// `image`-crate decoder with pre-allocation dimension guards (Fase 1).
pub mod image_decoder;
/// Production `reqwest` (rustls) transport (Fase 1).
pub mod reqwest_transport;

pub use cache::ByteLruCache;
pub use client::TabbedNetClient;
pub use cookie_jar::TabCookieJars;
pub use image_decoder::ImageCrateDecoder;
pub use reqwest_transport::ReqwestTransport;

/// Boxed sendable future used by the transport trait (object-safe async).
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Errors reported by the network layer.
#[derive(Debug, Error)]
pub enum NetError {
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("unsupported URL scheme: {0}")]
    UnsupportedScheme(String),
    #[error("blocked sensitive header: {0}")]
    BlockedHeader(String),
    #[error("request timed out after {0:?}")]
    Timeout(Duration),
    #[error("too many redirects: maximum {max}")]
    TooManyRedirects {
        /// Configured maximum redirect count.
        max: u32,
    },
    #[error("response too large: maximum {max} bytes")]
    ResponseTooLarge {
        /// Configured maximum body size.
        max: usize,
    },
    #[error("unsupported media format: {0}")]
    UnsupportedFormat(String),
    #[error("transport failure: {0}")]
    Transport(String),
    #[error("fetch cancelled")]
    Cancelled,
    #[error("blocked non-public address for page-initiated fetch: {0}")]
    BlockedAddress(String),
    #[error("blocked cross-origin redirect for page-initiated fetch: {from} -> {to}")]
    CrossOriginBlocked {
        /// Document origin that requested the fetch.
        from: String,
        /// Redirect target that was rejected before any request was sent.
        to: String,
    },
}

/// Validates a URL for fetching: `http`/`https`, a host, and no
/// embedded credentials.
///
/// # Errors
/// Returns [`NetError`] for any violation.
pub fn validate_http_url(url: &Url) -> Result<(), NetError> {
    match url.scheme() {
        "http" | "https" => {}
        other => return Err(NetError::UnsupportedScheme(other.to_owned())),
    }
    match url.host_str() {
        Some(host) if !host.is_empty() => {}
        _ => return Err(NetError::InvalidUrl("URL has no host".to_owned())),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(NetError::InvalidUrl(
            "URLs with embedded credentials are rejected".to_owned(),
        ));
    }
    Ok(())
}

/// Returns true for headers that must never be forwarded across
/// origins/redirects or logged (case-insensitive match).
#[must_use]
pub fn is_sensitive_header(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "authorization" | "proxy-authorization" | "cookie" | "set-cookie" | "x-api-key" | "api-key"
    )
}

/// Raw HTTP response as returned by a transport (pre-cache/cookie post-processing).
#[derive(Clone, Debug)]
pub struct RawHttpResponse {
    /// HTTP status code.
    pub status: u16,
    /// Header name/value pairs in wire order.
    pub headers: Vec<(String, String)>,
    /// Response body bytes.
    pub body: Vec<u8>,
    /// URL after redirects performed by the transport.
    pub final_url: Url,
}

impl RawHttpResponse {
    /// First value of a header, matched case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// One cached response.
#[derive(Clone, Debug)]
pub struct CacheEntry {
    /// Request URL this entry was stored under.
    pub url: Url,
    /// HTTP status code.
    pub status: u16,
    /// Response headers.
    pub headers: Vec<(String, String)>,
    /// Response body.
    pub body: Vec<u8>,
    /// Time stored, Unix epoch milliseconds.
    pub stored_at_unix_ms: i64,
    /// Freshness lifetime in seconds (0 = immediately stale).
    pub max_age_secs: u64,
}

impl CacheEntry {
    /// Returns true when the entry is still fresh at `now_unix_ms`.
    #[must_use]
    pub fn is_fresh(&self, now_unix_ms: i64) -> bool {
        if self.max_age_secs == 0 {
            return false;
        }
        let age_ms = now_unix_ms.saturating_sub(self.stored_at_unix_ms);
        if age_ms < 0 {
            return false;
        }
        let fresh_for_ms = match i64::try_from(self.max_age_secs) {
            Ok(secs) => secs.saturating_mul(1000),
            Err(_) => i64::MAX,
        };
        age_ms < fresh_for_ms
    }
}

/// One stored cookie.
#[derive(Clone, Debug)]
pub struct Cookie {
    /// Cookie name.
    pub name: String,
    /// Cookie value.
    pub value: String,
    /// Domain scope (request host for host-only cookies).
    pub domain: String,
    /// True when no `Domain` attribute was present: sent only to the
    /// exact originating host, never to subdomains.
    pub host_only: bool,
    /// Path scope.
    pub path: String,
    /// Only send over HTTPS.
    pub secure: bool,
    /// Not readable from script (recorded for policy layers).
    pub http_only: bool,
    /// Expiry, Unix epoch milliseconds; `None` = session cookie.
    pub expires_at_unix_ms: Option<i64>,
}

/// Minimal cookie jar keyed by (domain, name, path).
#[derive(Clone, Debug, Default)]
pub struct CookieJar {
    cookies: BTreeMap<(String, String, String), Cookie>,
}

impl CookieJar {
    /// Creates an empty jar.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores a cookie parsed from a `Set-Cookie` header value.
    /// Malformed values (no `=`) are ignored.
    pub fn set_from_header(&mut self, header_value: &str, request_url: &Url) {
        let mut parts = header_value.split(';');
        let Some(first) = parts.next() else {
            return;
        };
        let Some((name, value)) = first.split_once('=') else {
            return;
        };
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        // Per-cookie size caps (bounded jar memory).
        if name.len() > 4096 || value.trim().len() > 4096 {
            return;
        }
        let request_host = normalize_host(request_url.host_str().unwrap_or_default());
        if request_host.is_empty() {
            return;
        }
        let mut cookie = Cookie {
            name: name.to_owned(),
            value: value.trim().to_owned(),
            domain: request_host.clone(),
            host_only: true,
            path: default_cookie_path(request_url.path()),
            secure: false,
            http_only: false,
            expires_at_unix_ms: None,
        };
        let mut domain_attr: Option<String> = None;
        let mut max_age_secs: Option<i64> = None;
        let mut expires_attr: Option<i64> = None;
        for attribute in parts {
            let attribute = attribute.trim();
            if let Some((key, attr_value)) = attribute.split_once('=') {
                match key.trim().to_ascii_lowercase().as_str() {
                    "domain" => {
                        domain_attr = Some(
                            attr_value
                                .trim()
                                .trim_start_matches('.')
                                .to_ascii_lowercase(),
                        );
                    }
                    "path" => {
                        let candidate = attr_value.trim();
                        if candidate.starts_with('/') {
                            cookie.path = candidate.to_owned();
                        }
                    }
                    "max-age" => {
                        max_age_secs = attr_value.trim().parse::<i64>().ok();
                    }
                    "expires" => {
                        expires_attr = parse_http_date(attr_value.trim());
                    }
                    _ => {}
                }
            } else if attribute.eq_ignore_ascii_case("secure") {
                cookie.secure = true;
            } else if attribute.eq_ignore_ascii_case("httponly") {
                cookie.http_only = true;
            }
        }
        // RFC 6265 domain-match on set: a Domain attribute must be the
        // request host or a parent of it; single-label domains are
        // rejected unless they equal the host exactly (public-suffix
        // approximation without a public-suffix list).
        if let Some(domain) = domain_attr {
            if !domain.is_empty() {
                let domain = domain.trim_end_matches('.');
                let suffix_match =
                    request_host == domain || request_host.ends_with(&format!(".{domain}"));
                let label_count = domain.split('.').filter(|part| !part.is_empty()).count();
                // IP hosts accept only an exact Domain match (no partial
                // suffixes like Domain=0.1 for 127.0.0.1).
                let host_is_ip = request_host.parse::<std::net::IpAddr>().is_ok();
                let public_suffix = !host_is_ip && psl::suffix_str(domain) == Some(domain);
                if !suffix_match
                    || (label_count < 2 && request_host != domain)
                    || (host_is_ip && domain != request_host)
                    || public_suffix
                {
                    return;
                }
                cookie.domain = domain.to_owned();
                cookie.host_only = false;
            }
        }
        if let Some(secs) = max_age_secs {
            if secs <= 0 {
                self.cookies.remove(&(
                    cookie.domain.clone(),
                    cookie.name.clone(),
                    cookie.path.clone(),
                ));
                return;
            }
            cookie.expires_at_unix_ms =
                Some(now_unix_ms().saturating_add(secs.saturating_mul(1000)));
        } else if let Some(expires) = expires_attr {
            cookie.expires_at_unix_ms = Some(expires);
        }
        let key = (
            cookie.domain.clone(),
            cookie.name.clone(),
            cookie.path.clone(),
        );
        if !self.cookies.contains_key(&key) && self.cookies.len() >= 3000 {
            return;
        }
        self.cookies.insert(key, cookie);
    }

    /// `Cookie` header value for a URL (empty string when nothing matches).
    #[must_use]
    pub fn header_for(&self, url: &Url) -> String {
        let host = normalize_host(url.host_str().unwrap_or_default());
        let path = if url.path().is_empty() {
            "/"
        } else {
            url.path()
        };
        let mut pairs: Vec<String> = Vec::new();
        for cookie in self.cookies.values() {
            let domain_ok = if cookie.host_only {
                host == cookie.domain
            } else {
                host == cookie.domain || host.ends_with(&format!(".{}", cookie.domain))
            };
            if !domain_ok {
                continue;
            }
            let path_ok = path == cookie.path
                || (path.starts_with(cookie.path.as_str())
                    && (cookie.path.ends_with('/')
                        || path.as_bytes().get(cookie.path.len()) == Some(&b'/')));
            if !path_ok {
                continue;
            }
            if cookie.secure && url.scheme() != "https" {
                continue;
            }
            if let Some(expires) = cookie.expires_at_unix_ms {
                if expires <= now_unix_ms() {
                    continue;
                }
            }
            pairs.push(format!("{}={}", cookie.name, cookie.value));
        }
        pairs.join("; ")
    }

    /// Drops expired cookies.
    pub fn clear_expired(&mut self) {
        let now = now_unix_ms();
        self.cookies
            .retain(|_, cookie| cookie.expires_at_unix_ms.is_none_or(|e| e > now));
    }

    /// Number of stored cookies.
    #[must_use]
    pub fn len(&self) -> usize {
        self.cookies.len()
    }

    /// Returns true when the jar is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cookies.is_empty()
    }

    /// Removes all cookies.
    pub fn clear(&mut self) {
        self.cookies.clear();
    }
}

/// Normalizes a `Url::host_str()` value for cookie matching:
/// lowercases and strips the brackets around IPv6 literals
/// (`host_str` returns `"[::1]"`, cookie domains use `"::1"`).
fn normalize_host(raw: &str) -> String {
    let lowered = raw.trim_end_matches('.').to_ascii_lowercase();
    match lowered
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        Some(stripped) => stripped.to_owned(),
        None => lowered,
    }
}

/// RFC 6265 default-path for a cookie set from `url_path`.
fn default_cookie_path(url_path: &str) -> String {
    if url_path.is_empty() || !url_path.starts_with('/') {
        return "/".to_owned();
    }
    match url_path.rfind('/') {
        Some(0) | None => "/".to_owned(),
        Some(index) => url_path[..index].to_owned(),
    }
}

/// Parses an HTTP-date (`Expires` attribute) to Unix epoch milliseconds.
/// Supports IMF-fixdate and RFC 850 style dates; unparsable values
/// return `None` (attribute ignored).
fn parse_http_date(value: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let cleaned = value.replace([',', '-'], " ");
    let tokens: Vec<&str> = cleaned.split_whitespace().collect();
    let month_index = tokens
        .iter()
        .position(|token| MONTHS.contains(&token.to_ascii_lowercase().as_str()))?;
    let month_name = tokens.get(month_index)?.to_ascii_lowercase();
    let month = MONTHS
        .iter()
        .position(|name| *name == month_name)
        .map(|i| i as i64 + 1)?;
    let day: i64 = tokens.get(month_index.checked_sub(1)?)?.parse().ok()?;
    let mut year: i64 = tokens.get(month_index + 1)?.parse().ok()?;
    if year < 100 {
        year += if year < 70 { 2000 } else { 1900 };
    }
    if !(1900..=9999).contains(&year) {
        return None;
    }
    let time_token = tokens.get(month_index + 2)?;
    let mut time_parts = time_token.split(':').map(|part| part.parse::<i64>().ok());
    let (hour, minute, second) = (
        time_parts.next().flatten()?,
        time_parts.next().flatten()?,
        time_parts.next().flatten()?,
    );
    if !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86400)?
        .checked_add(hour.checked_mul(3600)?)?
        .checked_add(minute.checked_mul(60)?)?
        .checked_add(second)?;
    Some(secs.checked_mul(1000)?.max(0))
}

/// Days since 1970-01-01 for a proleptic Gregorian date
/// (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let adjusted_year = if month <= 2 { year - 1 } else { year };
    let era = if adjusted_year >= 0 {
        adjusted_year
    } else {
        adjusted_year - 399
    } / 400;
    let year_of_era = adjusted_year - era * 400;
    let month_prime = (month + 9) % 12;
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146097 + day_of_era - 719468
}

/// In-memory response cache keyed by URL string. Fase 0 enforces only a
/// per-entry size cap; a total-byte budget with eviction lands with the
/// real transport (Phase 1).
#[derive(Clone, Debug)]
pub struct ResponseCache {
    entries: BTreeMap<String, CacheEntry>,
    limits: ResourceLimits,
}

impl Default for ResponseCache {
    fn default() -> Self {
        Self::new(ResourceLimits::default())
    }
}

impl ResponseCache {
    /// Creates an empty cache enforcing `limits` on stored bodies.
    #[must_use]
    pub fn new(limits: ResourceLimits) -> Self {
        Self {
            entries: BTreeMap::new(),
            limits,
        }
    }

    /// Fresh entry for `url` at `now_unix_ms`, if any.
    #[must_use]
    pub fn get(&self, url: &Url, now_unix_ms: i64) -> Option<&CacheEntry> {
        self.entries
            .get(&url.to_string())
            .filter(|entry| entry.is_fresh(now_unix_ms))
    }

    /// Stores an entry. Bodies larger than `max_response_bytes` and
    /// entries with `max_age_secs == 0` are not stored.
    pub fn put(&mut self, entry: CacheEntry) {
        if entry.max_age_secs == 0 || entry.body.len() > self.limits.max_response_bytes {
            return;
        }
        self.entries.insert(entry.url.to_string(), entry);
    }

    /// Number of stored entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns true when the cache is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Removes all entries.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Object-safe async HTTP transport.
pub trait HttpTransport: Send + Sync {
    /// Performs one request (redirect handling may live here or in
    /// [`NetClient`]; `final_url` must reflect the last URL).
    fn fetch<'a>(
        &'a self,
        request: FetchRequest,
    ) -> BoxFuture<'a, Result<RawHttpResponse, NetError>>;

    /// Like [`HttpTransport::fetch`], but connects only to the already
    /// validated addresses when the transport supports it.
    fn fetch_pinned<'a>(
        &'a self,
        request: FetchRequest,
        _resolved: Vec<std::net::SocketAddr>,
    ) -> BoxFuture<'a, Result<RawHttpResponse, NetError>> {
        self.fetch(request)
    }
}

/// Object-safe image decoder.
pub trait ImageDecoder: Send + Sync {
    /// Decodes image bytes, enforcing `limits`.
    ///
    /// # Errors
    /// Returns [`NetError`] for unsupported/corrupt/oversized input.
    fn decode(&self, bytes: &[u8], limits: &ResourceLimits) -> Result<DecodedImage, NetError>;
}

/// High-level network client: validation, cookies, cache, size and
/// timeout enforcement on top of an [`HttpTransport`].
pub struct NetClient {
    transport: Arc<dyn HttpTransport>,
    limits: ResourceLimits,
    cookies: Mutex<CookieJar>,
    cache: Mutex<ResponseCache>,
}

impl NetClient {
    /// Creates a client with empty cookie jar and cache.
    #[must_use]
    pub fn new(transport: Arc<dyn HttpTransport>, limits: ResourceLimits) -> Self {
        Self {
            transport,
            limits,
            cookies: Mutex::new(CookieJar::new()),
            cache: Mutex::new(ResponseCache::new(limits)),
        }
    }

    /// Resource limits applied by this client.
    #[must_use]
    pub const fn limits(&self) -> ResourceLimits {
        self.limits
    }

    /// Fetches a request with validation, cache lookup (GET only),
    /// cookie handling, timeout and response-size enforcement.
    ///
    /// # Errors
    /// Returns [`NetError`] on validation, transport, timeout, or
    /// oversized-response failures.
    pub async fn fetch(&self, request: &FetchRequest) -> Result<FetchResponse, NetError> {
        self.fetch_inner(request, Vec::new()).await
    }

    /// Fetches with already-validated addresses pinned at the transport.
    pub(crate) async fn fetch_pinned(
        &self,
        request: &FetchRequest,
        resolved: Vec<std::net::SocketAddr>,
    ) -> Result<FetchResponse, NetError> {
        self.fetch_inner(request, resolved).await
    }

    async fn fetch_inner(
        &self,
        request: &FetchRequest,
        resolved: Vec<std::net::SocketAddr>,
    ) -> Result<FetchResponse, NetError> {
        validate_http_url(&request.url)?;

        let is_get = matches!(request.method, browser_core::HttpMethod::Get);
        if is_get {
            let cached = {
                let cache = lock(&self.cache)?;
                cache.get(&request.url, now_unix_ms()).cloned()
            };
            if let Some(entry) = cached {
                return Ok(FetchResponse {
                    status: entry.status,
                    headers: entry.headers,
                    body: entry.body,
                    final_url: entry.url,
                });
            }
        }

        let mut wire_request = request.clone();
        if wire_request.header("cookie").is_none() {
            let cookie_header = {
                let jar = lock(&self.cookies)?;
                jar.header_for(&request.url)
            };
            if !cookie_header.is_empty() {
                wire_request
                    .headers
                    .push(("Cookie".to_owned(), cookie_header));
            }
        }

        let raw = tokio::time::timeout(
            self.limits.request_timeout,
            self.transport.fetch_pinned(wire_request, resolved),
        )
        .await
        .map_err(|_| NetError::Timeout(self.limits.request_timeout))??;

        if raw.body.len() > self.limits.max_response_bytes {
            return Err(NetError::ResponseTooLarge {
                max: self.limits.max_response_bytes,
            });
        }

        // Persist cookies from Set-Cookie headers.
        {
            let mut jar = lock(&self.cookies)?;
            for (name, value) in &raw.headers {
                if name.eq_ignore_ascii_case("set-cookie") {
                    jar.set_from_header(value, &raw.final_url);
                }
            }
        }

        if is_get {
            let max_age = parse_max_age(&raw.headers);
            if max_age > 0 {
                let entry = CacheEntry {
                    url: request.url.clone(),
                    status: raw.status,
                    headers: raw.headers.clone(),
                    body: raw.body.clone(),
                    stored_at_unix_ms: now_unix_ms(),
                    max_age_secs: max_age,
                };
                let mut cache = lock(&self.cache)?;
                cache.put(entry);
            }
        }

        Ok(FetchResponse {
            status: raw.status,
            headers: raw.headers,
            body: raw.body,
            final_url: raw.final_url,
        })
    }
}

fn lock<T>(mutex: &Mutex<T>) -> Result<std::sync::MutexGuard<'_, T>, NetError> {
    mutex
        .lock()
        .map_err(|_| NetError::Transport("internal lock poisoned".to_owned()))
}

fn parse_max_age(headers: &[(String, String)]) -> u64 {
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("cache-control") {
            continue;
        }
        let lowered = value.to_ascii_lowercase();
        if lowered.contains("no-store") || lowered.contains("no-cache") {
            return 0;
        }
        for directive in lowered.split(',') {
            if let Some(raw_age) = directive.trim().strip_prefix("max-age=") {
                if let Ok(age) = raw_age.trim().parse::<u64>() {
                    return age;
                }
            }
        }
    }
    0
}

/// Current Unix epoch time in milliseconds.
#[must_use]
pub fn now_unix_ms() -> i64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

/// Test doubles and mock transports.
///
/// Available under `cfg(test)` or the `test-support` feature.
#[cfg(any(test, feature = "test-support"))]
pub mod mock {
    use super::*;

    /// Alias using the Phase 1 naming for the canned-response transport.
    pub type MockHttpTransport = MockTransport;

    /// Canned-response transport keyed by exact URL string.
    #[derive(Clone, Debug, Default)]
    pub struct MockTransport {
        responses: Arc<Mutex<BTreeMap<String, RawHttpResponse>>>,
    }

    impl MockTransport {
        /// Creates an empty mock transport.
        #[must_use]
        pub fn new() -> Self {
            Self::default()
        }

        /// Registers the response returned for `url`.
        pub fn respond_with(&self, url: &str, response: RawHttpResponse) {
            if let Ok(mut responses) = self.responses.lock() {
                responses.insert(url.to_owned(), response);
            }
        }
    }

    impl HttpTransport for MockTransport {
        fn fetch<'a>(
            &'a self,
            request: FetchRequest,
        ) -> BoxFuture<'a, Result<RawHttpResponse, NetError>> {
            let responses = Arc::clone(&self.responses);
            Box::pin(async move {
                let found = {
                    let locked = responses
                        .lock()
                        .map_err(|_| NetError::Transport("mock lock poisoned".to_owned()))?;
                    locked.get(&request.url.to_string()).cloned()
                };
                match found {
                    Some(response) => Ok(response),
                    None => Err(NetError::Transport(format!(
                        "no mock response for {}",
                        request.url
                    ))),
                }
            })
        }
    }

    /// Decoder returning one copied image (or an error when unset).
    #[derive(Clone, Debug, Default)]
    pub struct MockImageDecoder {
        image: Option<DecodedImage>,
    }

    impl MockImageDecoder {
        /// Creates a decoder that always fails.
        #[must_use]
        pub const fn new() -> Self {
            Self { image: None }
        }

        /// Creates a decoder returning `image` after limit checks.
        #[must_use]
        pub const fn with_image(image: DecodedImage) -> Self {
            Self { image: Some(image) }
        }
    }

    impl ImageDecoder for MockImageDecoder {
        fn decode(&self, _bytes: &[u8], limits: &ResourceLimits) -> Result<DecodedImage, NetError> {
            match &self.image {
                Some(image) => {
                    image.validate(limits).map_err(|err| {
                        NetError::UnsupportedFormat(format!("invalid mock image: {err}"))
                    })?;
                    Ok(image.clone())
                }
                None => Err(NetError::UnsupportedFormat(
                    "mock decoder has no image".to_owned(),
                )),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_url(text: &str) -> Option<Url> {
        Url::parse(text).ok()
    }

    #[test]
    fn url_validation_rules() {
        let Some(good) = parse_url("https://example.com/page") else {
            return;
        };
        assert!(validate_http_url(&good).is_ok());
        let Some(ftp) = parse_url("ftp://example.com/file") else {
            return;
        };
        assert!(matches!(
            validate_http_url(&ftp),
            Err(NetError::UnsupportedScheme(_))
        ));
        let Some(creds) = parse_url("https://user:pass@example.com/") else {
            return;
        };
        assert!(validate_http_url(&creds).is_err());
    }

    #[test]
    fn sensitive_headers_detected() {
        assert!(is_sensitive_header("Authorization"));
        assert!(is_sensitive_header(" cookie "));
        assert!(is_sensitive_header("SET-COOKIE"));
        assert!(!is_sensitive_header("Content-Type"));
        assert!(!is_sensitive_header("Accept"));
    }

    #[test]
    fn cookie_roundtrip_scoped() {
        let (Some(origin), Some(page), Some(other)) = (
            parse_url("https://example.com/login"),
            parse_url("https://example.com/page"),
            parse_url("https://other.example/"),
        ) else {
            return;
        };
        let mut jar = CookieJar::new();
        jar.set_from_header("sid=abc123; Path=/; HttpOnly", &origin);
        assert_eq!(jar.len(), 1);
        assert_eq!(jar.header_for(&page), "sid=abc123");
        assert_eq!(jar.header_for(&other), "");
    }

    #[test]
    fn cookie_expires_huge_year_does_not_panic() {
        let Some(origin) = parse_url("https://example.com/login") else {
            return;
        };
        let mut jar = CookieJar::new();
        // Year overflow must be rejected gracefully (treated as a
        // session cookie), never panic on i64 arithmetic.
        jar.set_from_header(
            "huge=1; Expires=Wed, 01 Jan 9999999999 00:00:00 GMT; Path=/",
            &origin,
        );
        assert!(jar.header_for(&origin).contains("huge=1"));
    }

    #[test]
    fn cookie_expires_huge_day_does_not_panic() {
        let Some(origin) = parse_url("https://example.com/login") else {
            return;
        };
        let mut jar = CookieJar::new();
        jar.set_from_header(
            "huge=1; Expires=Wed, 9223372036854775807 Jan 2026 00:00:00 GMT; Path=/",
            &origin,
        );
        assert!(jar.header_for(&origin).contains("huge=1"));
    }

    #[test]
    fn cookie_domain_and_path_rules() {
        let (Some(origin), Some(page), Some(sub), Some(other_path)) = (
            parse_url("https://example.com/login"),
            parse_url("https://example.com/foo/bar"),
            parse_url("https://sub.example.com/foo/bar"),
            parse_url("https://example.com/foobar"),
        ) else {
            return;
        };
        let mut jar = CookieJar::new();
        // Public-suffix style Domain is rejected.
        jar.set_from_header("a=1; Domain=com; Path=/", &origin);
        assert_eq!(jar.header_for(&page), "");
        if let (Some(multi), Some(sub_multi)) = (
            parse_url("https://shop.foo.co.uk/"),
            parse_url("https://user.github.io/"),
        ) {
            let mut suffix_jar = CookieJar::new();
            suffix_jar.set_from_header("a=1; Domain=co.uk; Path=/", &multi);
            assert_eq!(suffix_jar.header_for(&multi), "");
            suffix_jar.set_from_header("b=1; Domain=foo.co.uk; Path=/", &multi);
            assert!(suffix_jar.header_for(&multi).contains("b=1"));
            let mut github_jar = CookieJar::new();
            github_jar.set_from_header("c=1; Domain=github.io; Path=/", &sub_multi);
            assert_eq!(github_jar.header_for(&sub_multi), "");
        }
        // Unrelated Domain is rejected.
        jar.set_from_header("b=1; Domain=other.com; Path=/", &origin);
        assert_eq!(jar.header_for(&page), "");
        // Host-only cookie is not sent to subdomains.
        jar.set_from_header("host=only; Path=/", &origin);
        assert_eq!(jar.header_for(&page), "host=only");
        assert_eq!(jar.header_for(&sub), "");
        // Domain cookie IS sent to subdomains.
        jar.set_from_header("dom=shared; Domain=example.com; Path=/", &origin);
        assert!(jar.header_for(&sub).contains("dom=shared"));
        // Path boundary: /foo matches /foo/bar but not /foobar.
        jar.set_from_header("p=1; Path=/foo", &origin);
        assert!(jar.header_for(&page).contains("p=1"));
        assert!(!jar.header_for(&other_path).contains("p=1"));
        // Max-Age=0 deletes the cookie.
        jar.set_from_header("host=gone; Path=/", &origin);
        assert!(jar.header_for(&page).contains("host=gone"));
        jar.set_from_header("host=; Max-Age=0; Path=/", &origin);
        assert!(!jar.header_for(&page).contains("host=gone"));

        // Send-side host matching lowercases (uppercase URL host still
        // matches the stored domain cookie).
        if let Some(upper) = parse_url("https://EXAMPLE.COM/foo/bar") {
            assert!(jar.header_for(&upper).contains("dom=shared"));
        }
        // IP hosts: partial-suffix Domain rejected, exact match allowed.
        if let Some(ip_origin) = parse_url("http://127.0.0.1/login") {
            let mut ip_jar = CookieJar::new();
            ip_jar.set_from_header("a=1; Domain=0.1; Path=/", &ip_origin);
            assert_eq!(ip_jar.header_for(&ip_origin), "");
            ip_jar.set_from_header("b=1; Domain=127.0.0.1; Path=/", &ip_origin);
            assert!(ip_jar.header_for(&ip_origin).contains("b=1"));
        }
    }

    #[test]
    fn cookie_ipv6_and_trailing_dot_rules() {
        // IPv6 literal: exact Domain match accepted, partial rejected.
        if let Some(origin) = parse_url("http://[::1]/login") {
            let mut jar = CookieJar::new();
            jar.set_from_header("a=1; Domain=::1; Path=/", &origin);
            assert!(jar.header_for(&origin).contains("a=1"));
            let mut fresh = CookieJar::new();
            fresh.set_from_header("b=1; Domain=0:1; Path=/", &origin);
            assert!(!fresh.header_for(&origin).contains("b=1"));
            assert_eq!(fresh.header_for(&origin), "");
        }
        // Trailing-dot host normalizes to the same host (Fase 9 audit):
        // cookies and origins treat `example.com.` as `example.com`.
        if let Some(origin) = parse_url("https://example.com./login") {
            if origin.host_str() == Some("example.com.") {
                let mut jar = CookieJar::new();
                jar.set_from_header("t=1; Domain=example.com; Path=/", &origin);
                assert!(jar.header_for(&origin).contains("t=1"));
            }
        }
    }

    #[test]
    fn cache_freshness_window() {
        let Some(url) = parse_url("https://example.com/") else {
            return;
        };
        let entry = CacheEntry {
            url,
            status: 200,
            headers: Vec::new(),
            body: Vec::new(),
            stored_at_unix_ms: 1_000,
            max_age_secs: 60,
        };
        assert!(entry.is_fresh(30_000));
        assert!(!entry.is_fresh(61_001));
        assert!(!entry.is_fresh(500));
    }
}
