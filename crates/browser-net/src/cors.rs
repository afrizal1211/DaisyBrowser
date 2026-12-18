//! Same-origin policy and CORS checks for page-initiated fetches
//! (Fase 9).
//!
//! Cross-origin reads are allowed only when the response opts in:
//! `Access-Control-Allow-Origin` must be `*` or exactly the document
//! origin, `Access-Control-Allow-Credentials: true` is required when
//! credentials are included, `*` is rejected with credentials, and an
//! explicit (non-wildcard) origin requires `Vary: Origin` so shared
//! caches cannot hand one origin's response to another. Non-simple
//! requests are preceded by an `OPTIONS` preflight whose
//! `Access-Control-Allow-Methods`/`-Headers` must cover what is sent.

use browser_core::{FetchRequest, FetchResponse, HttpMethod, Origin};

/// Maximum requested header names echoed into one preflight.
pub const MAX_PREFLIGHT_HEADERS: usize = 128;

/// Maximum accepted length of one safelisted header value.
const MAX_SAFELISTED_VALUE_BYTES: usize = 128;

/// Whether cookies and HTTP authentication travel with a CORS fetch.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CredentialsMode {
    /// No cookies or credentials are attached.
    #[default]
    Omit,
    /// Cookies are attached and `Access-Control-Allow-Credentials`
    /// must be honored.
    Include,
}

/// Why a CORS check rejected a response.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CorsError {
    /// Response has no `Access-Control-Allow-Origin`.
    MissingAllowOrigin,
    /// `Access-Control-Allow-Origin` names another origin.
    OriginMismatch {
        /// Serialized document origin expected in the header.
        expected: String,
        /// Values that were present.
        found: String,
    },
    /// `*` cannot be combined with credentialed requests.
    WildcardWithCredentials,
    /// Credentials were included but `Access-Control-Allow-Credentials`
    /// is not `true`.
    MissingAllowCredentials,
    /// Explicit origin echoed without `Vary: Origin`: unsafe to reuse
    /// from a shared cache.
    MissingVaryOrigin,
    /// Preflight response status is not 2xx.
    PreflightStatus(u16),
    /// Preflight does not allow the request method.
    PreflightMethodNotAllowed {
        /// Method that was requested.
        method: String,
    },
    /// Preflight does not allow one request header.
    PreflightHeaderNotAllowed {
        /// Header name that was requested.
        header: String,
    },
}

impl std::fmt::Display for CorsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingAllowOrigin => write!(f, "missing Access-Control-Allow-Origin"),
            Self::OriginMismatch { expected, found } => write!(
                f,
                "Access-Control-Allow-Origin does not match {expected} (found: {found})"
            ),
            Self::WildcardWithCredentials => {
                write!(f, "wildcard origin is invalid with credentials")
            }
            Self::MissingAllowCredentials => {
                write!(f, "missing Access-Control-Allow-Credentials: true")
            }
            Self::MissingVaryOrigin => {
                write!(f, "explicit origin without Vary: Origin")
            }
            Self::PreflightStatus(status) => {
                write!(f, "preflight returned non-2xx status {status}")
            }
            Self::PreflightMethodNotAllowed { method } => {
                write!(f, "preflight does not allow method {method}")
            }
            Self::PreflightHeaderNotAllowed { header } => {
                write!(f, "preflight does not allow header {header}")
            }
        }
    }
}

impl std::error::Error for CorsError {}

/// Serializes an origin for the `Origin` header and for comparison
/// with `Access-Control-Allow-Origin`: the default port for the scheme
/// is omitted, matching browser behavior.
#[must_use]
pub fn serialize_origin(origin: &Origin) -> String {
    let scheme = origin.scheme.to_ascii_lowercase();
    let host = origin.host.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        _ => None,
    };
    if default_port == Some(origin.port) {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}://{host}:{}", origin.port)
    }
}

fn header_values<'a>(headers: &'a [(String, String)], name: &str) -> Vec<&'a str> {
    headers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
        .collect()
}

/// Lower-cased comma-separated tokens of every header named `name`.
fn header_tokens(headers: &[(String, String)], name: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for value in header_values(headers, name) {
        for token in value.split(',') {
            let token = token.trim().to_ascii_lowercase();
            if !token.is_empty() {
                tokens.push(token);
            }
        }
    }
    tokens
}

