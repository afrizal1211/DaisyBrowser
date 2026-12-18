//! UserCSS (`*.user.css`) loading and matching.
//!
//! Supports the Stylus-style metadata block
//! (`/* ==UserStyle== ... ==/UserStyle== */`) for descriptive fields and
//! global match patterns, plus `@-moz-document` sections with
//! `domain(...)`, `url(...)`, `url-prefix(...)`, and `glob(...)` conditions.
//!
//! Matching is deliberately regex-free: domains use suffix comparison and
//! globs use forward-only segment scanning, so hostile patterns cannot cause
//! backtracking blowups.
//!
//! Source bytes, rule counts, and nesting depth are bounded by
//! [`ResourceLimits`] (`max_usercss_bytes`, `max_css_rules`,
//! `max_css_nesting_depth`).

use browser_core::{ResourceLimits, Url};

use crate::{CssError, CssParser, StandardCssParser, StyleOrigin, Stylesheet};

/// Maximum match patterns kept for one UserCSS document or section.
pub const MAX_MATCH_PATTERNS: usize = 64;
/// Maximum bytes in one match pattern.
pub const MAX_MATCH_PATTERN_BYTES: usize = 2048;
/// Maximum URL bytes considered by the matcher.
pub const MAX_MATCH_URL_BYTES: usize = 16 * 1024;

/// Returns true when `path` names a UserCSS file (`*.user.css`).
#[must_use]
pub fn is_user_css_path(path: &str) -> bool {
    const SUFFIX: &str = ".user.css";
    path.len() >= SUFFIX.len()
        && path
            .get(path.len().saturating_sub(SUFFIX.len())..)
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(SUFFIX))
}

/// One UserCSS match condition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MatchPattern {
    /// Host equal to the domain, or a subdomain of it.
    Domain(String),
    /// Full URL starts with this prefix.
    UrlPrefix(String),
    /// Full URL equals this value.
    Url(String),
    /// `*` glob matched against the full URL.
    Glob(String),
}

impl MatchPattern {
    /// Parses one condition.
    ///
    /// Accepts `domain(...)`, `url-prefix(...)`, `url(...)`, `glob(...)`,
    /// a metadata `@match`-style URL pattern, or a bare domain. `regexp()`
    /// and unknown functions return `None`: they are intentionally
    /// unsupported so matching stays linear-time.
    #[must_use]
    pub fn parse(input: &str) -> Option<Self> {
        let trimmed = input.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_MATCH_PATTERN_BYTES {
            return None;
        }
        let (name, argument) = match trimmed.find('(') {
            Some(open) if trimmed.ends_with(')') => {
                let argument = trimmed.get(open + 1..trimmed.len().saturating_sub(1))?;
                (Some(trimmed.get(..open)?.trim()), argument.trim())
            }
            _ => (None, trimmed),
        };
        let argument = unquote(argument);
        if argument.is_empty() || argument.len() > MAX_MATCH_PATTERN_BYTES {
            return None;
        }
        if argument.eq_ignore_ascii_case("<all_urls>") {
            return Some(Self::Glob("*".to_owned()));
        }
        match name {
            Some(function) => match function.to_ascii_lowercase().as_str() {
                "domain" => Some(Self::Domain(normalize_domain(argument)?)),
                "url-prefix" => Some(Self::UrlPrefix(argument.to_owned())),
                "url" => Some(Self::Url(argument.to_owned())),
                "glob" => Some(Self::Glob(argument.to_owned())),
                _ => None,
            },
            None => {
                if argument.contains("://") || argument.contains('/') || argument.contains('*') {
                    Some(Self::Glob(argument.to_owned()))
                } else {
                    Some(Self::Domain(normalize_domain(argument)?))
                }
            }
        }
    }

    /// Returns true when this condition matches `url`.
    #[must_use]
    pub fn matches(&self, url: &Url) -> bool {
        let text = url.as_str();
        if text.len() > MAX_MATCH_URL_BYTES {
            return false;
        }
        match self {
            Self::Domain(domain) => match url.host_str() {
                Some(host) => host_matches(host, domain),
                None => false,
            },
            Self::UrlPrefix(prefix) => text.starts_with(prefix.as_str()),
            Self::Url(url) => text == url.as_str(),
            Self::Glob(pattern) => glob_matches(pattern, text),
        }
    }
}

