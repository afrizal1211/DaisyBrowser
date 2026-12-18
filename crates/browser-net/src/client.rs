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
use std::time::Duration;

use browser_core::{
    CancellationToken, ContainerId, CspPolicy, DohConfig, DownloadEvent, DownloadId,
    DownloadObserver, DownloadProgress, DownloadRequest, FetchRequest, FetchResponse, HttpMethod,
    Origin, ResourceLimits, TabId, TabMode, Url,
};
use futures_util::StreamExt;

use super::blocker::{BlockerResource, HostBlocker, RuleOutcome};
use super::cache::{ByteLruCache, PartitionedCache};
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

/// Sent when a wire request carries no `User-Agent` of its own: many
/// sites serve degraded or minimal HTML to requests without one, so
/// a page-supplied value always wins over this default.
const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko) Daisy/1.1.0 Safari/605.1.15";

/// Generic document-capable `Accept`, added only to inner-loop GET
/// requests (documents and subresources alike; the generic value is
/// harmless for both). The CORS loop deliberately leaves `Accept`
/// untouched so page script keeps control of it.
const DEFAULT_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";

fn add_default_user_agent(headers: &mut Vec<(String, String)>) {
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("user-agent"))
    {
        headers.push(("User-Agent".to_owned(), DEFAULT_USER_AGENT.to_owned()));
    }
}

/// Client hint advertising the OS color scheme, as Chrome/Firefox
/// send it: some sites (Google homepage) serve their dark stylesheet
/// only when this hint says `dark`. A page-supplied value wins.
fn add_color_scheme_hint(headers: &mut Vec<(String, String)>) {
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("sec-ch-prefers-color-scheme"))
    {
        headers.push((
            "Sec-CH-Prefers-Color-Scheme".to_owned(),
            if browser_core::system_prefers_dark() {
                "dark"
            } else {
                "light"
            }
            .to_owned(),
        ));
    }
}

fn add_default_accept(headers: &mut Vec<(String, String)>) {
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("accept"))
    {
        headers.push(("Accept".to_owned(), DEFAULT_ACCEPT.to_owned()));
    }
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

/// How a DoH endpoint carries queries.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DohFormat {
    /// JSON API (`application/dns-json`, GET).
    #[default]
    Json,
    /// Wire format (`application/dns-message`, POST).
    Wire,
}

const MAX_DOH_JSON_DEPTH: usize = 32;
const MAX_DOH_JSON_NODES: usize = 100_000;
const MAX_DOH_ADDRESSES: usize = 64;
const MAX_DOH_ANSWERS: usize = 256;

static NEXT_DOH_QUERY_ID: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(1);

/// HTTPS DNS-over-HTTPS resolver.
///
/// Only `https` endpoints are accepted; the production transport
/// ([`super::reqwest_transport::ReqwestTransport`]) uses rustls with
/// certificate verification. Responses are bounded by the configured
/// timeout and byte cap before parsing.
pub struct DohResolver {
    endpoint: Url,
    format: DohFormat,
    timeout: Duration,
    max_response_bytes: usize,
    transport: Arc<dyn HttpTransport>,
}

impl DohResolver {
    /// Builds a resolver from `config`, or `None` when DoH is disabled.
    ///
    /// # Errors
    /// Returns [`NetError`] when the endpoint is not a credential-free
    /// HTTPS URL.
    pub fn new(
        config: &DohConfig,
        limits: &ResourceLimits,
        transport: Arc<dyn HttpTransport>,
    ) -> Result<Option<Self>, NetError> {
        let Some(endpoint) = &config.endpoint else {
            return Ok(None);
        };
        validate_http_url(endpoint)?;
        if endpoint.scheme() != "https" {
            return Err(NetError::UnsupportedScheme(endpoint.scheme().to_owned()));
        }
        let configured_timeout = if config.timeout_ms == 0 {
            limits.request_timeout
        } else {
            Duration::from_millis(config.timeout_ms)
        };
        let timeout = if limits.request_timeout.is_zero() {
            configured_timeout
        } else {
            configured_timeout.min(limits.request_timeout)
        };
        let configured_max = if config.max_response_bytes == 0 {
            limits.max_doh_response_bytes
        } else {
            config.max_response_bytes
        };
        let max_response_bytes = configured_max.min(limits.max_doh_response_bytes);
        Ok(Some(Self {
            endpoint: endpoint.clone(),
            format: DohFormat::Json,
            timeout,
            max_response_bytes,
            transport,
        }))
    }

    /// Selects the payload format (JSON by default).
    #[must_use]
    pub fn with_format(mut self, format: DohFormat) -> Self {
        self.format = format;
        self
    }

    /// Payload format in use.
    #[must_use]
    pub const fn format(&self) -> DohFormat {
        self.format
    }

    /// Per-query timeout.
    #[must_use]
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Maximum accepted response body size.
    #[must_use]
    pub const fn max_response_bytes(&self) -> usize {
        self.max_response_bytes
    }

    /// Resolves `host` to A and AAAA addresses.
    ///
    /// # Errors
    /// Returns [`NetError`] for transport/timeout/size failures and for
    /// malformed payloads. No system-DNS fallback happens here: when DoH
    /// is configured it is authoritative.
    pub async fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, NetError> {
        let host = host.trim().trim_end_matches('.');
        if host.is_empty() {
            return Err(NetError::InvalidUrl("empty DoH host".to_owned()));
        }
        let bare_host = host
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .unwrap_or(host);
        if let Ok(ip) = bare_host.parse::<IpAddr>() {
            return Ok(vec![ip]);
        }
        let mut addresses: Vec<IpAddr> = Vec::new();
        for qtype in [1u16, 28u16] {
            for ip in self.query(bare_host, qtype).await? {
                if addresses.contains(&ip) {
                    continue;
                }
                if addresses.len() >= MAX_DOH_ADDRESSES {
                    return Err(NetError::Transport("too many DoH addresses".to_owned()));
                }
                addresses.push(ip);
            }
        }
        if addresses.is_empty() {
            return Err(NetError::Transport(format!(
                "DoH returned no addresses for {bare_host}"
            )));
        }
        Ok(addresses)
    }