fn check_allow_origin(
    document_origin: &Origin,
    credentials: CredentialsMode,
    headers: &[(String, String)],
) -> Result<(), CorsError> {
    let expected = serialize_origin(document_origin);
    let values = header_values(headers, "access-control-allow-origin");
    if values.is_empty() {
        return Err(CorsError::MissingAllowOrigin);
    }
    let mut wildcard = false;
    let mut explicit = false;
    let mut found: Vec<String> = Vec::new();
    for value in values {
        for token in value.split(',') {
            let token = token.trim();
            if token.is_empty() {
                continue;
            }
            found.push(token.to_owned());
            if token == "*" {
                wildcard = true;
            } else if token.eq_ignore_ascii_case(&expected) {
                explicit = true;
            }
        }
    }
    // Browsers reject comma-joined multi-value ACAO responses.
    if found.len() > 1 {
        return Err(CorsError::OriginMismatch {
            expected,
            found: found.join(", "),
        });
    }
    if wildcard {
        if credentials == CredentialsMode::Include {
            return Err(CorsError::WildcardWithCredentials);
        }
        return Ok(());
    }
    if !explicit {
        return Err(CorsError::OriginMismatch {
            expected,
            found: found.join(", "),
        });
    }
    if !header_tokens(headers, "vary")
        .iter()
        .any(|token| token == "origin")
    {
        return Err(CorsError::MissingVaryOrigin);
    }
    Ok(())
}

fn require_allow_credentials(headers: &[(String, String)]) -> Result<(), CorsError> {
    if header_tokens(headers, "access-control-allow-credentials")
        .iter()
        .any(|token| token == "true")
    {
        Ok(())
    } else {
        Err(CorsError::MissingAllowCredentials)
    }
}

/// Checks one actual (non-preflight) CORS response.
///
/// # Errors
/// Returns [`CorsError`] when the origin is not allowed, credentials
/// are not allowed, or an explicit origin lacks `Vary: Origin`.
pub fn cors_check_response(
    document_origin: &Origin,
    credentials: CredentialsMode,
    response: &FetchResponse,
) -> Result<(), CorsError> {
    check_allow_origin(document_origin, credentials, &response.headers)?;
    if credentials == CredentialsMode::Include {
        require_allow_credentials(&response.headers)?;
    }
    Ok(())
}

/// Checks one preflight response for a request with `request_method`
/// and `requested_headers`.
///
/// # Errors
/// Returns [`CorsError`] when the status is not 2xx, the origin or
/// credentials are not allowed, or the method/headers are not covered.
pub fn cors_check_preflight(
    document_origin: &Origin,
    credentials: CredentialsMode,
    request_method: &str,
    requested_headers: &[String],
    response: &FetchResponse,
) -> Result<(), CorsError> {
    if !(200..=299).contains(&response.status) {
        return Err(CorsError::PreflightStatus(response.status));
    }
    check_allow_origin(document_origin, credentials, &response.headers)?;
    if credentials == CredentialsMode::Include {
        require_allow_credentials(&response.headers)?;
    }
    let method = request_method.to_ascii_uppercase();
    let methods = header_tokens(&response.headers, "access-control-allow-methods");
    let method_allowed = methods
        .iter()
        .any(|candidate| candidate == &method.to_ascii_lowercase())
        || (methods.iter().any(|candidate| candidate == "*")
            && credentials == CredentialsMode::Omit)
        || (methods.is_empty() && is_simple_method_name(&method));
    if !method_allowed {
        return Err(CorsError::PreflightMethodNotAllowed { method });
    }
    let allowed_headers = header_tokens(&response.headers, "access-control-allow-headers");
    for header in requested_headers {
        let lowered = header.to_ascii_lowercase();
        // `requested_headers` already excludes safelisted name+value
        // pairs, so every listed header needs explicit coverage
        // (a safelisted *name* with an unsafe value still counts).
        let explicit = allowed_headers
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(&lowered));
        // `*` covers everything except Authorization.
        let wildcard =
            lowered != "authorization" && allowed_headers.iter().any(|candidate| candidate == "*");
        if !explicit && !wildcard {
            return Err(CorsError::PreflightHeaderNotAllowed { header: lowered });
        }
    }
    Ok(())
}

fn is_simple_method_name(method: &str) -> bool {
    matches!(
        method.to_ascii_uppercase().as_str(),
        "GET" | "HEAD" | "POST"
    )
}

/// True for GET, HEAD, POST.
#[must_use]
pub fn is_simple_method(method: &HttpMethod) -> bool {
    is_simple_method_name(method.as_str())
}