/// Descriptive and global matching metadata from the UserStyle header.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UserCssMetadata {
    /// `@name`.
    pub name: Option<String>,
    /// `@namespace`.
    pub namespace: Option<String>,
    /// `@version`.
    pub version: Option<String>,
    /// `@description`.
    pub description: Option<String>,
    /// `@author`.
    pub author: Option<String>,
    /// Global conditions (`@match`, `@include`, `@domain`, ...).
    ///
    /// An empty list places no metadata restriction.
    pub matches: Vec<MatchPattern>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct UserCssSection {
    matches: Vec<MatchPattern>,
    /// The section declared conditions, but none of them are supported
    /// (for example `regexp(...)`). Such a section never applies.
    unsupported_only: bool,
    css: String,
}

impl UserCssSection {
    fn matches_url(&self, url: &Url) -> bool {
        !self.unsupported_only
            && (self.matches.is_empty() || self.matches.iter().any(|pattern| pattern.matches(url)))
    }
}

/// One parsed UserCSS document.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UserCss {
    /// Header metadata.
    pub metadata: UserCssMetadata,
    sections: Vec<UserCssSection>,
    /// Metadata declared match conditions, but none were supported.
    metadata_unsupported_only: bool,
}

impl UserCss {
    /// Parses a UserCSS document within `limits`.
    ///
    /// # Errors
    /// Returns [`CssError::LimitExceeded`] when the source exceeds
    /// `max_usercss_bytes`.
    pub fn parse(source: &str, limits: &ResourceLimits) -> Result<Self, CssError> {
        if source.len() > limits.max_usercss_bytes {
            return Err(CssError::LimitExceeded {
                limit: "max_usercss_bytes",
                max: limits.max_usercss_bytes,
            });
        }
        let (metadata, body, metadata_unsupported_only) = parse_metadata(source);
        let mut sections: Vec<UserCssSection> = Vec::new();
        extract_moz_document(&body, &mut sections);
        Ok(Self {
            metadata,
            sections,
            metadata_unsupported_only,
        })
    }

    fn metadata_matches(&self, url: &Url) -> bool {
        !self.metadata_unsupported_only
            && (self.metadata.matches.is_empty()
                || self
                    .metadata
                    .matches
                    .iter()
                    .any(|pattern| pattern.matches(url)))
    }

    /// Returns true when at least one section can apply to `url`.
    #[must_use]
    pub fn matches(&self, url: &Url) -> bool {
        self.metadata_matches(url) && self.sections.iter().any(|section| section.matches_url(url))
    }

    /// Builds a [`StyleOrigin::User`] stylesheet for `url`.
    ///
    /// Returns `Ok(None)` when no section applies. The CSS parser enforces
    /// `max_css_bytes`, `max_css_rules`, and `max_css_nesting_depth`.
    ///
    /// # Errors
    /// Propagates parser limit errors and malformed-input errors.
    pub fn stylesheet_for(
        &self,
        url: &Url,
        limits: &ResourceLimits,
    ) -> Result<Option<Stylesheet>, CssError> {
        if !self.metadata_matches(url) {
            return Ok(None);
        }
        let mut css = String::new();
        let mut included = false;
        for section in &self.sections {
            if !section.matches_url(url) {
                continue;
            }
            included = true;
            css.push_str(&section.css);
            css.push('\n');
        }
        if !included || css.trim().is_empty() {
            return Ok(None);
        }
        let stylesheet = StandardCssParser::new().parse(&css, limits)?;
        Ok(Some(stylesheet.with_origin(StyleOrigin::User)))
    }
}

/// Collection of loaded UserCSS documents.
#[derive(Debug, Default)]
pub struct UserCssEngine {
    documents: Vec<UserCss>,
}

impl UserCssEngine {
    /// Creates an empty engine.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            documents: Vec::new(),
        }
    }

    /// Parses and stores one document.
    ///
    /// # Errors
    /// Returns [`CssError`] when the document is over a limit.
    pub fn add(&mut self, source: &str, limits: &ResourceLimits) -> Result<(), CssError> {
        let document = UserCss::parse(source, limits)?;
        self.documents.push(document);
        Ok(())
    }

    /// Number of stored documents.
    #[must_use]
    pub fn len(&self) -> usize {
        self.documents.len()
    }

    /// Returns true when no document is stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.documents.is_empty()
    }

    /// Builds user-origin stylesheets for `url`, in load order.
    ///
    /// # Errors
    /// Propagates parser errors from matching documents.
    pub fn stylesheets_for(
        &self,
        url: &Url,
        limits: &ResourceLimits,
    ) -> Result<Vec<Stylesheet>, CssError> {
        let mut sheets = Vec::new();
        for document in &self.documents {
            if let Some(sheet) = document.stylesheet_for(url, limits)? {
                sheets.push(sheet);
            }
        }
        Ok(sheets)
    }
}

