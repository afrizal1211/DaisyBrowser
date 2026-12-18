//! Production [`HttpTransport`] backed by `reqwest` (rustls).
//!
//! Policy: automatic redirects are DISABLED (the manual, bounded
//! redirect loop lives in `client.rs`), TLS certificate verification
//! stays ON, cookies are handled by our own jar (`cookie_store` off),
//! and the response body is read as a stream that aborts the moment it
//! exceeds `limits.max_response_bytes`. Header VALUES of sensitive
//! headers are never logged.

use std::collections::BTreeMap;
use std::sync::Mutex;

use browser_core::{ContainerId, FetchRequest, ProxyConfig, ProxyScheme, ResourceLimits, Url};
use futures_util::StreamExt;

use super::{validate_http_url, BoxFuture, HttpTransport, NetError, RawHttpResponse};

/// Proxy rules grouped per container. Within a container the most
/// specific matching domain rule wins; a rule with no domains is the
/// container-wide fallback.
#[derive(Default)]
pub struct ProxyRules {
    by_container: BTreeMap<ContainerId, Vec<ProxyConfig>>,
    total: usize,
}

impl ProxyRules {
    /// Creates an empty rule set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds one proxy rule for `container`. Returns false when the host
    /// or port is invalid.
    pub fn add(&mut self, container: ContainerId, config: ProxyConfig) -> bool {
        if !valid_proxy_host(&config.host) || config.port == 0 {
            return false;
        }
        if Url::parse(&format!("http://{}:{}", config.host.trim(), config.port)).is_err() {
            return false;
        }
        let domains = config
            .domains
            .iter()
            .filter_map(|domain| {
                let domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
                if domain.is_empty() {
                    None
                } else {
                    Some(domain)
                }
            })
            .collect::<Vec<String>>();
        if !config.domains.is_empty() && domains.is_empty() {
            return false;
        }
        let mut normalized = config;
        normalized.domains = domains;
        self.by_container
            .entry(container)
            .or_default()
            .push(normalized);
        self.total = self.total.saturating_add(1);
        true
    }

    /// Number of stored rules.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.total
    }

    /// Returns true when no rules are stored.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.total == 0
    }

    /// Drops every rule.
    pub fn clear(&mut self) {
        self.by_container.clear();
        self.total = 0;
    }

    /// Redacted view of the rule that applies to `url` in `container`,
    /// safe for logs and DevTools.
    #[must_use]
    pub fn select(&self, container: ContainerId, url: &Url) -> Option<ProxySummary> {
        self.select_config(container, url).map(ProxySummary::from)
    }

    fn select_config(&self, container: ContainerId, url: &Url) -> Option<&ProxyConfig> {
        let index = self.select_index(container, url)?;
        self.by_container.get(&container)?.get(index)
    }

    fn select_index(&self, container: ContainerId, url: &Url) -> Option<usize> {
        let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
        let rules = self.by_container.get(&container)?;
        let mut best: Option<(usize, usize)> = None;
        for (index, rule) in rules.iter().enumerate() {
            let specificity = if rule.domains.is_empty() {
                0
            } else {
                match rule
                    .domains
                    .iter()
                    .filter(|domain| domain_rule_matches(&host, domain))
                    .map(String::len)
                    .max()
                {
                    Some(specificity) => specificity,
                    None => continue,
                }
            };
            match best {
                Some((best_specificity, _)) if best_specificity >= specificity => {}
                _ => best = Some((specificity, index)),
            }
        }
        best.map(|(_, index)| index)
    }
}

impl std::fmt::Debug for ProxyRules {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print rule contents: proxy credentials live there.
        f.debug_struct("ProxyRules")
            .field("containers", &self.by_container.len())
            .field("rules", &self.total)
            .finish()
    }
}

/// Credential-free proxy selection for logs and DevTools.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProxySummary {
    /// Proxy protocol.
    pub scheme: ProxyScheme,
    /// Proxy host.
    pub host: String,
    /// Proxy port.
    pub port: u16,
    /// True when a username/password is configured; values are never
    /// exposed here.
    pub has_credentials: bool,
}

impl From<&ProxyConfig> for ProxySummary {
    fn from(config: &ProxyConfig) -> Self {
        Self {
            scheme: config.scheme,
            host: config.host.clone(),
            port: config.port,
            has_credentials: config.username.is_some() || config.password.is_some(),
        }
    }
}

fn domain_rule_matches(host: &str, domain: &str) -> bool {
    !domain.is_empty()
        && host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('.'))
}