    async fn query(&self, host: &str, qtype: u16) -> Result<Vec<IpAddr>, NetError> {
        let (request, wire_id) = match self.format {
            DohFormat::Json => {
                let mut url = self.endpoint.clone();
                url.query_pairs_mut()
                    .append_pair("name", host)
                    .append_pair("type", if qtype == 1 { "A" } else { "AAAA" });
                let mut request = FetchRequest::get(url);
                request
                    .headers
                    .push(("Accept".to_owned(), "application/dns-json".to_owned()));
                (request, None)
            }
            DohFormat::Wire => {
                let id = NEXT_DOH_QUERY_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let body = build_dns_query(host, qtype, id)?;
                let request = FetchRequest {
                    url: self.endpoint.clone(),
                    method: HttpMethod::Post,
                    headers: vec![
                        (
                            "Content-Type".to_owned(),
                            "application/dns-message".to_owned(),
                        ),
                        ("Accept".to_owned(), "application/dns-message".to_owned()),
                    ],
                    body: Some(body),
                };
                (request, Some(id))
            }
        };
        let raw = tokio::time::timeout(self.timeout, self.transport.fetch(request))
            .await
            .map_err(|_| NetError::Timeout(self.timeout))??;
        if !(200..=299).contains(&raw.status) {
            return Err(NetError::Transport(format!(
                "DoH endpoint returned HTTP status {}",
                raw.status
            )));
        }
        if raw.body.len() > self.max_response_bytes {
            return Err(NetError::ResponseTooLarge {
                max: self.max_response_bytes,
            });
        }
        match self.format {
            DohFormat::Json => {
                let root = JsonParser::new(&raw.body).parse()?;
                json_doh_addresses(&root)
            }
            DohFormat::Wire => {
                let id = wire_id
                    .ok_or_else(|| NetError::Transport("missing DoH query id".to_owned()))?;
                let (rcode, addresses) = parse_doh_wire(&raw.body, id)?;
                match rcode {
                    0 => Ok(addresses),
                    3 => Ok(Vec::new()),
                    other => Err(NetError::Transport(format!(
                        "DoH server returned DNS error code {other}"
                    ))),
                }
            }
        }
    }
}

fn doh_json_error(reason: &str) -> NetError {
    NetError::Transport(format!("invalid DoH JSON: {reason}"))
}

