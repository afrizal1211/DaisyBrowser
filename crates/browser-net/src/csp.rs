//! Content-Security-Policy parsing and enforcement (Fase 9).
//!
//! [`parse_csp`] turns one header value into a [`CspPolicy`]; unknown
//! directives are ignored and the number of directives/sources is
//! bounded so hostile policies cannot grow memory without limit.
//! [`CspChecker`] evaluates one or more policies (all must allow) for
//! inline/external script, style, image, connect, `base-uri` and
//! `frame-ancestors`.

use browser_core::{CspDirective, CspPolicy, Origin, Url};

/// Maximum source expressions kept per directive.
pub const MAX_SOURCES_PER_DIRECTIVE: usize = 32;

/// Maximum bytes of a policy header that are parsed.
pub const MAX_POLICY_BYTES: usize = 16 * 1024;

/// Maximum length of one source expression that is kept.
const MAX_SOURCE_BYTES: usize = 256;

fn directive_from_name(name: &str) -> Option<CspDirective> {
    match name {
        "default-src" => Some(CspDirective::DefaultSrc),
        "script-src" => Some(CspDirective::ScriptSrc),
        "style-src" => Some(CspDirective::StyleSrc),
        "img-src" => Some(CspDirective::ImgSrc),
        "connect-src" => Some(CspDirective::ConnectSrc),
        "base-uri" => Some(CspDirective::BaseUri),
        "frame-ancestors" => Some(CspDirective::FrameAncestors),
        _ => None,
    }
}

/// Parses one `Content-Security-Policy` header value.
///
/// The first occurrence of a directive wins (per the CSP
/// specification); later duplicates are ignored. Empty or oversized
/// input yields an empty policy.
#[must_use]
pub fn parse_csp(header_value: &str) -> CspPolicy {
    let mut policy = CspPolicy::default();
    let mut used = 0usize;
    for part in header_value.split(';') {
        used = used.saturating_add(part.len().saturating_add(1));
        if used > MAX_POLICY_BYTES {
            break;
        }
        let mut tokens = part.split_whitespace();
        let Some(name) = tokens.next() else {
            continue;
        };
        let Some(directive) = directive_from_name(&name.to_ascii_lowercase()) else {
            continue;
        };
        if policy.directives.contains_key(&directive) {
            continue;
        }
        let sources = policy.directives.entry(directive).or_default();
        for token in tokens.take(MAX_SOURCES_PER_DIRECTIVE) {
            if token.len() <= MAX_SOURCE_BYTES {
                sources.push(token.to_owned());
            }
        }
    }
    policy
}

/// Parses every policy header in order. Empty policies are dropped:
/// a header with no recognized directive enforces nothing.
#[must_use]
pub fn parse_csp_headers<'a>(values: impl IntoIterator<Item = &'a str>) -> Vec<CspPolicy> {
    values
        .into_iter()
        .map(parse_csp)
        .filter(|policy| !policy.directives.is_empty())
        .collect()
}

/// One parsed host source: `[scheme://]host[:port][/path]`.
struct HostSource<'a> {
    scheme: Option<&'a str>,
    host: &'a str,
    port: Option<u16>,
    path: Option<&'a str>,
}

/// Evaluates CSP policies for one document origin.
///
/// Every policy must allow the resource (multiple policies are
/// enforced as an intersection, per the CSP specification). A
/// directive that is absent allows everything unless `default-src`
/// applies; `base-uri` and `frame-ancestors` never fall back to
/// `default-src`.
pub struct CspChecker<'a> {
    policies: &'a [CspPolicy],
    document_origin: &'a Origin,
}

impl<'a> CspChecker<'a> {
    /// Creates a checker for `document_origin` enforcing `policies`.
    #[must_use]
    pub const fn new(policies: &'a [CspPolicy], document_origin: &'a Origin) -> Self {
        Self {
            policies,
            document_origin,
        }
    }

    /// True when inline `<script>` content is allowed. `nonce` matches
    /// a `'nonce-...'` source when provided.
    #[must_use]
    pub fn allows_inline_script(&self, nonce: Option<&str>) -> bool {
        self.inline_allowed(CspDirective::ScriptSrc, nonce)
    }

    /// True when an external script URL may load.
    #[must_use]
    pub fn allows_external_script(&self, url: &Url) -> bool {
        self.url_allowed(CspDirective::ScriptSrc, url)
    }