/// Header names the browser itself controls; they never trigger a
/// preflight and are never echoed in `Access-Control-Request-Headers`.
fn is_browser_controlled_header(name: &str) -> bool {
    matches!(
        name,
        "accept-charset"
            | "accept-encoding"
            | "access-control-request-headers"
            | "access-control-request-method"
            | "connection"
            | "content-length"
            | "cookie"
            | "cookie2"
            | "date"
            | "dnt"
            | "expect"
            | "host"
            | "keep-alive"
            | "origin"
            | "referer"
            | "set-cookie"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "user-agent"
            | "via"
    )
}

fn value_is_safe(value: &str) -> bool {
    value.len() <= MAX_SAFELISTED_VALUE_BYTES
        && value
            .bytes()
            .all(|b| b == b'\t' || (0x20..=0x7e).contains(&b) || b >= 0x80)
}

/// True when a header is CORS-safelisted with this value.
#[must_use]
pub fn is_safelisted_header(name: &str, value: &str) -> bool {
    if !value_is_safe(value) {
        return false;
    }
    match name.to_ascii_lowercase().as_str() {
        "accept" | "accept-language" | "content-language" => true,
        "content-type" => {
            let essence = value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            matches!(
                essence.as_str(),
                "application/x-www-form-urlencoded" | "multipart/form-data" | "text/plain"
            )
        }
        "range" => value.starts_with("bytes="),
        _ => false,
    }
}

/// Header names that are safelisted regardless of value.
#[must_use]
pub fn is_safelisted_header_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "accept" | "accept-language" | "content-language" | "content-type" | "range"
    )
}

/// True when the request is a CORS-simple request (no preflight).
#[must_use]
pub fn is_simple_request(request: &FetchRequest) -> bool {
    if !is_simple_method(&request.method) {
        return false;
    }
    request.headers.iter().all(|(name, value)| {
        is_browser_controlled_header(&name.to_ascii_lowercase())
            || is_safelisted_header(name, value)
    })
}

/// Non-safelisted request header names, lower-cased and de-duplicated
/// in wire order, for `Access-Control-Request-Headers`.
#[must_use]
pub fn requested_header_names(request: &FetchRequest) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for (name, value) in &request.headers {
        let lowered = name.to_ascii_lowercase();
        if is_browser_controlled_header(&lowered) || is_safelisted_header(&lowered, value) {
            continue;
        }
        if names.len() >= MAX_PREFLIGHT_HEADERS {
            break;
        }
        if !names.contains(&lowered) {
            names.push(lowered);
        }
    }
    names
}

/// Builds the `OPTIONS` preflight request for `request`.
#[must_use]
pub fn build_preflight_request(request: &FetchRequest, origin_value: &str) -> FetchRequest {
    let mut headers = vec![
        ("Origin".to_owned(), origin_value.to_owned()),
        (
            "Access-Control-Request-Method".to_owned(),
            request.method.as_str().to_owned(),
        ),
    ];
    let names = requested_header_names(request);
    if !names.is_empty() {
        headers.push((
            "Access-Control-Request-Headers".to_owned(),
            names.join(", "),
        ));
    }
    FetchRequest {
        url: request.url.clone(),
        method: HttpMethod::Other("OPTIONS".to_owned()),
        headers,
        body: None,
    }
}

#[cfg(test)]
mod tests {
    use browser_core::{FetchRequest, FetchResponse, HttpMethod, Origin, Url};

    use super::{
        build_preflight_request, cors_check_preflight, cors_check_response, is_simple_request,
        requested_header_names, serialize_origin, CorsError, CredentialsMode,
        MAX_PREFLIGHT_HEADERS,
    };

    fn parse(text: &str) -> Option<Url> {
        Url::parse(text).ok()
    }

    fn origin(text: &str) -> Option<Origin> {
        parse(text).and_then(|url| Origin::from_url(&url))
    }

    fn response(status: u16, headers: &[(&str, &str)]) -> Option<FetchResponse> {
        let final_url = parse("https://api.test/data")?;
        Some(FetchResponse {
            status,
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            body: Vec::new(),
            final_url,
        })
    }

    fn request(text: &str, method: HttpMethod, headers: &[(&str, &str)]) -> Option<FetchRequest> {
        let url = parse(text)?;
        Some(FetchRequest {
            url,
            method,
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            body: None,
        })
    }

