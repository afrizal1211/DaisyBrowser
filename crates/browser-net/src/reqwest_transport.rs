//! Production [`HttpTransport`] backed by `reqwest` (rustls).
//!
//! Policy: automatic redirects are DISABLED (the manual, bounded
//! redirect loop lives in `client.rs`), TLS certificate verification
//! stays ON, cookies are handled by our own jar (`cookie_store` off),
//! and the response body is read as a stream that aborts the moment it
//! exceeds `limits.max_response_bytes`. Header VALUES of sensitive
//! headers are never logged.

use browser_core::{FetchRequest, ResourceLimits};
use futures_util::StreamExt;

use super::{validate_http_url, BoxFuture, HttpTransport, NetError, RawHttpResponse};

/// `reqwest`-based transport carrying the [`ResourceLimits`] it enforces.
pub struct ReqwestTransport {
    client: reqwest::Client,
    limits: ResourceLimits,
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
        Self { client, limits }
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
        self.fetch_with_client(request, self.client.clone())
    }

    fn fetch_pinned<'a>(
        &'a self,
        request: FetchRequest,
        resolved: Vec<std::net::SocketAddr>,
    ) -> BoxFuture<'a, Result<RawHttpResponse, NetError>> {
        if resolved.is_empty() {
            return self.fetch(request);
        }
        let host = match request.url.host_str() {
            Some(host) => host.to_owned(),
            None => return self.fetch(request),
        };
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(self.limits.request_timeout)
            .resolve_to_addrs(&host, &resolved)
            .build();
        match client {
            Ok(client) => self.fetch_with_client(request, client),
            Err(err) => {
                Box::pin(
                    async move { Err(NetError::Transport(format!("pinned HTTP client: {err}"))) },
                )
            }
        }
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
}