/// Returns true when `host` equals `domain` or is a subdomain of it.
pub(crate) fn host_matches(host: &str, domain: &str) -> bool {
    let host = host.trim_end_matches('.');
    if host.eq_ignore_ascii_case(domain) {
        return true;
    }
    let Some(offset) = host.len().checked_sub(domain.len()) else {
        return false;
    };
    if offset == 0 {
        return false;
    }
    match (host.get(..offset), host.get(offset..)) {
        (Some(prefix), Some(suffix)) => {
            prefix.ends_with('.') && suffix.eq_ignore_ascii_case(domain)
        }
        _ => false,
    }
}

/// Normalizes a cosmetic/UserCSS domain: lower-case, no leading `.`/`*.`.
pub(crate) fn normalize_domain(raw: &str) -> Option<String> {
    let domain = raw
        .trim()
        .trim_start_matches("*.")
        .trim_start_matches('.')
        .to_ascii_lowercase();
    if domain.is_empty() || domain.len() > 253 {
        return None;
    }
    if domain.starts_with('.') || domain.ends_with('.') || domain.contains("..") {
        return None;
    }
    if !domain
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
    {
        return None;
    }
    Some(domain)
}

/// Matches a `*` glob against text without backtracking.
///
/// Literal segments are scanned forward once with linear substring search;
/// the pattern length is bounded, so cost stays linear in the text length.
#[must_use]
pub fn glob_matches(pattern: &str, text: &str) -> bool {
    if pattern.len() > MAX_MATCH_PATTERN_BYTES || text.len() > MAX_MATCH_URL_BYTES {
        return false;
    }
    let starts_with_star = pattern.starts_with('*');
    let ends_with_star = pattern.ends_with('*');
    let segments: Vec<&str> = pattern.split('*').collect();
    let last_index = segments.len().saturating_sub(1);
    let mut rest = text;
    for (index, segment) in segments.iter().enumerate() {
        let segment = *segment;
        if segment.is_empty() {
            continue;
        }
        if index == 0 && !starts_with_star {
            match rest.strip_prefix(segment) {
                Some(tail) => rest = tail,
                None => return false,
            }
            continue;
        }
        if index == last_index && !ends_with_star {
            return rest.ends_with(segment);
        }
        match rest.find(segment) {
            Some(found) => match rest.get(found + segment.len()..) {
                Some(tail) => rest = tail,
                None => return false,
            },
            None => return false,
        }
    }
    ends_with_star || rest.is_empty()
}

fn unquote(raw: &str) -> &str {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    match (bytes.first().copied(), bytes.last().copied()) {
        (Some(first), Some(last))
            if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') =>
        {
            match trimmed.get(1..trimmed.len().saturating_sub(1)) {
                Some(inner) => inner,
                None => trimmed,
            }
        }
        _ => trimmed,
    }
}

fn parse_metadata(source: &str) -> (UserCssMetadata, String, bool) {
    let mut metadata = UserCssMetadata::default();
    let mut body = String::with_capacity(source.len());
    let mut in_metadata = false;
    let mut saw_metadata = false;
    let mut saw_match_key = false;
    for line in source.split_inclusive('\n') {
        let trimmed = line.trim();
        if in_metadata {
            if trimmed.contains("==/UserStyle==") {
                in_metadata = false;
            } else if let Some(rest) = trimmed.strip_prefix('@') {
                saw_match_key |= parse_metadata_line(rest, &mut metadata);
            }
            continue;
        }
        if !saw_metadata && trimmed.contains("==UserStyle==") {
            in_metadata = true;
            saw_metadata = true;
            continue;
        }
        body.push_str(line);
    }
    let unsupported_only = saw_match_key && metadata.matches.is_empty();
    (metadata, body, unsupported_only)
}