fn valid_proxy_host(host: &str) -> bool {
    let host = host.trim();
    !host.is_empty()
        && host.len() <= 253
        && host.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b':' | b'[' | b']')
        })
}

/// `reqwest`-based transport carrying the [`ResourceLimits`] it enforces.
pub struct ReqwestTransport {
    client: reqwest::Client,
    limits: ResourceLimits,
    proxy_rules: ProxyRules,
    proxy_clients: Mutex<BTreeMap<(ContainerId, usize), reqwest::Client>>,
}

impl ReqwestTransport {
    /// Builds a transport with redirect-following off, TLS verification
    /// on, and `limits.request_timeout` as the request timeout.
    pub fn new(limits: ResourceLimits) -> Result<Self, NetError> {
        // NOTE: no `cookies` feature is compiled in, so reqwest has no
        // cookie store at all; the manual per-tab jar is authoritative.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(limits.request_timeout)
            .build()
            .map_err(|err| NetError::Transport(format!("failed to build HTTP client: {err}")))?;
        Ok(Self::from_client(client, limits))
    }

    /// Wraps an existing client (caller-configured policy applies).
    #[must_use]
    pub fn from_client(client: reqwest::Client, limits: ResourceLimits) -> Self {
        Self {
            client,
            limits,
            proxy_rules: ProxyRules::new(),
            proxy_clients: Mutex::new(BTreeMap::new()),
        }
    }

    /// Builds a transport that selects a proxy per container/domain.
    ///
    /// # Errors
    /// Returns [`NetError::Transport`] when the base client cannot be
    /// built.
    pub fn with_proxy_rules(limits: ResourceLimits, rules: ProxyRules) -> Result<Self, NetError> {
        let mut transport = Self::new(limits)?;
        transport.proxy_rules = rules;
        Ok(transport)
    }

    /// Proxy rules consulted by this transport.
    #[must_use]
    pub const fn proxy_rules(&self) -> &ProxyRules {
        &self.proxy_rules
    }

    /// Limits enforced while reading responses.
    #[must_use]
    pub const fn limits(&self) -> ResourceLimits {
        self.limits
    }

    /// The underlying reqwest client.
    #[must_use]
    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }
}

impl ReqwestTransport {
    fn build_client(
        &self,
        container: ContainerId,
        url: &Url,
        resolved: Option<&[std::net::SocketAddr]>,
    ) -> Result<reqwest::Client, NetError> {
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(self.limits.request_timeout);
        if let Some(config) = self.proxy_rules.select_config(container, url) {
            if config.scheme == ProxyScheme::Socks5 {
                return Err(NetError::Transport(
                    "SOCKS5 proxy requires the reqwest `socks` feature; enable it with \
                     `cargo add reqwest --features socks`"
                        .to_owned(),
                ));
            }
            // Credentials are attached out-of-band; they never enter the
            // proxy URL (which reqwest may echo in errors).
            let proxy_url = format!("http://{}:{}", config.host.trim(), config.port);
            let mut proxy = reqwest::Proxy::all(proxy_url.as_str()).map_err(|err| {
                NetError::Transport(format!("invalid HTTP proxy configuration: {err}"))
            })?;
            if let Some(username) = &config.username {
                let password = config
                    .password
                    .as_ref()
                    .map(|secret| secret.expose())
                    .unwrap_or("");
                proxy = proxy.basic_auth(username, password);
            }
            builder = builder.proxy(proxy);
        }
        if let Some(resolved) = resolved {
            if let Some(host) = url.host_str() {
                builder = builder.resolve_to_addrs(host, resolved);
            }
        }
        builder
            .build()
            .map_err(|err| NetError::Transport(format!("failed to build HTTP client: {err}")))
    }

    fn client_for(&self, container: ContainerId, url: &Url) -> Result<reqwest::Client, NetError> {
        let Some(index) = self.proxy_rules.select_index(container, url) else {
            return Ok(self.client.clone());
        };
        if let Ok(clients) = self.proxy_clients.lock() {
            if let Some(client) = clients.get(&(container, index)) {
                return Ok(client.clone());
            }
        }
        let client = self.build_client(container, url, None)?;
        if let Ok(mut clients) = self.proxy_clients.lock() {
            clients.insert((container, index), client.clone());
        }
        Ok(client)
    }