    /// True when an inline `style` attribute/`<style>` element is allowed.
    #[must_use]
    pub fn allows_inline_style(&self) -> bool {
        self.inline_allowed(CspDirective::StyleSrc, None)
    }

    /// True when an external stylesheet URL may load.
    #[must_use]
    pub fn allows_external_style(&self, url: &Url) -> bool {
        self.url_allowed(CspDirective::StyleSrc, url)
    }

    /// True when an image URL may load.
    #[must_use]
    pub fn allows_image(&self, url: &Url) -> bool {
        self.url_allowed(CspDirective::ImgSrc, url)
    }

    /// True when a `fetch`/XHR/WebSocket target may connect.
    #[must_use]
    pub fn allows_connect(&self, url: &Url) -> bool {
        self.url_allowed(CspDirective::ConnectSrc, url)
    }

    /// True when a `<base href>` URL is allowed.
    #[must_use]
    pub fn allows_base_uri(&self, url: &Url) -> bool {
        self.url_allowed(CspDirective::BaseUri, url)
    }

    /// True when `ancestor` may embed this document.
    #[must_use]
    pub fn allows_frame_ancestor(&self, ancestor: &Origin) -> bool {
        self.policies.iter().all(|policy| {
            match policy.directives.get(&CspDirective::FrameAncestors) {
                None => true,
                Some(sources) => sources
                    .iter()
                    .any(|source| origin_matches_source(source, ancestor, self.document_origin)),
            }
        })
    }

    fn inline_allowed(&self, directive: CspDirective, nonce: Option<&str>) -> bool {
        self.policies.iter().all(|policy| {
            let Some(sources) = policy.source_list(directive) else {
                return true;
            };
            // CSP3: when a nonce-source is present for scripts,
            // 'unsafe-inline' is ignored for that directive.
            let has_nonce_source = sources.iter().any(|source| source_contains_nonce(source));
            sources.iter().any(|source| {
                let lowered = source.to_ascii_lowercase();
                if lowered == "'unsafe-inline'" {
                    return !(directive == CspDirective::ScriptSrc && has_nonce_source);
                }
                match nonce {
                    Some(nonce) => nonce_source_value(source) == Some(nonce),
                    None => false,
                }
            })
        })
    }

    fn url_allowed(&self, directive: CspDirective, url: &Url) -> bool {
        self.policies
            .iter()
            .all(|policy| match effective_sources(policy, directive) {
                Some(sources) => source_list_matches(sources, url, self.document_origin),
                None => true,
            })
    }
}

/// Nonce value of a `'nonce-...'` source expression, if any. The
/// keyword is case-insensitive; the value is case-sensitive.
fn nonce_source_value(source: &str) -> Option<&str> {
    let trimmed = source.trim();
    let inner = trimmed.strip_prefix('\'')?.strip_suffix('\'')?;
    let value = inner.get(6..)?;
    if inner.get(..6)?.eq_ignore_ascii_case("nonce-") {
        Some(value)
    } else {
        None
    }
}

fn source_contains_nonce(source: &str) -> bool {
    nonce_source_value(source).is_some()
}

fn effective_sources(policy: &CspPolicy, directive: CspDirective) -> Option<&[String]> {
    match directive {
        CspDirective::BaseUri | CspDirective::FrameAncestors => {
            policy.directives.get(&directive).map(Vec::as_slice)
        }
        _ => policy.source_list(directive),
    }
}

fn source_list_matches(sources: &[String], url: &Url, document_origin: &Origin) -> bool {
    sources
        .iter()
        .any(|source| source_matches(source, url, document_origin))
}

fn source_matches(raw: &str, url: &Url, document_origin: &Origin) -> bool {
    let source = raw.trim();
    if source.is_empty() {
        return false;
    }
    let lowered = source.to_ascii_lowercase();
    match lowered.as_str() {
        "'none'" => false,
        "'self'" => origin_matches_self(url, document_origin),
        "*" => matches!(url.scheme(), "http" | "https" | "ws" | "wss"),
        _ if lowered.starts_with('\'') => false,
        _ => {
            if let Some(scheme) = scheme_source(&lowered) {
                return scheme_matches(scheme, url.scheme());
            }
            match parse_host_source(&lowered) {
                Some(host_source) => {
                    host_source_matches(&host_source, url, &document_origin.scheme)
                }
                None => false,
            }
        }
    }
}