/// Parses one metadata line. Returns true when it declared a match key.
fn parse_metadata_line(line: &str, metadata: &mut UserCssMetadata) -> bool {
    let (key, value) = match line.split_once(char::is_whitespace) {
        Some((key, value)) => (key.trim(), value.trim()),
        None => (line.trim(), ""),
    };
    let value = unquote(value);
    let lowered = key.to_ascii_lowercase();
    let is_match_key = matches!(
        lowered.as_str(),
        "match" | "include" | "domain" | "url" | "url-prefix" | "glob"
    );
    if value.is_empty() {
        return is_match_key;
    }
    match lowered.as_str() {
        "name" => metadata.name = Some(value.to_owned()),
        "namespace" => metadata.namespace = Some(value.to_owned()),
        "version" => metadata.version = Some(value.to_owned()),
        "description" => metadata.description = Some(value.to_owned()),
        "author" => metadata.author = Some(value.to_owned()),
        "match" | "include" | "domain" | "url" | "url-prefix" | "glob" => {
            if metadata.matches.len() < MAX_MATCH_PATTERNS {
                let pattern = match lowered.as_str() {
                    "domain" => normalize_domain(value).map(MatchPattern::Domain),
                    "url-prefix" => Some(MatchPattern::UrlPrefix(value.to_owned())),
                    "url" => Some(MatchPattern::Url(value.to_owned())),
                    "glob" => Some(MatchPattern::Glob(value.to_owned())),
                    _ => MatchPattern::parse(value),
                };
                if let Some(pattern) = pattern {
                    metadata.matches.push(pattern);
                }
            }
            return true;
        }
        _ => {}
    }
    false
}

fn starts_with_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    match haystack.get(..needle.len()) {
        Some(prefix) => prefix.eq_ignore_ascii_case(needle),
        None => false,
    }
}

fn parse_moz_prelude(prelude: &str) -> (Vec<MatchPattern>, bool) {
    let parts = match crate::selector::parse_selector_list(prelude) {
        Ok(parts) => parts,
        Err(_) => return (Vec::new(), true),
    };
    let mut patterns = Vec::new();
    for part in &parts {
        if patterns.len() >= MAX_MATCH_PATTERNS {
            break;
        }
        if let Some(pattern) = MatchPattern::parse(part) {
            patterns.push(pattern);
        }
    }
    let unsupported_only = !prelude.trim().is_empty() && patterns.is_empty();
    (patterns, unsupported_only)
}