    /// Fetches using the proxy rule that matches `container` and the
    /// request URL, if any.
    pub fn fetch_for_container<'a>(
        &'a self,
        request: FetchRequest,
        container: ContainerId,
    ) -> BoxFuture<'a, Result<RawHttpResponse, NetError>> {
        match self.client_for(container, &request.url) {
            Ok(client) => self.fetch_with_client(request, client),
            Err(err) => Box::pin(async move { Err(err) }),
        }
    }

    /// Pinned variant of [`ReqwestTransport::fetch_for_container`].
    pub fn fetch_pinned_for_container<'a>(
        &'a self,
        request: FetchRequest,
        resolved: Vec<std::net::SocketAddr>,
        container: ContainerId,
    ) -> BoxFuture<'a, Result<RawHttpResponse, NetError>> {
        if resolved.is_empty() {
            return self.fetch_for_container(request, container);
        }
        match self.build_client(container, &request.url, Some(&resolved)) {
            Ok(client) => self.fetch_with_client(request, client),
            Err(err) => Box::pin(async move { Err(err) }),
        }
    }

    fn fetch_with_client<'a>(
        &'a self,
        request: FetchRequest,
        client: reqwest::Client,
    ) -> BoxFuture<'a, Result<RawHttpResponse, NetError>> {
        Box::pin(async move {
            validate_http_url(&request.url)?;

            let method = http::Method::from_bytes(request.method.as_str().as_bytes())
                .map_err(|err| NetError::Transport(format!("invalid HTTP method: {err}")))?;

            let mut builder = client.request(method, request.url.clone());
            for (name, value) in &request.headers {
                if super::is_sensitive_header(name) {
                    tracing::debug!(header = "<redacted>", "sensitive request header present");
                } else {
                    tracing::debug!(header = %name, "request header");
                }
                let header_name = http::HeaderName::from_bytes(name.as_bytes()).map_err(|err| {
                    NetError::Transport(format!("invalid header name {name:?}: {err}"))
                })?;
                let header_value = http::HeaderValue::from_str(value).map_err(|err| {
                    NetError::Transport(format!("invalid value for header {name:?}: {err}"))
                })?;
                builder = builder.header(header_name, header_value);
            }
            if let Some(body) = &request.body {
                builder = builder.body(body.clone());
            }

            let response = builder.send().await.map_err(|err| {
                if err.is_timeout() {
                    NetError::Timeout(self.limits.request_timeout)
                } else {
                    NetError::Transport(format!("request failed: {err}"))
                }
            })?;

            let status = response.status().as_u16();
            let final_url = response.url().clone();
            let mut headers: Vec<(String, String)> = Vec::new();
            for (name, value) in response.headers() {
                if super::is_sensitive_header(name.as_str()) {
                    tracing::debug!(header = "<redacted>", "sensitive response header");
                } else {
                    tracing::debug!(header = %name, "response header");
                }
                headers.push((
                    name.to_string(),
                    value.to_str().unwrap_or_default().to_owned(),
                ));
            }

            if let Some(content_length) = response.content_length() {
                let max = self.limits.max_response_bytes as u64;
                if content_length > max {
                    return Err(NetError::ResponseTooLarge {
                        max: self.limits.max_response_bytes,
                    });
                }
            }

            let max = self.limits.max_response_bytes;
            let mut accumulated = bytes::BytesMut::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|err| {
                    if err.is_timeout() {
                        NetError::Timeout(self.limits.request_timeout)
                    } else {
                        NetError::Transport(format!("response stream failed: {err}"))
                    }
                })?;
                if accumulated.len().saturating_add(chunk.len()) > max {
                    return Err(NetError::ResponseTooLarge { max });
                }
                accumulated.extend_from_slice(&chunk);
            }

            Ok(RawHttpResponse {
                status,
                headers,
                body: accumulated.to_vec(),
                final_url,
            })
        })
    }
}