fn origin_matches_self(url: &Url, document_origin: &Origin) -> bool {
    let Some(origin) = Origin::from_url(url) else {
        return false;
    };
    if &origin == document_origin {
        return true;
    }
    // An http document may also match its https upgrade.
    document_origin.scheme == "http"
        && origin.scheme == "https"
        && origin.host == document_origin.host
        && origin.port == 443
        && document_origin.port == 80
}

fn scheme_source(source: &str) -> Option<&str> {
    let scheme = source.strip_suffix(':')?;
    if scheme.is_empty() || scheme.contains('/') {
        return None;
    }
    let mut chars = scheme.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        Some(scheme)
    } else {
        None
    }
}

fn scheme_matches(source: &str, target: &str) -> bool {
    let source = source.to_ascii_lowercase();
    let target = target.to_ascii_lowercase();
    source == target
        || (source == "http" && target == "https")
        || (source == "ws" && target == "wss")
}

fn parse_host_source(source: &str) -> Option<HostSource<'_>> {
    let (scheme, rest) = match source.split_once("://") {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => (None, source),
    };
    if scheme.is_some_and(str::is_empty) {
        return None;
    }
    let (host_port, path) = match rest.split_once('/') {
        Some((host_port, path)) => (host_port, Some(path)),
        None => (rest, None),
    };
    if host_port.is_empty() {
        return None;
    }
    let (host, port) = split_host_port(host_port)?;
    Some(HostSource {
        scheme,
        host,
        port,
        path,
    })
}

fn split_host_port(input: &str) -> Option<(&str, Option<u16>)> {
    if input.starts_with('[') {
        let close = input.find(']')?;
        let host = input.get(..=close)?;
        let rest = input.get(close + 1..)?;
        if rest.is_empty() {
            return Some((host, None));
        }
        let port = rest.strip_prefix(':')?.parse::<u16>().ok()?;
        return Some((host, Some(port)));
    }
    match input.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => Some((host, Some(port.parse::<u16>().ok()?))),
        Some(_) => None,
        None => Some((input, None)),
    }
}

fn normalize_host(raw: &str) -> String {
    raw.trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase()
}

fn host_matches(source_host: &str, url_host: &str) -> bool {
    let source = normalize_host(source_host);
    let target = normalize_host(url_host);
    if source == "*" {
        return true;
    }
    if let Some(suffix) = source.strip_prefix("*.") {
        return target.ends_with(&format!(".{suffix}"));
    }
    source == target
}

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        _ => None,
    }
}

fn host_source_matches(source: &HostSource<'_>, url: &Url, document_scheme: &str) -> bool {
    let url_scheme = url.scheme().to_ascii_lowercase();
    // A schemeless host-source inherits the document scheme (with
    // the usual http->https upgrade), never a plaintext downgrade.
    let required_scheme = source.scheme.unwrap_or(document_scheme);
    if !scheme_matches(required_scheme, &url_scheme) {
        return false;
    }
    let Some(url_host) = url.host_str() else {
        return false;
    };
    if !host_matches(source.host, url_host) {
        return false;
    }
    match source.port {
        Some(port) => {
            if url.port_or_known_default() != Some(port) {
                return false;
            }
        }
        None => {
            let Some(actual) = url.port_or_known_default() else {
                return false;
            };
            if default_port(&url_scheme) != Some(actual) {
                return false;
            }
        }
    }
    if let Some(path) = source.path.filter(|path| !path.is_empty()) {
        // `parse_host_source` splits at the first '/', so `path` has
        // no leading slash; URL paths always start with one.
        let expected = if path.starts_with('/') {
            path.to_owned()
        } else {
            format!("/{path}")
        };
        let url_path = url.path();
        if expected.ends_with('/') {
            if !url_path.starts_with(&expected) {
                return false;
            }
        } else if url_path != expected {
            return false;
        }
    }
    true
}