fn extract_moz_document(css: &str, sections: &mut Vec<UserCssSection>) {
    const MARKER: &str = "@-moz-document";
    let bytes = css.as_bytes();
    let mut index: usize = 0;
    let mut plain_start: usize = 0;
    while index < bytes.len() {
        if bytes.get(index) != Some(&b'@')
            || !starts_with_ascii_case(&bytes[index..], MARKER.as_bytes())
        {
            index += 1;
            continue;
        }
        if let Some(before) = css.get(plain_start..index) {
            if !before.trim().is_empty() {
                sections.push(UserCssSection {
                    matches: Vec::new(),
                    unsupported_only: false,
                    css: before.to_owned(),
                });
            }
        }
        let mut cursor = index.saturating_add(MARKER.len());
        let mut paren_depth: usize = 0;
        let mut quote: Option<u8> = None;
        let mut escaped = false;
        let mut open: Option<usize> = None;
        while cursor < bytes.len() {
            let byte = match bytes.get(cursor) {
                Some(byte) => *byte,
                None => break,
            };
            if let Some(q) = quote {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == q {
                    quote = None;
                }
                cursor += 1;
                continue;
            }
            match byte {
                b'"' | b'\'' => quote = Some(byte),
                b'(' => paren_depth = paren_depth.saturating_add(1),
                b')' => paren_depth = paren_depth.saturating_sub(1),
                b'{' if paren_depth == 0 => {
                    open = Some(cursor);
                    break;
                }
                b'}' if paren_depth == 0 => break,
                _ => {}
            }
            cursor += 1;
        }
        let Some(open_index) = open else {
            if let Some(rest) = css.get(index..) {
                sections.push(UserCssSection {
                    matches: Vec::new(),
                    unsupported_only: false,
                    css: rest.to_owned(),
                });
            }
            return;
        };
        let (matches, unsupported_only) =
            match css.get(index.saturating_add(MARKER.len())..open_index) {
                Some(prelude) => parse_moz_prelude(prelude),
                None => (Vec::new(), true),
            };
        let body_start = open_index.saturating_add(1);
        let mut nesting: usize = 1;
        let mut pos = body_start;
        let mut quote: Option<u8> = None;
        let mut escaped = false;
        let mut body_end = bytes.len();
        while pos < bytes.len() {
            let byte = match bytes.get(pos) {
                Some(byte) => *byte,
                None => break,
            };
            if let Some(q) = quote {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == q {
                    quote = None;
                }
                pos += 1;
                continue;
            }
            match byte {
                b'"' | b'\'' => quote = Some(byte),
                b'{' => nesting = nesting.saturating_add(1),
                b'}' => {
                    nesting = nesting.saturating_sub(1);
                    if nesting == 0 {
                        body_end = pos;
                        break;
                    }
                }
                _ => {}
            }
            pos += 1;
        }
        // Nested `@-moz-document` blocks stay in the body and are skipped
        // by the tolerant CSS parser: never applied without their parent.
        let body = css.get(body_start..body_end).unwrap_or("");
        sections.push(UserCssSection {
            matches,
            unsupported_only,
            css: body.to_owned(),
        });
        index = if body_end < bytes.len() {
            body_end.saturating_add(1)
        } else {
            bytes.len()
        };
        plain_start = index;
    }
    if let Some(tail) = css.get(plain_start..) {
        if !tail.trim().is_empty() {
            sections.push(UserCssSection {
                matches: Vec::new(),
                unsupported_only: false,
                css: tail.to_owned(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Option<Url> {
        Url::parse(text).ok()
    }

    fn parse(source: &str) -> Option<UserCss> {
        UserCss::parse(source, &ResourceLimits::default()).ok()
    }

    fn styles(source: &str, page: &str) -> Option<Stylesheet> {
        let document = parse(source)?;
        let page = url(page)?;
        document
            .stylesheet_for(&page, &ResourceLimits::default())
            .unwrap_or_default()
    }

    #[test]
    fn user_css_paths_are_detected() {
        assert!(is_user_css_path("example.user.css"));
        assert!(is_user_css_path("dir/Example.USER.CSS"));
        assert!(!is_user_css_path("example.css"));
        assert!(!is_user_css_path(""));
        assert!(!is_user_css_path("é"));
    }

    #[test]
    fn metadata_fields_and_global_match() {
        let source = "/* ==UserStyle==\n@name Example\n@namespace test\n@version 1.0\n@description Demo\n@author Me\n@match https://example.com/*\n==/UserStyle== */\np { color: red }";
        let Some(document) = parse(source) else {
            return;
        };
        assert_eq!(document.metadata.name.as_deref(), Some("Example"));
        assert_eq!(document.metadata.version.as_deref(), Some("1.0"));
        assert_eq!(document.metadata.matches.len(), 1);
        assert!(styles(source, "https://example.com/page").is_some());
        assert!(styles(source, "https://other.com/page").is_none());
    }

    #[test]
    fn unsupported_metadata_patterns_never_apply_globally() {
        let source = "/* ==UserStyle==\n@match [bad]\n==/UserStyle== */\np { color: red }";
        assert!(styles(source, "https://example.com/").is_none());
    }

    #[test]
    fn all_urls_metadata_matches_everything() {
        let source = "/* ==UserStyle==\n@match <all_urls>\n==/UserStyle== */\np { color: red }";
        assert!(styles(source, "https://example.com/").is_some());
    }

    #[test]
    fn domain_condition_matches_subdomains_only() {
        let source = "@-moz-document domain(\"example.com\") { .ad { display: none } }";
        assert!(styles(source, "https://example.com/").is_some());
        assert!(styles(source, "https://news.example.com/").is_some());
        assert!(styles(source, "https://badexample.com/").is_none());
        assert!(styles(source, "https://example.com.evil.test/").is_none());
    }

    #[test]
    fn url_prefix_and_exact_url_conditions() {
        let prefix = "@-moz-document url-prefix(https://example.com/app) { p { color: red } }";
        assert!(styles(prefix, "https://example.com/app/page").is_some());
        assert!(styles(prefix, "https://example.com/other").is_none());
        let exact = "@-moz-document url(https://example.com/page) { p { color: red } }";
        assert!(styles(exact, "https://example.com/page").is_some());
        assert!(styles(exact, "https://example.com/page?q=1").is_none());
    }

    #[test]
    fn regexp_conditions_are_rejected() {
        let source = "@-moz-document regexp(\".*\") { p { color: red } }";
        assert!(styles(source, "https://example.com/").is_none());
    }

    #[test]
    fn sections_only_apply_to_their_own_urls() {
        let source = "@-moz-document domain(a.test) { .a { color: red } }\n@-moz-document domain(b.test) { .b { color: blue } }";
        let Some(document) = parse(source) else {
            return;
        };
        let Some(page_a) = url("https://a.test/") else {
            return;
        };
        let Some(page_b) = url("https://b.test/") else {
            return;
        };
        let sheet_a = document.stylesheet_for(&page_a, &ResourceLimits::default());
        let sheet_b = document.stylesheet_for(&page_b, &ResourceLimits::default());
        assert!(matches!(
            sheet_a,
            Ok(Some(ref sheet)) if sheet.rules().iter().any(|rule| rule.selector.as_str() == ".a")
        ));
        assert!(matches!(
            sheet_b,
            Ok(Some(ref sheet)) if sheet.rules().iter().any(|rule| rule.selector.as_str() == ".b")
        ));
    }

    #[test]
    fn built_stylesheet_has_user_origin() {
        let source = "@-moz-document domain(example.com) { p { color: red } }";
        let Some(sheet) = styles(source, "https://example.com/") else {
            return;
        };
        assert_eq!(sheet.origin(), StyleOrigin::User);
    }

    #[test]
    fn usercss_byte_limit_enforced() {
        let limits = ResourceLimits {
            max_usercss_bytes: 8,
            ..ResourceLimits::default()
        };
        assert!(matches!(
            UserCss::parse("p { color: red }", &limits),
            Err(CssError::LimitExceeded {
                limit: "max_usercss_bytes",
                max: 8
            })
        ));
    }

    #[test]
    fn rule_limit_enforced_by_parser() {
        let source = "@-moz-document domain(example.com) { a { color: red } b { color: blue } }";
        let limits = ResourceLimits {
            max_css_rules: 1,
            ..ResourceLimits::default()
        };
        let document = UserCss::parse(source, &limits);
        let Some(document) = document.ok() else {
            return;
        };
        let Some(page) = url("https://example.com/") else {
            return;
        };
        assert!(matches!(
            document.stylesheet_for(&page, &limits),
            Err(CssError::LimitExceeded {
                limit: "max_css_rules",
                ..
            })
        ));
    }

    #[test]
    fn nesting_depth_enforced_by_parser() {
        let source = "@-moz-document domain(example.com) { @media (min-width: 1px) { @media (min-width: 2px) { p { color: red } } } }";
        let limits = ResourceLimits {
            max_css_nesting_depth: 1,
            ..ResourceLimits::default()
        };
        let document = UserCss::parse(source, &limits);
        let Some(document) = document.ok() else {
            return;
        };
        let Some(page) = url("https://example.com/") else {
            return;
        };
        assert!(matches!(
            document.stylesheet_for(&page, &limits),
            Err(CssError::LimitExceeded {
                limit: "max_css_nesting_depth",
                max: 1
            })
        ));
    }

    #[test]
    fn malformed_sources_do_not_panic() {
        let bad = [
            "",
            "@-moz-document",
            "@-moz-document domain( {",
            "@-moz-document domain(\"unterminated) { p { color: red } }",
            "/* ==UserStyle==\n@name x",
            "@-moz-document { } } {",
        ];
        for source in bad {
            let _ = UserCss::parse(source, &ResourceLimits::default());
        }
    }

    #[test]
    fn glob_is_linear_and_bounded() {
        assert!(glob_matches("*", "https://example.com/"));
        assert!(glob_matches(
            "https://*.example.com/*",
            "https://a.example.com/x"
        ));
        assert!(!glob_matches(
            "https://*.example.com/*",
            "https://example.com/x"
        ));
        assert!(glob_matches("a*b*c", "a--b--c"));
        assert!(!glob_matches("a*b*c", "a--b--"));
        assert!(glob_matches("exact", "exact"));
        assert!(!glob_matches("exact", "exactly"));
        let hostile = "*a".repeat(400);
        assert!(glob_matches(&hostile, &"a".repeat(800)));
        assert!(!glob_matches(&hostile, &format!("{}b", "a".repeat(799))));
        let long = "x".repeat(MAX_MATCH_PATTERN_BYTES + 1);
        assert!(!glob_matches(&long, "x"));
    }

    #[test]
    fn engine_collects_matching_stylesheets() {
        let mut engine = UserCssEngine::new();
        let limits = ResourceLimits::default();
        assert!(engine.is_empty());
        assert!(engine
            .add(
                "@-moz-document domain(a.test) { p { color: red } }",
                &limits
            )
            .is_ok());
        assert!(engine
            .add(
                "@-moz-document domain(b.test) { p { color: blue } }",
                &limits
            )
            .is_ok());
        assert_eq!(engine.len(), 2);
        let Some(page) = url("https://a.test/") else {
            return;
        };
        let sheets = engine.stylesheets_for(&page, &limits);
        assert!(sheets.is_ok());
        assert_eq!(sheets.map(|sheets| sheets.len()).unwrap_or(0), 1);
    }
}