#[derive(Debug)]
enum JsonValue {
    Null,
    Bool,
    Number(String),
    String(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    nodes: usize,
}

impl<'a> JsonParser<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            nodes: 0,
        }
    }

    fn parse(mut self) -> Result<JsonValue, NetError> {
        let value = self.parse_value(0)?;
        self.skip_ws();
        if self.pos == self.bytes.len() {
            Ok(value)
        } else {
            Err(doh_json_error("trailing data"))
        }
    }

    fn skip_ws(&mut self) {
        while let Some(byte) = self.bytes.get(self.pos).copied() {
            if matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos = self.pos.saturating_add(1);
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, NetError> {
        if depth > MAX_DOH_JSON_DEPTH {
            return Err(doh_json_error("nesting too deep"));
        }
        self.nodes = self.nodes.saturating_add(1);
        if self.nodes > MAX_DOH_JSON_NODES {
            return Err(doh_json_error("too many values"));
        }
        self.skip_ws();
        match self.bytes.get(self.pos).copied() {
            Some(b'{') => self.parse_object(depth),
            Some(b'[') => self.parse_array(depth),
            Some(b'"') => self.parse_string().map(JsonValue::String),
            Some(b't') => {
                self.expect_literal(b"true")?;
                Ok(JsonValue::Bool)
            }
            Some(b'f') => {
                self.expect_literal(b"false")?;
                Ok(JsonValue::Bool)
            }
            Some(b'n') => {
                self.expect_literal(b"null")?;
                Ok(JsonValue::Null)
            }
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            _ => Err(doh_json_error("unexpected token")),
        }
    }

    fn expect_literal(&mut self, literal: &[u8]) -> Result<(), NetError> {
        let end = self.pos.saturating_add(literal.len());
        if self.bytes.get(self.pos..end) == Some(literal) {
            self.pos = end;
            Ok(())
        } else {
            Err(doh_json_error("invalid literal"))
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, NetError> {
        self.pos = self.pos.saturating_add(1);
        let mut fields: Vec<(String, JsonValue)> = Vec::new();
        self.skip_ws();
        if self.bytes.get(self.pos).copied() == Some(b'}') {
            self.pos = self.pos.saturating_add(1);
            return Ok(JsonValue::Object(fields));
        }
        loop {
            self.skip_ws();
            if self.bytes.get(self.pos).copied() != Some(b'"') {
                return Err(doh_json_error("object key must be a string"));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.bytes.get(self.pos).copied() != Some(b':') {
                return Err(doh_json_error("missing colon"));
            }
            self.pos = self.pos.saturating_add(1);
            let value = self.parse_value(depth.saturating_add(1))?;
            fields.push((key, value));
            self.skip_ws();
            match self.bytes.get(self.pos).copied() {
                Some(b',') => self.pos = self.pos.saturating_add(1),
                Some(b'}') => {
                    self.pos = self.pos.saturating_add(1);
                    return Ok(JsonValue::Object(fields));
                }
                _ => return Err(doh_json_error("expected , or }")),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, NetError> {
        self.pos = self.pos.saturating_add(1);
        let mut items: Vec<JsonValue> = Vec::new();
        self.skip_ws();
        if self.bytes.get(self.pos).copied() == Some(b']') {
            self.pos = self.pos.saturating_add(1);
            return Ok(JsonValue::Array(items));
        }
        loop {
            let value = self.parse_value(depth.saturating_add(1))?;
            items.push(value);
            self.skip_ws();
            match self.bytes.get(self.pos).copied() {
                Some(b',') => self.pos = self.pos.saturating_add(1),
                Some(b']') => {
                    self.pos = self.pos.saturating_add(1);
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err(doh_json_error("expected , or ]")),
            }
        }
    }

    fn parse_number(&mut self) -> Result<JsonValue, NetError> {
        let start = self.pos;
        while let Some(byte) = self.bytes.get(self.pos).copied() {
            if byte.is_ascii_digit() || matches!(byte, b'-' | b'+' | b'.' | b'e' | b'E') {
                self.pos = self.pos.saturating_add(1);
            } else {
                break;
            }
        }
        let slice = self.bytes.get(start..self.pos).unwrap_or_default();
        let text = std::str::from_utf8(slice).map_err(|_| doh_json_error("invalid number"))?;
        if text.is_empty() || !text.bytes().any(|byte| byte.is_ascii_digit()) {
            return Err(doh_json_error("invalid number"));
        }
        Ok(JsonValue::Number(text.to_owned()))
    }

    fn parse_string(&mut self) -> Result<String, NetError> {
        if self.bytes.get(self.pos).copied() != Some(b'"') {
            return Err(doh_json_error("expected string"));
        }
        self.pos = self.pos.saturating_add(1);
        let mut out = String::new();
        loop {
            let byte = self
                .bytes
                .get(self.pos)
                .copied()
                .ok_or_else(|| doh_json_error("unterminated string"))?;
            match byte {
                b'"' => {
                    self.pos = self.pos.saturating_add(1);
                    return Ok(out);
                }
                b'\\' => {
                    self.pos = self.pos.saturating_add(1);
                    let escape = self
                        .bytes
                        .get(self.pos)
                        .copied()
                        .ok_or_else(|| doh_json_error("unterminated escape"))?;
                    self.pos = self.pos.saturating_add(1);
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let first = self.hex4()?;
                            let code = if (0xd800..=0xdbff).contains(&first) {
                                if self.bytes.get(self.pos).copied() == Some(b'\\')
                                    && self.bytes.get(self.pos.saturating_add(1)).copied()
                                        == Some(b'u')
                                {
                                    self.pos = self.pos.saturating_add(2);
                                    let second = self.hex4()?;
                                    if (0xdc00..=0xdfff).contains(&second) {
                                        0x10000 + ((first - 0xd800) << 10) + (second - 0xdc00)
                                    } else {
                                        0xfffd
                                    }
                                } else {
                                    0xfffd
                                }
                            } else if (0xdc00..=0xdfff).contains(&first) {
                                0xfffd
                            } else {
                                first
                            };
                            out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                        }
                        _ => return Err(doh_json_error("invalid escape")),
                    }
                }
                byte if byte < 0x20 => {
                    return Err(doh_json_error("control byte in string"));
                }
                _ => {
                    // Decode one UTF-8 scalar at a time: re-scanning the
                    // whole remainder per character would be quadratic.
                    let width = match byte {
                        0x00..=0x7f => 1,
                        0xc2..=0xdf => 2,
                        0xe0..=0xef => 3,
                        0xf0..=0xf4 => 4,
                        _ => return Err(doh_json_error("invalid UTF-8")),
                    };
                    let end = self.pos.saturating_add(width);
                    let chunk = self
                        .bytes
                        .get(self.pos..end)
                        .ok_or_else(|| doh_json_error("truncated UTF-8"))?;
                    let text =
                        std::str::from_utf8(chunk).map_err(|_| doh_json_error("invalid UTF-8"))?;
                    let ch = text
                        .chars()
                        .next()
                        .ok_or_else(|| doh_json_error("invalid UTF-8"))?;
                    out.push(ch);
                    self.pos = end;
                }
            }
        }
    }

    fn hex4(&mut self) -> Result<u32, NetError> {
        let mut value = 0u32;
        for _ in 0..4 {
            let byte = self
                .bytes
                .get(self.pos)
                .copied()
                .ok_or_else(|| doh_json_error("short unicode escape"))?;
            let digit = match byte {
                b'0'..=b'9' => u32::from(byte - b'0'),
                b'a'..=b'f' => u32::from(byte - b'a') + 10,
                b'A'..=b'F' => u32::from(byte - b'A') + 10,
                _ => return Err(doh_json_error("invalid unicode escape")),
            };
            value = value.saturating_mul(16).saturating_add(digit);
            self.pos = self.pos.saturating_add(1);
        }
        Ok(value)
    }
}

fn json_doh_addresses(root: &JsonValue) -> Result<Vec<IpAddr>, NetError> {
    let JsonValue::Object(fields) = root else {
        return Err(doh_json_error("root is not an object"));
    };
    let mut status: Option<i64> = None;
    let mut addresses: Vec<IpAddr> = Vec::new();
    for (key, value) in fields {
        match (key.as_str(), value) {
            ("Status", JsonValue::Number(text)) => status = text.parse::<i64>().ok(),
            ("Answer", JsonValue::Array(answers)) => {
                for answer in answers {
                    let JsonValue::Object(entries) = answer else {
                        continue;
                    };
                    let mut record_type: Option<i64> = None;
                    let mut data: Option<&str> = None;
                    for (entry_key, entry_value) in entries {
                        match (entry_key.as_str(), entry_value) {
                            ("type", JsonValue::Number(text)) => {
                                record_type = text.parse::<i64>().ok();
                            }
                            ("data", JsonValue::String(text)) => data = Some(text.as_str()),
                            _ => {}
                        }
                    }
                    if !matches!(record_type, Some(1 | 28)) {
                        continue;
                    }
                    let Some(data) = data else {
                        continue;
                    };
                    let Ok(ip) = data.parse::<IpAddr>() else {
                        continue;
                    };
                    if addresses.contains(&ip) {
                        continue;
                    }
                    if addresses.len() >= MAX_DOH_ADDRESSES {
                        return Err(NetError::Transport("too many DoH addresses".to_owned()));
                    }
                    addresses.push(ip);
                }
            }
            _ => {}
        }
    }
    if let Some(status) = status {
        if status != 0 && status != 3 {
            return Err(NetError::Transport(format!(
                "DoH server returned status {status}"
            )));
        }
    }
    Ok(addresses)
}

fn build_dns_query(host: &str, qtype: u16, id: u16) -> Result<Vec<u8>, NetError> {
    let host = host.trim().trim_end_matches('.');
    if host.is_empty() || host.len() > 253 {
        return Err(NetError::InvalidUrl("invalid DoH host".to_owned()));
    }
    let mut out = Vec::with_capacity(12 + host.len() + 6);
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&0x0100u16.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&[0u8; 6]);
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 || !label.is_ascii() {
            return Err(NetError::InvalidUrl("invalid DoH host label".to_owned()));
        }
        let length = u8::try_from(label.len())
            .map_err(|_| NetError::InvalidUrl("DoH host label too long".to_owned()))?;
        out.push(length);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    out.extend_from_slice(&qtype.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    Ok(out)
}

fn parse_doh_wire(message: &[u8], expected_id: u16) -> Result<(u8, Vec<IpAddr>), NetError> {
    let [id_hi, id_lo, flags_hi, flags_lo, q_hi, q_lo, a_hi, a_lo, ..] = message else {
        return Err(NetError::Transport("short DoH wire response".to_owned()));
    };
    let id = u16::from_be_bytes([*id_hi, *id_lo]);
    if id != expected_id {
        return Err(NetError::Transport("DoH response id mismatch".to_owned()));
    }
    let flags = u16::from_be_bytes([*flags_hi, *flags_lo]);
    if flags & 0x8000 == 0 {
        return Err(NetError::Transport(
            "DoH payload is not a response".to_owned(),
        ));
    }
    if flags & 0x0200 != 0 {
        return Err(NetError::Transport("DoH response is truncated".to_owned()));
    }
    let rcode = (flags & 0x000f) as u8;
    let questions = u16::from_be_bytes([*q_hi, *q_lo]);
    let answers = u16::from_be_bytes([*a_hi, *a_lo]);
    let mut pos = 12usize;
    for _ in 0..questions {
        pos = skip_dns_name(message, pos)?;
        pos = pos
            .checked_add(4)
            .filter(|end| *end <= message.len())
            .ok_or_else(|| NetError::Transport("truncated DoH question".to_owned()))?;
    }
    let mut addresses: Vec<IpAddr> = Vec::new();
    for _ in 0..usize::from(answers).min(MAX_DOH_ANSWERS) {
        pos = skip_dns_name(message, pos)?;
        let fixed_end = pos.saturating_add(10);
        let Some([type_hi, type_lo, class_hi, class_lo, _, _, _, _, len_hi, len_lo]) =
            message.get(pos..fixed_end)
        else {
            return Err(NetError::Transport("truncated DoH answer".to_owned()));
        };
        let record_type = u16::from_be_bytes([*type_hi, *type_lo]);
        let class = u16::from_be_bytes([*class_hi, *class_lo]);
        let length = usize::from(u16::from_be_bytes([*len_hi, *len_lo]));
        pos = fixed_end;
        let end = pos
            .checked_add(length)
            .filter(|end| *end <= message.len())
            .ok_or_else(|| NetError::Transport("truncated DoH rdata".to_owned()))?;
        let rdata = message.get(pos..end).unwrap_or_default();
        if class == 1 {
            if record_type == 1 {
                if let [a, b, c, d] = rdata {
                    push_doh_ip(&mut addresses, IpAddr::V4(Ipv4Addr::new(*a, *b, *c, *d)))?;
                }
            } else if record_type == 28 {
                if let Ok(octets) = <[u8; 16]>::try_from(rdata) {
                    push_doh_ip(&mut addresses, IpAddr::V6(std::net::Ipv6Addr::from(octets)))?;
                }
            }
        }
        pos = end;
    }
    Ok((rcode, addresses))
}

fn push_doh_ip(addresses: &mut Vec<IpAddr>, ip: IpAddr) -> Result<(), NetError> {
    if addresses.contains(&ip) {
        return Ok(());
    }
    if addresses.len() >= MAX_DOH_ADDRESSES {
        return Err(NetError::Transport("too many DoH addresses".to_owned()));
    }
    addresses.push(ip);
    Ok(())
}

fn skip_dns_name(message: &[u8], start: usize) -> Result<usize, NetError> {
    let mut pos = start;
    let mut jumps = 0usize;
    let mut end: Option<usize> = None;
    loop {
        let length = *message
            .get(pos)
            .ok_or_else(|| NetError::Transport("truncated DoH name".to_owned()))?;
        match length & 0xc0 {
            0xc0 => {
                let low = *message
                    .get(pos.saturating_add(1))
                    .ok_or_else(|| NetError::Transport("truncated DoH pointer".to_owned()))?;
                let target = (usize::from(length & 0x3f) << 8) | usize::from(low);
                if target >= message.len() {
                    return Err(NetError::Transport("DoH pointer out of range".to_owned()));
                }
                jumps = jumps.saturating_add(1);
                if jumps > 32 {
                    return Err(NetError::Transport("DoH compression loop".to_owned()));
                }
                if end.is_none() {
                    end = Some(pos.saturating_add(2));
                }
                pos = target;
            }
            0x00 => {
                if length == 0 {
                    return Ok(end.unwrap_or(pos.saturating_add(1)));
                }
                let next = pos
                    .checked_add(1 + usize::from(length))
                    .filter(|next| *next <= message.len())
                    .ok_or_else(|| NetError::Transport("truncated DoH label".to_owned()))?;
                pos = next;
            }
            _ => return Err(NetError::Transport("unsupported DoH label type".to_owned())),
        }
    }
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
    cache: Mutex<PartitionedCache>,
    jars: TabCookieJars,
    tab_modes: Mutex<BTreeMap<TabId, TabMode>>,
    tab_containers: Mutex<BTreeMap<TabId, ContainerId>>,
    private_caches: Mutex<BTreeMap<TabId, ByteLruCache>>,
    hsts: Mutex<HstsStore>,
    blocker: Mutex<HostBlocker>,
    csp_policies: Mutex<BTreeMap<TabId, (Origin, Vec<CspPolicy>)>>,
    tab_generations: Mutex<BTreeMap<TabId, u64>>,
    doh: Mutex<Option<Arc<DohResolver>>>,
}

impl TabbedNetClient {
    /// Creates a client. The cache budget is 4x the single-response cap.
    #[must_use]
    pub fn new(transport: Arc<dyn HttpTransport>, limits: ResourceLimits) -> Self {
        let mut blocker = HostBlocker::new();
        blocker.set_max_filter_rules(limits.max_filter_rules);
        Self {
            cache: Mutex::new(PartitionedCache::new(cache_budget_bytes(&limits), limits)),
            transport,
            stream_transport: Mutex::new(None),
            limits,
            jars: TabCookieJars::new(),
            tab_modes: Mutex::new(BTreeMap::new()),
            tab_containers: Mutex::new(BTreeMap::new()),
            private_caches: Mutex::new(BTreeMap::new()),
            hsts: Mutex::new(HstsStore::new(super::hsts::MAX_HSTS_ENTRIES)),
            blocker: Mutex::new(blocker),
            csp_policies: Mutex::new(BTreeMap::new()),
            tab_generations: Mutex::new(BTreeMap::new()),
            doh: Mutex::new(None),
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

    /// Registers a tab's container and privacy mode. Switching container
    /// drops the tab's existing jars so no cookie crosses identities.
    pub fn open_tab_in_container(&self, tab: TabId, mode: TabMode, container: ContainerId) {
        let changed = match self.tab_containers.lock() {
            Ok(mut containers) => containers.insert(tab, container) != Some(container),
            Err(_) => false,
        };
        if changed {
            let _removed = self.jars.remove_tab(tab);
            // Private caches are per tab, not per container: drop them
            // on an identity switch so old-container responses are gone.
            self.drop_private_cache(tab);
        }
        self.open_tab(tab, mode);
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

    /// Container assigned to `tab` (default profile when unregistered).
    #[must_use]
    pub fn container_for_tab(&self, tab: TabId) -> ContainerId {
        match self.tab_containers.lock() {
            Ok(containers) => containers.get(&tab).copied().unwrap_or_default(),
            // Fail closed to an unused partition rather than the
            // default one when the map is poisoned.
            Err(_) => ContainerId::new(u64::MAX),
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
        let container_removed = match self.tab_containers.lock() {
            Ok(mut containers) => containers.remove(&tab).is_some(),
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
        cookies_removed || cache_removed || mode_removed || container_removed || csp_removed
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

    /// Adds one EasyList/uBlock-style URL rule to the blocker. Returns
    /// true when the rule was accepted.
    pub fn add_filter_rule(&self, rule: &str) -> bool {
        match self.blocker.lock() {
            Ok(mut blocker) => blocker.add_filter_rule(rule) == RuleOutcome::Accepted,
            Err(_) => false,
        }
    }

    /// Loads a newline-separated rule list; returns the accepted count.
    pub fn load_filter_list(&self, text: &str) -> usize {
        match self.blocker.lock() {
            Ok(mut blocker) => blocker.load_filter_list(text),
            Err(_) => 0,
        }
    }

    /// Number of accepted URL filter rules.
    #[must_use]
    pub fn filter_rule_count(&self) -> usize {
        match self.blocker.lock() {
            Ok(blocker) => blocker.filter_rule_count(),
            Err(_) => 0,
        }
    }

    /// Number of live HSTS entries (Fase 9; exposed for tests).
    #[must_use]
    pub fn hsts_len(&self) -> usize {
        self.hsts.lock().map_or(0, |store| store.len())
    }

    /// Configures DNS-over-HTTPS for page-initiated fetches. A `None`
    /// endpoint disables DoH and restores system resolution.
    ///
    /// # Errors
    /// Returns [`NetError`] when the endpoint is not HTTPS or the DoH
    /// slot is poisoned.
    pub fn set_doh_config(&self, config: &DohConfig) -> Result<(), NetError> {
        let resolver = DohResolver::new(config, &self.limits, Arc::clone(&self.transport))?;
        let mut slot = self
            .doh
            .lock()
            .map_err(|_| NetError::Transport("DoH lock poisoned".to_owned()))?;
        *slot = resolver.map(Arc::new);
        Ok(())
    }

    /// Whether a DoH resolver is configured.
    #[must_use]
    pub fn doh_enabled(&self) -> bool {
        self.doh.lock().map(|slot| slot.is_some()).unwrap_or(false)
    }

    /// Resolves a page-initiated target and rejects every non-public
    /// address, whether it came from DoH or system DNS. IPv4-mapped
    /// IPv6 addresses are judged by their embedded IPv4 address by
    /// [`ip_is_blocked`].
    async fn resolve_page_target(&self, url: &Url) -> Result<Vec<SocketAddr>, NetError> {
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
        let resolver = match self.doh.lock() {
            Ok(slot) => slot.clone(),
            Err(_) => None,
        };
        let addresses: Vec<IpAddr> = match resolver {
            Some(resolver) => resolver.resolve(bare_host).await?,
            None => {
                let dns_error =
                    || NetError::Transport(format!("DNS resolution failed for host {host}"));
                let resolved = tokio::time::timeout(
                    self.limits.request_timeout,
                    tokio::net::lookup_host((host.to_owned(), port)),
                )
                .await;
                match resolved {
                    Ok(Ok(addrs)) => addrs.map(|addr| addr.ip()).collect(),
                    Ok(Err(_)) => return Err(dns_error()),
                    Err(_) => return Err(NetError::Timeout(self.limits.request_timeout)),
                }
            }
        };
        let mut pinned: Vec<SocketAddr> = Vec::new();
        for ip in addresses {
            if ip_is_blocked(ip) {
                return Err(NetError::BlockedAddress(ip.to_string()));
            }
            let addr = SocketAddr::new(ip, port);
            if !pinned.contains(&addr) {
                pinned.push(addr);
            }
        }
        if pinned.is_empty() {
            return Err(NetError::Transport(format!(
                "DNS resolution failed for host {host}"
            )));
        }
        Ok(pinned)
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
        let container = self.container_for_tab(tab);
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
                pinned = self.resolve_page_target(&current_url).await?;
            }
            let mut wire = FetchRequest::get(current_url.clone());
            let cookie_header = self.jars.header_for_in(tab, container, &current_url);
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
                    self.jars
                        .set_from_header_in(tab, container, value, &response.final_url)?;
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
        let container = self.container_for_tab(tab);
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
            let pinned = self.resolve_page_target(&current.url).await?;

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
            add_default_user_agent(&mut wire.headers);
            add_color_scheme_hint(&mut wire.headers);
            wire.headers
                .push(("Origin".to_owned(), origin_value.clone()));
            if credentials == CredentialsMode::Include {
                let cookie_header = self.jars.header_for_in(tab, container, &current.url);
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
                        self.jars
                            .set_from_header_in(tab, container, value, &response.final_url)?;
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
        let container = self.container_for_tab(tab);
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
                pinned = self.resolve_page_target(&current.url).await?;
            }
            let hop_is_get = matches!(current.method, HttpMethod::Get);

            // Build the wire request before the cache lookup so the
            // `Vary` snapshot is taken from the headers actually sent.
            let mut wire = current.clone();
            wire.headers
                .retain(|(name, _)| !name.eq_ignore_ascii_case("cookie"));
            let cookie_header = self.jars.header_for_in(tab, container, &current.url);
            let sent_cookie = !cookie_header.is_empty();
            if sent_cookie {
                wire.headers.push(("Cookie".to_owned(), cookie_header));
            }
            add_default_user_agent(&mut wire.headers);
            add_color_scheme_hint(&mut wire.headers);
            if hop_is_get {
                add_default_accept(&mut wire.headers);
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
                        cache.get(container, &current.url, &snapshot_headers, now)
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
                    self.jars
                        .set_from_header_in(tab, container, value, &raw.final_url)?;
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
                            cache.put(container, entry, &snapshot_headers);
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

    #[tokio::test]
    async fn tab_fetch_adds_default_user_agent_and_accept() {
        let Some(ok) = raw(200, Vec::new(), b"ok".to_vec(), "https://example.com/") else {
            return;
        };
        let transport = Arc::new(RecordingTransport::new(vec![ok]));
        let client = TabbedNetClient::new(transport.clone(), ResourceLimits::default());
        let Some(url) = parse_url("https://example.com/") else {
            return;
        };
        let result = client
            .fetch_for_tab(TabId::new(1), &FetchRequest::get(url))
            .await;
        assert!(result.is_ok());
        let recorded = transport.recorded();
        assert_eq!(recorded.len(), 1);
        let Some(sent) = recorded.first() else {
            return;
        };
        assert_eq!(
            sent.header("user-agent"),
            Some(
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko) Daisy/1.1.0 Safari/605.1.15"
            )
        );
        assert_eq!(
            sent.header("accept"),
            Some("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
        );
    }

    #[tokio::test]
    async fn tab_fetch_preserves_custom_user_agent_and_accept() {
        let Some(ok) = raw(200, Vec::new(), b"ok".to_vec(), "https://example.com/") else {
            return;
        };
        let transport = Arc::new(RecordingTransport::new(vec![ok]));
        let client = TabbedNetClient::new(transport.clone(), ResourceLimits::default());
        let Some(url) = parse_url("https://example.com/") else {
            return;
        };
        let request = FetchRequest {
            url,
            method: HttpMethod::Get,
            headers: vec![
                ("user-agent".to_owned(), "Custom/9".to_owned()),
                ("accept".to_owned(), "application/json".to_owned()),
            ],
            body: None,
        };
        let result = client.fetch_for_tab(TabId::new(1), &request).await;
        assert!(result.is_ok());
        let recorded = transport.recorded();
        assert_eq!(recorded.len(), 1);
        let Some(sent) = recorded.first() else {
            return;
        };
        assert_eq!(sent.header("user-agent"), Some("Custom/9"));
        assert_eq!(sent.header("accept"), Some("application/json"));
        assert_eq!(
            sent.headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("user-agent"))
                .count(),
            1
        );
        assert_eq!(
            sent.headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("accept"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn cors_fetch_adds_default_user_agent_without_accept() {
        let Some(ok) = cors_response(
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
        let transport = Arc::new(RecordingTransport::new(vec![ok]));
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
        let recorded = transport.recorded();
        assert_eq!(recorded.len(), 1);
        let Some(sent) = recorded.first() else {
            return;
        };
        assert_eq!(
            sent.header("user-agent"),
            Some(
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko) Daisy/1.1.0 Safari/605.1.15"
            )
        );
        // The CORS loop leaves Accept to the page; only the inner
        // loop adds the generic document Accept.
        assert_eq!(sent.header("accept"), None);
    }

    #[tokio::test]
    async fn protocol_relative_redirect_is_followed() {
        let (Some(redirect), Some(done)) = (
            raw(
                302,
                vec![("Location".to_owned(), "//b.example/two".to_owned())],
                Vec::new(),
                "https://a.example/one",
            ),
            raw(200, Vec::new(), b"done".to_vec(), "https://b.example/two"),
        ) else {
            return;
        };
        let transport = Arc::new(RecordingTransport::new(vec![redirect, done]));
        let client = TabbedNetClient::new(transport.clone(), ResourceLimits::default());
        let Some(start) = parse_url("https://a.example/one") else {
            return;
        };
        let result = client
            .fetch_for_tab(TabId::new(1), &FetchRequest::get(start))
            .await;
        assert!(result.is_ok());
        if let Ok(response) = result {
            assert_eq!(response.body, b"done".to_vec());
            assert_eq!(response.final_url.to_string(), "https://b.example/two");
        }
        let recorded = transport.recorded();
        assert_eq!(recorded.len(), 2);
        let Some(second) = recorded.get(1) else {
            return;
        };
        assert_eq!(second.url.to_string(), "https://b.example/two");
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

    struct DohTransport {
        responses: Mutex<BTreeMap<String, super::super::RawHttpResponse>>,
        pinned: Mutex<Vec<Vec<SocketAddr>>>,
    }

    impl DohTransport {
        fn new() -> Self {
            Self {
                responses: Mutex::new(BTreeMap::new()),
                pinned: Mutex::new(Vec::new()),
            }
        }

        fn respond(&self, url: &str, response: super::super::RawHttpResponse) {
            if let Ok(mut responses) = self.responses.lock() {
                responses.insert(url.to_owned(), response);
            }
        }

        fn pinned_addresses(&self) -> Vec<Vec<SocketAddr>> {
            self.pinned
                .lock()
                .map(|pinned| pinned.clone())
                .unwrap_or_default()
        }
    }

    impl HttpTransport for DohTransport {
        fn fetch<'a>(
            &'a self,
            request: FetchRequest,
        ) -> BoxFuture<'a, Result<super::super::RawHttpResponse, NetError>> {
            let response = self
                .responses
                .lock()
                .ok()
                .and_then(|responses| responses.get(&request.url.to_string()).cloned());
            Box::pin(async move {
                response.ok_or_else(|| {
                    NetError::Transport(format!("no DoH test response for {}", request.url))
                })
            })
        }

        fn fetch_pinned<'a>(
            &'a self,
            request: FetchRequest,
            resolved: Vec<SocketAddr>,
        ) -> BoxFuture<'a, Result<super::super::RawHttpResponse, NetError>> {
            if let Ok(mut pinned) = self.pinned.lock() {
                pinned.push(resolved);
            }
            self.fetch(request)
        }
    }

    fn doh_query_url(endpoint: &Url, host: &str, kind: &str) -> String {
        let mut url = endpoint.clone();
        url.query_pairs_mut()
            .append_pair("name", host)
            .append_pair("type", kind);
        url.to_string()
    }

    fn doh_json_response(
        endpoint: &str,
        answers: &[(&str, u16)],
    ) -> Option<super::super::RawHttpResponse> {
        let answers = answers
            .iter()
            .map(|(data, kind)| {
                format!(r#"{{"name":"example.","type":{kind},"TTL":60,"data":"{data}"}}"#)
            })
            .collect::<Vec<_>>()
            .join(",");
        let body = format!(r#"{{"Status":0,"Answer":[{answers}]}}"#).into_bytes();
        raw(
            200,
            vec![("Content-Type".to_owned(), "application/dns-json".to_owned())],
            body,
            endpoint,
        )
    }

    #[tokio::test]
    async fn container_cache_partitions_are_isolated() {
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
        let tab = TabId::new(11);
        let Some(url) = parse_url("https://example.com/a") else {
            return;
        };
        client.open_tab_in_container(tab, TabMode::Normal, ContainerId::DEFAULT);
        assert_eq!(client.container_for_tab(tab), ContainerId::DEFAULT);
        assert!(client
            .fetch_for_tab(tab, &FetchRequest::get(url.clone()))
            .await
            .is_ok());
        client.open_tab_in_container(tab, TabMode::Normal, ContainerId::WORK);
        assert_eq!(client.container_for_tab(tab), ContainerId::WORK);
        assert!(client
            .fetch_for_tab(tab, &FetchRequest::get(url.clone()))
            .await
            .is_ok());
        // Back in the default container: its own cache entry still hits.
        client.open_tab_in_container(tab, TabMode::Normal, ContainerId::DEFAULT);
        assert!(client
            .fetch_for_tab(tab, &FetchRequest::get(url))
            .await
            .is_ok());
        assert_eq!(transport.recorded().len(), 2);
    }

    #[tokio::test]
    async fn private_tab_container_state_is_destroyed_on_close() {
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
        let tab = TabId::new(12);
        client.open_tab_in_container(tab, TabMode::Private, ContainerId::WORK);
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
        assert!(client
            .jars
            .header_for_in(tab, ContainerId::WORK, &page)
            .contains("sid=secret"));
        assert!(client.close_tab(tab));
        assert_eq!(client.jars.header_for_in(tab, ContainerId::WORK, &page), "");
        assert_eq!(client.jars.partition_count(tab), 0);
    }

    #[test]
    fn doh_requires_https_endpoint() {
        let Some(endpoint) = parse_url("http://doh.example/dns-query") else {
            return;
        };
        let config = DohConfig {
            endpoint: Some(endpoint),
            timeout_ms: 1_000,
            max_response_bytes: 65_536,
        };
        let result = DohResolver::new(
            &config,
            &ResourceLimits::default(),
            Arc::new(MockHttpTransport::new()),
        );
        assert!(matches!(result, Err(NetError::UnsupportedScheme(_))));
    }

    #[tokio::test]
    async fn doh_oversize_response_is_rejected() {
        let Some(endpoint) = parse_url("https://doh.example/dns-query") else {
            return;
        };
        let transport = Arc::new(MockHttpTransport::new());
        let Some(big) = raw(
            200,
            Vec::new(),
            vec![b'x'; 2048],
            "https://doh.example/dns-query",
        ) else {
            return;
        };
        transport.respond_with(&doh_query_url(&endpoint, "target.example", "A"), big);
        let limits = ResourceLimits {
            max_doh_response_bytes: 1024,
            ..ResourceLimits::default()
        };
        let config = DohConfig {
            endpoint: Some(endpoint),
            timeout_ms: 1_000,
            max_response_bytes: 4096,
        };
        let Some(resolver) = DohResolver::new(&config, &limits, transport).ok().flatten() else {
            return;
        };
        let result = resolver.resolve("target.example").await;
        assert!(matches!(
            result,
            Err(NetError::ResponseTooLarge { max: 1024 })
        ));
    }

    #[tokio::test]
    async fn doh_resolved_private_address_is_blocked() {
        let Some(endpoint) = parse_url("https://doh.example/dns-query") else {
            return;
        };
        let transport = Arc::new(DohTransport::new());
        let (Some(a), Some(aaaa)) = (
            doh_json_response("https://doh.example/dns-query", &[("8.8.8.8", 1)]),
            doh_json_response("https://doh.example/dns-query", &[("::ffff:127.0.0.1", 28)]),
        ) else {
            return;
        };
        transport.respond(&doh_query_url(&endpoint, "target.example", "A"), a);
        transport.respond(&doh_query_url(&endpoint, "target.example", "AAAA"), aaaa);
        let client = TabbedNetClient::new(transport, ResourceLimits::default());
        let config = DohConfig {
            endpoint: Some(endpoint),
            timeout_ms: 1_000,
            max_response_bytes: 65_536,
        };
        assert!(client.set_doh_config(&config).is_ok());
        assert!(client.doh_enabled());
        let Some(target) = parse_url("https://target.example/page") else {
            return;
        };
        let token = CancellationToken::new();
        let result = client
            .fetch_for_tab_ctx(
                TabId::new(13),
                &FetchRequest::get(target),
                FetchContext::PageInitiated,
                &token,
            )
            .await;
        assert!(matches!(result, Err(NetError::BlockedAddress(_))));
    }

    #[tokio::test]
    async fn doh_resolved_public_addresses_are_pinned() {
        let Some(endpoint) = parse_url("https://doh.example/dns-query") else {
            return;
        };
        let transport = Arc::new(DohTransport::new());
        let (Some(a), Some(empty)) = (
            doh_json_response("https://doh.example/dns-query", &[("8.8.8.8", 1)]),
            doh_json_response("https://doh.example/dns-query", &[]),
        ) else {
            return;
        };
        transport.respond(&doh_query_url(&endpoint, "target.example", "A"), a);
        transport.respond(&doh_query_url(&endpoint, "target.example", "AAAA"), empty);
        let Some(page) = raw(
            200,
            Vec::new(),
            b"ok".to_vec(),
            "https://target.example/page",
        ) else {
            return;
        };
        transport.respond("https://target.example/page", page);
        let client = TabbedNetClient::new(transport.clone(), ResourceLimits::default());
        let config = DohConfig {
            endpoint: Some(endpoint),
            timeout_ms: 1_000,
            max_response_bytes: 65_536,
        };
        assert!(client.set_doh_config(&config).is_ok());
        let Some(target) = parse_url("https://target.example/page") else {
            return;
        };
        let token = CancellationToken::new();
        let result = client
            .fetch_for_tab_ctx(
                TabId::new(14),
                &FetchRequest::get(target),
                FetchContext::PageInitiated,
                &token,
            )
            .await;
        assert!(result.is_ok());
        let pinned = transport.pinned_addresses();
        assert!(pinned
            .iter()
            .flatten()
            .any(|addr| { addr.ip().to_string() == "8.8.8.8" && addr.port() == 443 }));
    }

    #[test]
    fn client_filter_rules_respect_max_filter_rules() {
        let limits = ResourceLimits {
            max_filter_rules: 2,
            ..ResourceLimits::default()
        };
        let client = TabbedNetClient::new(Arc::new(MockHttpTransport::new()), limits);
        assert!(client.add_filter_rule("||a.example^"));
        assert!(client.add_filter_rule("||b.example^"));
        assert!(!client.add_filter_rule("||c.example^"));
        assert_eq!(client.filter_rule_count(), 2);
        assert_eq!(client.load_filter_list("||d.example^\n||e.example^\n"), 0);
    }

    #[test]
    fn ipv4_mapped_ipv6_is_judged_by_embedded_address() {
        if let Ok(blocked) = "::ffff:127.0.0.1".parse::<IpAddr>() {
            assert!(ip_is_blocked(blocked));
        }
        if let Ok(public) = "::ffff:8.8.8.8".parse::<IpAddr>() {
            assert!(!ip_is_blocked(public));
        }
    }

    #[test]
    fn doh_json_parser_is_bounded() {
        assert!(
            JsonParser::new(br#"{"Answer":[{"type":1,"data":"8.8.8.8"}]}"#)
                .parse()
                .is_ok()
        );
        assert!(JsonParser::new(b"{").parse().is_err());
        assert!(JsonParser::new(b"\xff").parse().is_err());
        let deep = format!("{}{}", "[".repeat(1_000), "]".repeat(1_000));
        assert!(JsonParser::new(deep.as_bytes()).parse().is_err());
    }

    struct WireEchoTransport;

    impl HttpTransport for WireEchoTransport {
        fn fetch<'a>(
            &'a self,
            request: FetchRequest,
        ) -> BoxFuture<'a, Result<super::super::RawHttpResponse, NetError>> {
            Box::pin(async move {
                let Some(body) = request.body.as_deref() else {
                    return Err(NetError::Transport("wire query without body".to_owned()));
                };
                let [id_hi, id_lo, ..] = body else {
                    return Err(NetError::Transport("short wire query".to_owned()));
                };
                let id = u16::from_be_bytes([*id_hi, *id_lo]);
                let mut response = Vec::new();
                response.extend_from_slice(&id.to_be_bytes());
                response.extend_from_slice(&0x8180u16.to_be_bytes());
                response.extend_from_slice(&1u16.to_be_bytes());
                response.extend_from_slice(&2u16.to_be_bytes());
                response.extend_from_slice(&[0u8; 4]);
                response.extend_from_slice(body.get(12..).unwrap_or_default());
                let records: [(u16, Vec<u8>); 2] = [
                    (1, vec![8, 8, 8, 8]),
                    (28, std::net::Ipv6Addr::LOCALHOST.octets().to_vec()),
                ];
                for (record_type, rdata) in records {
                    response.extend_from_slice(&[0xc0, 0x0c]);
                    response.extend_from_slice(&record_type.to_be_bytes());
                    response.extend_from_slice(&1u16.to_be_bytes());
                    response.extend_from_slice(&60u32.to_be_bytes());
                    let length = u16::try_from(rdata.len()).unwrap_or(0);
                    response.extend_from_slice(&length.to_be_bytes());
                    response.extend_from_slice(&rdata);
                }
                Ok(super::super::RawHttpResponse {
                    status: 200,
                    headers: Vec::new(),
                    body: response,
                    final_url: request.url,
                })
            })
        }
    }

    #[tokio::test]
    async fn doh_wire_format_resolves_mock_answers() {
        let Some(endpoint) = parse_url("https://doh.example/dns-query") else {
            return;
        };
        let config = DohConfig {
            endpoint: Some(endpoint),
            timeout_ms: 1_000,
            max_response_bytes: 65_536,
        };
        let Some(resolver) = DohResolver::new(
            &config,
            &ResourceLimits::default(),
            Arc::new(WireEchoTransport),
        )
        .ok()
        .flatten() else {
            return;
        };
        let resolver = resolver.with_format(DohFormat::Wire);
        let result = resolver.resolve("example.com").await;
        let Ok(addresses) = result else {
            return;
        };
        assert!(addresses.iter().any(|ip| ip.to_string() == "8.8.8.8"));
        assert!(addresses.iter().any(std::net::IpAddr::is_loopback));
    }

    #[test]
    fn dns_wire_parser_rejects_malformed_input() {
        assert!(parse_doh_wire(&[], 1).is_err());
        assert!(parse_doh_wire(&[0, 1, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0], 2).is_err());
        // Compression pointer loop: name at offset 12 points at itself.
        let mut looped = vec![0u8, 2, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0];
        looped.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1]);
        assert!(parse_doh_wire(&looped, 2).is_err());
    }

    struct PendingTransport;

    impl HttpTransport for PendingTransport {
        fn fetch<'a>(
            &'a self,
            _request: FetchRequest,
        ) -> BoxFuture<'a, Result<super::super::RawHttpResponse, NetError>> {
            Box::pin(std::future::pending::<
                Result<super::super::RawHttpResponse, NetError>,
            >())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn doh_query_times_out() {
        let Some(endpoint) = parse_url("https://doh.example/dns-query") else {
            return;
        };
        let config = DohConfig {
            endpoint: Some(endpoint),
            timeout_ms: 50,
            max_response_bytes: 65_536,
        };
        let Some(resolver) = DohResolver::new(
            &config,
            &ResourceLimits::default(),
            Arc::new(PendingTransport),
        )
        .ok()
        .flatten() else {
            return;
        };
        let result = resolver.resolve("example.com").await;
        assert!(matches!(result, Err(NetError::Timeout(_))));
    }
}