fn origin_matches_source(raw: &str, ancestor: &Origin, document_origin: &Origin) -> bool {
    let source = raw.trim();
    if source.is_empty() {
        return false;
    }
    let lowered = source.to_ascii_lowercase();
    match lowered.as_str() {
        "'none'" => false,
        "'self'" => ancestor == document_origin,
        "*" => true,
        _ if lowered.starts_with('\'') => false,
        _ => {
            if let Some(scheme) = scheme_source(&lowered) {
                return scheme_matches(scheme, &ancestor.scheme);
            }
            match parse_host_source(&lowered) {
                Some(host_source) => {
                    let required_scheme = host_source.scheme.unwrap_or(&document_origin.scheme);
                    if !scheme_matches(required_scheme, &ancestor.scheme) {
                        return false;
                    }
                    if !host_matches(host_source.host, &ancestor.host) {
                        return false;
                    }
                    match host_source.port {
                        Some(port) => ancestor.port == port,
                        None => default_port(&ancestor.scheme) == Some(ancestor.port),
                    }
                }
                None => false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use browser_core::{CspDirective, Origin, Url};

    use super::{parse_csp, CspChecker, MAX_SOURCES_PER_DIRECTIVE};

    fn parse(text: &str) -> Option<Url> {
        Url::parse(text).ok()
    }

    fn origin(text: &str) -> Option<Origin> {
        parse(text).and_then(|url| Origin::from_url(&url))
    }

    fn single(header: &str) -> Vec<browser_core::CspPolicy> {
        vec![parse_csp(header)]
    }

    #[test]
    fn parses_known_directives_and_ignores_unknown() {
        let policy = parse_csp(
            "default-src 'self'; script-src 'self' https://cdn.test; img-src *; unknown-src x",
        );
        assert_eq!(
            policy.directives.get(&CspDirective::DefaultSrc),
            Some(&vec!["'self'".to_owned()])
        );
        assert_eq!(
            policy.directives.get(&CspDirective::ScriptSrc),
            Some(&vec!["'self'".to_owned(), "https://cdn.test".to_owned()])
        );
        assert_eq!(
            policy.directives.get(&CspDirective::ImgSrc),
            Some(&vec!["*".to_owned()])
        );
        assert_eq!(policy.directives.len(), 3);
    }

    #[test]
    fn first_duplicate_directive_wins() {
        let policy = parse_csp("script-src a.test; script-src b.test");
        assert_eq!(
            policy.directives.get(&CspDirective::ScriptSrc),
            Some(&vec!["a.test".to_owned()])
        );
    }

    #[test]
    fn source_count_is_bounded() {
        let mut header = String::from("script-src");
        for idx in 0..(MAX_SOURCES_PER_DIRECTIVE + 10) {
            header.push_str(&format!(" host{idx}.test"));
        }
        let policy = parse_csp(&header);
        let sources = match policy.directives.get(&CspDirective::ScriptSrc) {
            Some(sources) => sources,
            None => return,
        };
        assert_eq!(sources.len(), MAX_SOURCES_PER_DIRECTIVE);
    }

    #[test]
    fn none_blocks_and_self_matches_origin() {
        let Some(doc) = origin("https://example.com/") else {
            return;
        };
        let Some(same) = parse("https://example.com/app.js") else {
            return;
        };
        let Some(other) = parse("https://cdn.test/app.js") else {
            return;
        };
        let policies = single("default-src 'none'");
        let checker = CspChecker::new(&policies, &doc);
        assert!(!checker.allows_external_script(&same));

        let policies = single("script-src 'self'");
        let checker = CspChecker::new(&policies, &doc);
        assert!(checker.allows_external_script(&same));
        assert!(!checker.allows_external_script(&other));
    }

    #[test]
    fn host_scheme_and_wildcard_sources() {
        let Some(doc) = origin("https://example.com/") else {
            return;
        };
        let Some(cdn) = parse("https://cdn.example.net/lib.js") else {
            return;
        };
        let Some(sub) = parse("https://static.example.net/lib.js") else {
            return;
        };
        let Some(plain) = parse("http://cdn.example.net/lib.js") else {
            return;
        };

        let policies = single("script-src https://cdn.example.net");
        let checker = CspChecker::new(&policies, &doc);
        assert!(checker.allows_external_script(&cdn));
        assert!(!checker.allows_external_script(&sub));
        assert!(!checker.allows_external_script(&plain));

        let policies = single("script-src *.example.net");
        let checker = CspChecker::new(&policies, &doc);
        assert!(checker.allows_external_script(&cdn));
        assert!(checker.allows_external_script(&sub));
    }

    #[test]
    fn http_scheme_source_upgrades_to_https() {
        let Some(doc) = origin("https://example.com/") else {
            return;
        };
        let Some(https) = parse("https://cdn.test/a.js") else {
            return;
        };
        let Some(http) = parse("http://cdn.test/a.js") else {
            return;
        };
        let policies = single("script-src http:");
        let checker = CspChecker::new(&policies, &doc);
        assert!(checker.allows_external_script(&https));
        assert!(checker.allows_external_script(&http));
    }

    #[test]
    fn inline_script_needs_unsafe_inline_or_nonce() {
        let Some(doc) = origin("https://example.com/") else {
            return;
        };
        let policies = single("script-src 'self'");
        let checker = CspChecker::new(&policies, &doc);
        assert!(!checker.allows_inline_script(None));
        assert!(!checker.allows_inline_script(Some("abc")));

        let policies = single("script-src 'unsafe-inline'");
        let checker = CspChecker::new(&policies, &doc);
        assert!(checker.allows_inline_script(None));

        let policies = single("script-src 'nonce-AbC'");
        let checker = CspChecker::new(&policies, &doc);
        assert!(checker.allows_inline_script(Some("AbC")));
        assert!(!checker.allows_inline_script(Some("abc")));
        assert!(!checker.allows_inline_script(Some("other")));
    }

    #[test]
    fn img_and_connect_fall_back_to_default_src() {
        let Some(doc) = origin("https://example.com/") else {
            return;
        };
        let Some(image) = parse("https://img.test/a.png") else {
            return;
        };
        let Some(api) = parse("https://api.test/data") else {
            return;
        };
        let policies = single("default-src https://img.test");
        let checker = CspChecker::new(&policies, &doc);
        assert!(checker.allows_image(&image));
        assert!(!checker.allows_connect(&api));

        let policies = single("default-src 'none'; connect-src https://api.test");
        let checker = CspChecker::new(&policies, &doc);
        assert!(checker.allows_connect(&api));
        assert!(!checker.allows_image(&image));
    }

    #[test]
    fn base_uri_does_not_fall_back_to_default_src() {
        let Some(doc) = origin("https://example.com/") else {
            return;
        };
        let Some(target) = parse("https://cdn.test/") else {
            return;
        };
        let policies = single("default-src 'none'");
        let checker = CspChecker::new(&policies, &doc);
        assert!(checker.allows_base_uri(&target));

        let policies = single("base-uri 'self'");
        let checker = CspChecker::new(&policies, &doc);
        assert!(!checker.allows_base_uri(&target));
        let Some(same) = parse("https://example.com/docs/") else {
            return;
        };
        assert!(checker.allows_base_uri(&same));
    }

    #[test]
    fn frame_ancestors_checks_embedding_origin() {
        let Some(doc) = origin("https://example.com/") else {
            return;
        };
        let Some(parent) = origin("https://parent.test/") else {
            return;
        };
        let policies = single("frame-ancestors 'self'");
        let checker = CspChecker::new(&policies, &doc);
        assert!(checker.allows_frame_ancestor(&doc));
        assert!(!checker.allows_frame_ancestor(&parent));

        let policies = single("frame-ancestors 'none'");
        let checker = CspChecker::new(&policies, &doc);
        assert!(!checker.allows_frame_ancestor(&doc));

        let policies = single("frame-ancestors https://parent.test");
        let checker = CspChecker::new(&policies, &doc);
        assert!(checker.allows_frame_ancestor(&parent));
    }

    #[test]
    fn host_source_path_prefix_matches_with_leading_slash() {
        let Some(origin) = origin("https://site.test") else {
            return;
        };
        let policies = single("img-src https://example.com/images/");
        let checker = CspChecker::new(&policies, &origin);
        let inside = parse("https://example.com/images/cat.png");
        let outside = parse("https://example.com/other/cat.png");
        assert!(inside.is_some_and(|url| checker.allows_image(&url)));
        assert!(outside.is_some_and(|url| !checker.allows_image(&url)));
    }

    #[test]
    fn schemeless_host_source_inherits_document_scheme() {
        let Some(doc) = origin("https://site.test") else {
            return;
        };
        let policies = single("script-src cdn.example");
        let checker = CspChecker::new(&policies, &doc);
        let secure = parse("https://cdn.example/x.js");
        let plain = parse("http://cdn.example/x.js");
        assert!(secure.is_some_and(|url| checker.allows_external_script(&url)));
        assert!(plain.is_some_and(|url| !checker.allows_external_script(&url)));
    }
}