impl HttpTransport for ReqwestTransport {
    fn fetch<'a>(
        &'a self,
        request: FetchRequest,
    ) -> BoxFuture<'a, Result<RawHttpResponse, NetError>> {
        self.fetch_for_container(request, ContainerId::DEFAULT)
    }

    fn fetch_pinned<'a>(
        &'a self,
        request: FetchRequest,
        resolved: Vec<std::net::SocketAddr>,
    ) -> BoxFuture<'a, Result<RawHttpResponse, NetError>> {
        self.fetch_pinned_for_container(request, resolved, ContainerId::DEFAULT)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    use browser_core::Url;

    use super::*;

    fn parse_url(text: &str) -> Option<Url> {
        Url::parse(text).ok()
    }

    fn http_response(status_line: &str, extra_headers: &str, body: &[u8]) -> Vec<u8> {
        let head = format!(
            "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n",
            body.len()
        );
        let mut response = head.into_bytes();
        response.extend_from_slice(body);
        response
    }

    /// Serves exactly one canned response on a loopback port.
    fn serve_once(response: Vec<u8>) -> Option<(u16, std::thread::JoinHandle<()>)> {
        let listener = TcpListener::bind("127.0.0.1:0").ok()?;
        let port = listener.local_addr().ok()?.port();
        let handle = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut received: Vec<u8> = Vec::new();
            let mut buf = [0u8; 1024];
            for _ in 0..64 {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(count) => {
                        received.extend_from_slice(&buf[..count]);
                        if received.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            // Early-abort clients (oversize cap) may hang up first; the
            // write result is intentionally ignored in the test server.
            if let Err(_err) = stream.write_all(&response) {
                // Client hung up early (oversize abort); ignore.
            }
        });
        Some((port, handle))
    }

    #[tokio::test]
    async fn loopback_200_roundtrip() {
        let Some((port, server)) = serve_once(http_response("200 OK", "", b"hello")) else {
            return;
        };
        let Some(url) = parse_url(&format!("http://127.0.0.1:{port}/page")) else {
            return;
        };
        let transport = match ReqwestTransport::new(ResourceLimits::default()) {
            Ok(transport) => transport,
            Err(_) => return,
        };
        // Exercise the trait surface.
        let result = transport.fetch(FetchRequest::get(url.clone())).await;
        let _ = server.join();
        assert!(result.is_ok());
        if let Ok(response) = result {
            assert_eq!(response.status, 200);
            assert_eq!(response.body, b"hello".to_vec());
            assert_eq!(response.final_url, url);
        }
    }

    #[tokio::test]
    async fn loopback_redirect_not_followed() {
        let Some((port, server)) =
            serve_once(http_response("302 Found", "Location: /other\r\n", b""))
        else {
            return;
        };
        let Some(url) = parse_url(&format!("http://127.0.0.1:{port}/start")) else {
            return;
        };
        let transport = match ReqwestTransport::new(ResourceLimits::default()) {
            Ok(transport) => transport,
            Err(_) => return,
        };
        let result = transport.fetch(FetchRequest::get(url)).await;
        let _ = server.join();
        assert!(result.is_ok());
        if let Ok(response) = result {
            assert_eq!(response.status, 302);
            assert_eq!(response.header("location"), Some("/other"));
        }
    }

    #[tokio::test]
    async fn loopback_oversize_body_rejected() {
        let body = vec![b'x'; 4096];
        let Some((port, server)) = serve_once(http_response("200 OK", "", &body)) else {
            return;
        };
        let Some(url) = parse_url(&format!("http://127.0.0.1:{port}/big")) else {
            return;
        };
        let limits = ResourceLimits {
            max_response_bytes: 64,
            ..ResourceLimits::default()
        };
        let transport = match ReqwestTransport::new(limits) {
            Ok(transport) => transport,
            Err(_) => return,
        };
        let result = transport.fetch(FetchRequest::get(url)).await;
        let _ = server.join();
        assert!(matches!(
            result,
            Err(NetError::ResponseTooLarge { max: 64 })
        ));
    }

    fn proxy_config(host: &str, domains: &[&str]) -> ProxyConfig {
        ProxyConfig {
            scheme: ProxyScheme::Http,
            host: host.to_owned(),
            port: 8080,
            username: None,
            password: None,
            domains: domains.iter().map(|domain| (*domain).to_owned()).collect(),
        }
    }

    #[test]
    fn proxy_rules_select_most_specific_domain() {
        let Some(url) = parse_url("https://ads.example.com/pixel") else {
            return;
        };
        let Some(other) = parse_url("https://other.example/") else {
            return;
        };
        let mut rules = ProxyRules::new();
        assert!(rules.add(ContainerId::DEFAULT, proxy_config("proxy.example", &[])));
        assert!(rules.add(
            ContainerId::DEFAULT,
            proxy_config("wide.example", &["example.com"])
        ));
        assert!(rules.add(
            ContainerId::DEFAULT,
            proxy_config("narrow.example", &["ads.example.com"])
        ));
        let selected = rules.select(ContainerId::DEFAULT, &url);
        assert_eq!(
            selected.map(|summary| summary.host),
            Some("narrow.example".to_owned())
        );
        let selected = rules.select(ContainerId::DEFAULT, &other);
        assert_eq!(
            selected.map(|summary| summary.host),
            Some("proxy.example".to_owned())
        );
        assert_eq!(rules.len(), 3);
        assert!(!rules.add(ContainerId::DEFAULT, proxy_config("", &[])));
    }

    #[test]
    fn proxy_rules_are_isolated_per_container() {
        let Some(url) = parse_url("https://example.com/") else {
            return;
        };
        let mut rules = ProxyRules::new();
        assert!(rules.add(ContainerId::WORK, proxy_config("work.proxy", &[])));
        assert!(rules.select(ContainerId::DEFAULT, &url).is_none());
        assert!(rules.select(ContainerId::WORK, &url).is_some());
        assert!(rules.select(ContainerId::DEV, &url).is_none());
    }

    #[test]
    fn proxy_rules_debug_redacts_credentials() {
        let mut rules = ProxyRules::new();
        let mut config = proxy_config("proxy.example", &[]);
        config.username = Some("alice".to_owned());
        config.password = Some(browser_core::SecretString::new("hunter2"));
        assert!(rules.add(ContainerId::DEFAULT, config));
        let debug = format!("{rules:?}");
        assert!(!debug.contains("hunter2"));
        assert!(!debug.contains("alice"));
        assert!(debug.contains("ProxyRules"));
        // The DevTools-facing summary also omits credential values.
        let Some(url) = parse_url("https://example.com/") else {
            return;
        };
        let summary = rules.select(ContainerId::DEFAULT, &url);
        assert!(summary
            .as_ref()
            .is_some_and(|summary| summary.has_credentials));
        if let Some(summary) = summary {
            let debug = format!("{summary:?}");
            assert!(!debug.contains("hunter2"));
            assert!(!debug.contains("alice"));
        }
    }

    #[tokio::test]
    async fn socks5_reports_missing_reqwest_feature() {
        let Some(url) = parse_url("http://example.com/") else {
            return;
        };
        let mut rules = ProxyRules::new();
        assert!(rules.add(
            ContainerId::DEFAULT,
            ProxyConfig {
                scheme: ProxyScheme::Socks5,
                host: "127.0.0.1".to_owned(),
                port: 1080,
                username: None,
                password: None,
                domains: Vec::new(),
            }
        ));
        let transport = match ReqwestTransport::with_proxy_rules(ResourceLimits::default(), rules) {
            Ok(transport) => transport,
            Err(_) => return,
        };
        let result = transport
            .fetch_for_container(FetchRequest::get(url), ContainerId::DEFAULT)
            .await;
        assert!(matches!(
            result,
            Err(NetError::Transport(message)) if message.contains("socks")
        ));
    }

    #[tokio::test]
    async fn http_proxy_is_used_for_matching_domain() {
        let Ok(listener) = TcpListener::bind("127.0.0.1:0") else {
            return;
        };
        let Ok(port) = listener.local_addr().map(|addr| addr.port()) else {
            return;
        };
        let server = std::thread::spawn(move || {
            // Do not block forever when the client fails before connecting.
            let _ = listener.set_nonblocking(true);
            let started = std::time::Instant::now();
            let mut accepted = None;
            while started.elapsed() < Duration::from_secs(5) {
                match listener.accept() {
                    Ok(connection) => {
                        accepted = Some(connection);
                        break;
                    }
                    Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            let Some((mut stream, _)) = accepted else {
                return;
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut received = Vec::new();
            let mut buf = [0u8; 1024];
            for _ in 0..16 {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(count) => {
                        received.extend_from_slice(&buf[..count]);
                        if received.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let head = String::from_utf8_lossy(&received);
            let response = if head.starts_with("GET http://target.invalid/page") {
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
            } else {
                "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            };
            let _ = stream.write_all(response.as_bytes());
        });
        let mut rules = ProxyRules::new();
        assert!(rules.add(
            ContainerId::DEFAULT,
            ProxyConfig {
                scheme: ProxyScheme::Http,
                host: "127.0.0.1".to_owned(),
                port,
                username: None,
                password: None,
                domains: vec!["target.invalid".to_owned()],
            }
        ));
        let transport = match ReqwestTransport::with_proxy_rules(ResourceLimits::default(), rules) {
            Ok(transport) => transport,
            Err(_) => return,
        };
        let Some(url) = parse_url("http://target.invalid/page") else {
            return;
        };
        let result = transport
            .fetch_for_container(FetchRequest::get(url), ContainerId::DEFAULT)
            .await;
        let _ = server.join();
        assert!(result.is_ok(), "proxy request failed: {result:?}");
        if let Ok(response) = result {
            assert_eq!(response.status, 200);
            assert_eq!(response.body, b"ok".to_vec());
        }
    }
}
