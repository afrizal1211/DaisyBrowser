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

/// Byte-bounded LRU response cache (Fase 1).
pub mod cache;
/// Manual redirect loop and per-tab client (Fase 1).
pub mod client;
/// Per-tab cookie isolation (Fase 1).
pub mod cookie_jar;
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
    /// Domain (host-only when no `Domain` attribute was present).
    pub domain: String,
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
        let mut cookie = Cookie {
            name: name.to_owned(),
            value: value.trim().to_owned(),
            domain: request_url.host_str().unwrap_or_default().to_owned(),
            path: "/".to_owned(),
            secure: false,
            http_only: false,
            expires_at_unix_ms: None,
        };
        for attribute in parts {
            let attribute = attribute.trim();
            if let Some((key, attr_value)) = attribute.split_once('=') {
                match key.trim().to_ascii_lowercase().as_str() {
                    "domain" => {
                        cookie.domain = attr_value
                            .trim()
                            .trim_start_matches('.')
                            .to_ascii_lowercase();
                    }
                    "path" => cookie.path = attr_value.trim().to_owned(),
                    "max-age" => {
                        if let Ok(secs) = attr_value.trim().parse::<i64>() {
                            cookie.expires_at_unix_ms =
                                Some(now_unix_ms().saturating_add(secs.saturating_mul(1000)));
                        }
                    }
                    _ => {}
                }
            } else if attribute.eq_ignore_ascii_case("secure") {
                cookie.secure = true;
            } else if attribute.eq_ignore_ascii_case("httponly") {
                cookie.http_only = true;
            }
        }
        let key = (
            cookie.domain.clone(),
            cookie.name.clone(),
            cookie.path.clone(),
        );
        self.cookies.insert(key, cookie);
    }

    /// `Cookie` header value for a URL (empty string when nothing matches).
    #[must_use]
    pub fn header_for(&self, url: &Url) -> String {
        let host = url.host_str().unwrap_or_default();
        let path = if url.path().is_empty() {
            "/"
        } else {
            url.path()
        };
        let mut pairs: Vec<String> = Vec::new();
        for cookie in self.cookies.values() {
            let domain_ok = host == cookie.domain || host.ends_with(&format!(".{}", cookie.domain));
            if !domain_ok {
                continue;
            }
            if !path.starts_with(cookie.path.as_str()) {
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
            self.transport.fetch(wire_request),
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