    #[test]
    fn serializes_default_port_away() {
        let Some(https) = origin("https://example.com:443/") else {
            return;
        };
        let Some(custom) = origin("https://example.com:8443/") else {
            return;
        };
        let Some(http) = origin("http://example.com/") else {
            return;
        };
        assert_eq!(serialize_origin(&https), "https://example.com");
        assert_eq!(serialize_origin(&custom), "https://example.com:8443");
        assert_eq!(serialize_origin(&http), "http://example.com");
    }

    #[test]
    fn allows_matching_explicit_origin_with_vary() {
        let Some(doc) = origin("https://app.test/") else {
            return;
        };
        let Some(resp) = response(
            200,
            &[
                ("Access-Control-Allow-Origin", "https://app.test"),
                ("Vary", "Accept-Encoding, Origin"),
            ],
        ) else {
            return;
        };
        assert_eq!(
            cors_check_response(&doc, CredentialsMode::Omit, &resp),
            Ok(())
        );
    }

    #[test]
    fn rejects_explicit_origin_without_vary() {
        let Some(doc) = origin("https://app.test/") else {
            return;
        };
        let Some(resp) = response(200, &[("Access-Control-Allow-Origin", "https://app.test")])
        else {
            return;
        };
        assert_eq!(
            cors_check_response(&doc, CredentialsMode::Omit, &resp),
            Err(CorsError::MissingVaryOrigin)
        );
    }

    #[test]
    fn wildcard_allowed_without_credentials_only() {
        let Some(doc) = origin("https://app.test/") else {
            return;
        };
        let Some(resp) = response(200, &[("Access-Control-Allow-Origin", "*")]) else {
            return;
        };
        assert_eq!(
            cors_check_response(&doc, CredentialsMode::Omit, &resp),
            Ok(())
        );
        assert_eq!(
            cors_check_response(&doc, CredentialsMode::Include, &resp),
            Err(CorsError::WildcardWithCredentials)
        );
    }

    #[test]
    fn credentials_require_allow_credentials_true() {
        let Some(doc) = origin("https://app.test/") else {
            return;
        };
        let Some(missing) = response(
            200,
            &[
                ("Access-Control-Allow-Origin", "https://app.test"),
                ("Vary", "Origin"),
            ],
        ) else {
            return;
        };
        assert_eq!(
            cors_check_response(&doc, CredentialsMode::Include, &missing),
            Err(CorsError::MissingAllowCredentials)
        );
        let Some(ok) = response(
            200,
            &[
                ("Access-Control-Allow-Origin", "https://app.test"),
                ("Access-Control-Allow-Credentials", "true"),
                ("Vary", "Origin"),
            ],
        ) else {
            return;
        };
        assert_eq!(
            cors_check_response(&doc, CredentialsMode::Include, &ok),
            Ok(())
        );
    }

    #[test]
    fn rejects_missing_and_mismatched_origin() {
        let Some(doc) = origin("https://app.test/") else {
            return;
        };
        let Some(missing) = response(200, &[]) else {
            return;
        };
        assert_eq!(
            cors_check_response(&doc, CredentialsMode::Omit, &missing),
            Err(CorsError::MissingAllowOrigin)
        );
        let Some(other) = response(200, &[("Access-Control-Allow-Origin", "https://evil.test")])
        else {
            return;
        };
        assert!(matches!(
            cors_check_response(&doc, CredentialsMode::Omit, &other),
            Err(CorsError::OriginMismatch { .. })
        ));
    }

    #[test]
    fn preflight_accepts_listed_method_and_headers() {
        let Some(doc) = origin("https://app.test/") else {
            return;
        };
        let Some(resp) = response(
            204,
            &[
                ("Access-Control-Allow-Origin", "https://app.test"),
                ("Access-Control-Allow-Methods", "GET, POST"),
                ("Access-Control-Allow-Headers", "content-type, x-token"),
                ("Vary", "Origin"),
            ],
        ) else {
            return;
        };
        let requested = vec!["x-token".to_owned()];
        assert_eq!(
            cors_check_preflight(&doc, CredentialsMode::Omit, "POST", &requested, &resp),
            Ok(())
        );
    }

    #[test]
    fn preflight_rejects_unlisted_method_header_and_status() {
        let Some(doc) = origin("https://app.test/") else {
            return;
        };
        let Some(resp) = response(
            200,
            &[
                ("Access-Control-Allow-Origin", "https://app.test"),
                ("Access-Control-Allow-Methods", "GET"),
                ("Access-Control-Allow-Headers", "content-type"),
                ("Vary", "Origin"),
            ],
        ) else {
            return;
        };
        let requested = vec!["x-token".to_owned()];
        assert_eq!(
            cors_check_preflight(&doc, CredentialsMode::Omit, "PUT", &[], &resp),
            Err(CorsError::PreflightMethodNotAllowed {
                method: "PUT".to_owned()
            })
        );
        assert_eq!(
            cors_check_preflight(&doc, CredentialsMode::Omit, "GET", &requested, &resp),
            Err(CorsError::PreflightHeaderNotAllowed {
                header: "x-token".to_owned()
            })
        );
        let Some(failed) = response(
            500,
            &[
                ("Access-Control-Allow-Origin", "https://app.test"),
                ("Vary", "Origin"),
            ],
        ) else {
            return;
        };
        assert_eq!(
            cors_check_preflight(&doc, CredentialsMode::Omit, "GET", &[], &failed),
            Err(CorsError::PreflightStatus(500))
        );
    }

    #[test]
    fn simple_request_detection() {
        let Some(get) = request("https://api.test/", HttpMethod::Get, &[]) else {
            return;
        };
        assert!(is_simple_request(&get));

        let Some(accept) = request(
            "https://api.test/",
            HttpMethod::Post,
            &[
                ("Accept", "text/plain"),
                ("Content-Type", "text/plain; charset=utf-8"),
            ],
        ) else {
            return;
        };
        assert!(is_simple_request(&accept));

        let Some(json) = request(
            "https://api.test/",
            HttpMethod::Post,
            &[("Content-Type", "application/json")],
        ) else {
            return;
        };
        assert!(!is_simple_request(&json));

        let Some(custom) = request("https://api.test/", HttpMethod::Get, &[("X-Token", "abc")])
        else {
            return;
        };
        assert!(!is_simple_request(&custom));

        let Some(put) = request("https://api.test/", HttpMethod::Put, &[]) else {
            return;
        };
        assert!(!is_simple_request(&put));
    }

    #[test]
    fn preflight_request_echoes_method_and_headers() {
        let Some(req) = request(
            "https://api.test/items",
            HttpMethod::Put,
            &[
                ("X-Token", "abc"),
                ("Content-Type", "application/json"),
                ("X-Token", "dup"),
                ("Cookie", "sid=1"),
            ],
        ) else {
            return;
        };
        let preflight = build_preflight_request(&req, "https://app.test");
        assert_eq!(preflight.method.as_str(), "OPTIONS");
        assert_eq!(preflight.url, req.url);
        assert!(preflight.body.is_none());
        assert_eq!(preflight.header("origin"), Some("https://app.test"));
        assert_eq!(
            preflight.header("access-control-request-method"),
            Some("PUT")
        );
        assert_eq!(
            preflight.header("access-control-request-headers"),
            Some("x-token, content-type")
        );
        assert_eq!(
            requested_header_names(&req),
            vec!["x-token".to_owned(), "content-type".to_owned()]
        );
    }

    #[test]
    fn preflight_header_list_is_bounded() {
        let headers: Vec<(String, String)> = (0..(MAX_PREFLIGHT_HEADERS + 20))
            .map(|idx| (format!("x-h{idx}"), "v".to_owned()))
            .collect();
        let Some(url) = parse("https://api.test/") else {
            return;
        };
        let req = FetchRequest {
            url,
            method: HttpMethod::Get,
            headers,
            body: None,
        };
        assert_eq!(requested_header_names(&req).len(), MAX_PREFLIGHT_HEADERS);
    }

    #[test]
    fn preflight_requires_coverage_for_unsafe_value_safelisted_name() {
        let doc = Origin {
            scheme: "https".to_owned(),
            host: "app.test".to_owned(),
            port: 443,
        };
        let Some(resp) = response(
            200,
            &[
                ("Access-Control-Allow-Origin", "https://app.test"),
                ("Vary", "Origin"),
                ("Access-Control-Allow-Methods", "GET"),
            ],
        ) else {
            return;
        };
        // Content-Type with a non-simple value was requested (it is in
        // the requested list) and the preflight does not cover it.
        let result = cors_check_preflight(
            &doc,
            CredentialsMode::Omit,
            "GET",
            &["content-type".to_owned()],
            &resp,
        );
        assert!(matches!(
            result,
            Err(CorsError::PreflightHeaderNotAllowed { .. })
        ));
    }
}
