//! Local ad/tracker host blocker (Fase 9).
//!
//! Matching is a suffix match over a reversed-label trie built from an
//! embedded domain list: blocking `doubleclick.net` also blocks
//! `ads.doubleclick.net`, but never `notdoubleclick.net`. No network
//! access happens at startup; the list is compiled in and extra
//! domains can be added locally up to a bound.
//!
//! Top-level navigation is never blocked: the blocker only applies to
//! subresources, so a user-requested page load always proceeds.

use std::collections::{BTreeMap, BTreeSet};

use browser_core::{ResourceLimits, TabId, Url};

/// Maximum domains a blocker holds.
pub const MAX_BLOCKER_DOMAINS: usize = 4096;

/// Maximum labels in one domain.
const MAX_DOMAIN_LABELS: usize = 32;

/// Longest label accepted.
const MAX_LABEL_BYTES: usize = 63;

/// Longest domain accepted.
const MAX_DOMAIN_BYTES: usize = 253;

/// Well-known ad/tracker hosts compiled into the binary.
const EMBEDDED_TRACKER_DOMAINS: &[&str] = &[
    "adnxs.com",
    "adsrvr.org",
    "adservice.google.com",
    "amazon-adsystem.com",
    "amplitude.com",
    "appsflyer.com",
    "branch.io",
    "casalemedia.com",
    "criteo.com",
    "criteo.net",
    "doubleclick.net",
    "facebook.net",
    "google-analytics.com",
    "googleadservices.com",
    "googlesyndication.com",
    "googletagmanager.com",
    "hotjar.com",
    "mixpanel.com",
    "moatads.com",
    "openx.net",
    "outbrain.com",
    "pubmatic.com",
    "quantserve.com",
    "rubiconproject.com",
    "scorecardresearch.com",
    "segment.com",
    "segment.io",
    "taboola.com",
];

/// What a fetch is for: top-level navigation is exempt from blocking.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockerResource {
    /// User-requested page load. Never blocked.
    TopLevelNavigation,
    /// Script, image, frame, XHR, and other page subresources.
    Subresource,
}

#[derive(Default)]
struct DomainNode {
    children: BTreeMap<String, DomainNode>,
    terminal: bool,
}

/// Host blocker with a global switch and per-tab overrides.
pub struct HostBlocker {
    global_enabled: bool,
    tab_overrides: BTreeMap<TabId, bool>,
    root: DomainNode,
    domain_count: usize,
    max_domains: usize,
    rules: FilterRuleSet,
}

impl Default for HostBlocker {
    fn default() -> Self {
        Self::new()
    }
}

impl HostBlocker {
    /// Creates a blocker seeded with the embedded tracker list,
    /// enabled globally.
    #[must_use]
    pub fn new() -> Self {
        Self::with_embedded(EMBEDDED_TRACKER_DOMAINS, MAX_BLOCKER_DOMAINS)
    }

    fn with_embedded(domains: &[&str], max_domains: usize) -> Self {
        let mut blocker = Self {
            global_enabled: true,
            tab_overrides: BTreeMap::new(),
            root: DomainNode::default(),
            domain_count: 0,
            max_domains,
            rules: FilterRuleSet::new(ResourceLimits::default().max_filter_rules),
        };
        for domain in domains {
            let _added = blocker.add_domain(domain);
        }
        blocker
    }

    /// Adds one domain (and implicitly its subdomains). Returns false
    /// when the domain is invalid, already present, or the bound is
    /// reached.
    pub fn add_domain(&mut self, domain: &str) -> bool {
        let Some(domain) = normalize_domain(domain) else {
            return false;
        };
        if self.domain_count >= self.max_domains {
            return false;
        }
        let labels: Vec<&str> = domain.split('.').collect();
        let mut node = &mut self.root;
        for label in labels.iter().rev() {
            node = node.children.entry((*label).to_owned()).or_default();
        }
        if node.terminal {
            return false;
        }
        node.terminal = true;
        self.domain_count = self.domain_count.saturating_add(1);
        true
    }

    /// Enables or disables blocking for every tab without an override.
    pub fn set_global_enabled(&mut self, enabled: bool) {
        self.global_enabled = enabled;
    }

    /// Global switch state.
    #[must_use]
    pub const fn global_enabled(&self) -> bool {
        self.global_enabled
    }

    /// Sets a per-tab override that wins over the global switch.
    pub fn set_tab_enabled(&mut self, tab: TabId, enabled: bool) {
        self.tab_overrides.insert(tab, enabled);
    }

    /// Drops a tab's override (it inherits the global switch again).
    pub fn clear_tab(&mut self, tab: TabId) {
        self.tab_overrides.remove(&tab);
    }

    /// Effective switch for one tab.
    #[must_use]
    pub fn is_enabled_for(&self, tab: TabId) -> bool {
        self.tab_overrides
            .get(&tab)
            .copied()
            .unwrap_or(self.global_enabled)
    }

    /// True when `host` (or a parent domain) is on the list, regardless
    /// of switches.
    #[must_use]
    pub fn host_blocked(&self, host: &str) -> bool {
        let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return false;
        }
        let mut node = &self.root;
        for label in host.rsplit('.') {
            match node.children.get(label) {
                Some(child) => {
                    node = child;
                    if node.terminal {
                        return true;
                    }
                }
                None => return false,
            }
        }
        node.terminal
    }

    /// Decides whether one fetch should be blocked.
    #[must_use]
    pub fn should_block(&self, tab: TabId, url: &Url, resource: BlockerResource) -> bool {
        if resource == BlockerResource::TopLevelNavigation {
            return false;
        }
        if !self.is_enabled_for(tab) {
            return false;
        }
        match url.host_str() {
            Some(host) if self.host_blocked(host) => true,
            _ => self.rules.should_block(url),
        }
    }

    /// Adds one EasyList/uBlock-style rule to the URL matcher.
    pub fn add_filter_rule(&mut self, rule: &str) -> RuleOutcome {
        self.rules.add_rule(rule)
    }

    /// Parses a newline-separated rule list; returns the number of
    /// accepted rules.
    pub fn load_filter_list(&mut self, text: &str) -> usize {
        let mut accepted = 0usize;
        for line in text.lines() {
            if self.rules.add_rule(line) == RuleOutcome::Accepted {
                accepted = accepted.saturating_add(1);
            }
        }
        accepted
    }

    /// Changes the rule-list bound (`ResourceLimits::max_filter_rules`).
    pub fn set_max_filter_rules(&mut self, max: usize) {
        self.rules.set_max_rules(max);
    }

    /// Number of accepted URL filter rules.
    #[must_use]
    pub const fn filter_rule_count(&self) -> usize {
        self.rules.len()
    }

    /// Number of domains on the list.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.domain_count
    }

    /// Returns true when the list has no domains.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.domain_count == 0
    }
}

/// Longest filter rule accepted, in bytes.
pub const MAX_FILTER_RULE_BYTES: usize = 8192;

/// Maximum path-prefix variants stored for one domain rule.
const MAX_PATHS_PER_DOMAIN: usize = 8;

/// Result of adding one rule to a [`FilterRuleSet`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuleOutcome {
    /// Rule was stored.
    Accepted,
    /// An equivalent rule already exists.
    Duplicate,
    /// Syntax is outside the supported linear-time subset.
    Unsupported,
    /// The configured rule bound is exhausted.
    LimitReached,
}

#[derive(Default)]
struct RuleDomainNode {
    children: BTreeMap<String, RuleDomainNode>,
    terminal: bool,
    path_prefixes: Vec<String>,
}

#[derive(Default)]
struct PrefixNode {
    children: BTreeMap<u8, PrefixNode>,
    terminal: bool,
}

/// Linear-time URL matcher for the EasyList/uBlock subset the browser
/// supports: domain rules (`||example.com^`), URL prefixes
/// (`|https://example.com/ads`), and exact URLs (`|https://example.com/x|`),
/// plus `@@` exceptions.
///
/// Rules needing wildcards, separator expressions, or regular expressions
/// are rejected as [`RuleOutcome::Unsupported`] instead of being compiled
/// into a backtracking matcher, so no rule can cause super-linear matching.
pub struct FilterRuleSet {
    domains: RuleDomainNode,
    domain_exceptions: RuleDomainNode,
    prefixes: PrefixNode,
    prefix_exceptions: PrefixNode,
    exact: BTreeSet<String>,
    exact_exceptions: BTreeSet<String>,
    rule_count: usize,
    max_rules: usize,
}

impl Default for FilterRuleSet {
    fn default() -> Self {
        Self::new(ResourceLimits::default().max_filter_rules)
    }
}

impl FilterRuleSet {
    /// Creates an empty matcher holding at most `max_rules` rules.
    #[must_use]
    pub fn new(max_rules: usize) -> Self {
        Self {
            domains: RuleDomainNode::default(),
            domain_exceptions: RuleDomainNode::default(),
            prefixes: PrefixNode::default(),
            prefix_exceptions: PrefixNode::default(),
            exact: BTreeSet::new(),
            exact_exceptions: BTreeSet::new(),
            rule_count: 0,
            max_rules,
        }
    }

    /// Maximum number of rules this matcher accepts.
    #[must_use]
    pub const fn max_rules(&self) -> usize {
        self.max_rules
    }

    /// Changes the rule bound; existing rules are kept (the list can be
    /// over the new bound until rules are dropped by reload).
    pub fn set_max_rules(&mut self, max: usize) {
        self.max_rules = max;
    }

    /// Number of accepted rules.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.rule_count
    }

    /// Returns true when no rules are stored.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.rule_count == 0
    }

    /// Parses and stores one rule.
    pub fn add_rule(&mut self, rule: &str) -> RuleOutcome {
        let trimmed = rule.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('!')
            || trimmed.starts_with('[')
            || trimmed.contains("##")
            || trimmed.contains("#@#")
            || trimmed.contains("#$#")
            || trimmed.len() > MAX_FILTER_RULE_BYTES
        {
            return RuleOutcome::Unsupported;
        }
        let (exception, body) = match trimmed.strip_prefix("@@") {
            Some(rest) => (true, rest),
            None => (false, trimmed),
        };
        let body = strip_rule_options(body).trim();
        if body.is_empty()
            || body.contains('*')
            || (body.starts_with('/') && body.ends_with('/') && body.len() > 1)
        {
            return RuleOutcome::Unsupported;
        }
        if self.rule_count >= self.max_rules {
            return RuleOutcome::LimitReached;
        }
        let outcome = if let Some(domain_body) = body.strip_prefix("||") {
            self.add_domain_pattern(domain_body, exception)
        } else if let Some(rest) = body.strip_prefix('|') {
            match rest.strip_suffix('|') {
                Some(exact) => self.add_exact(exact, exception),
                None => self.add_prefix(rest, exception),
            }
        } else if body.starts_with("http://") || body.starts_with("https://") {
            self.add_prefix(body, exception)
        } else if let Some(domain) = hosts_file_domain(body) {
            self.add_domain(domain, None, exception)
        } else if looks_like_domain(body) {
            self.add_domain(body, None, exception)
        } else {
            RuleOutcome::Unsupported
        };
        if outcome == RuleOutcome::Accepted {
            self.rule_count = self.rule_count.saturating_add(1);
        }
        outcome
    }

    /// True when `url` matches a block rule and no exception rule.
    #[must_use]
    pub fn should_block(&self, url: &Url) -> bool {
        if self.is_exception(url) {
            return false;
        }
        let text = url.to_string();
        domain_matches(&self.domains, url)
            || prefix_matches(&self.prefixes, &text)
            || self.exact.contains(&text)
    }

    /// True when `url` matches an `@@` exception rule.
    #[must_use]
    pub fn is_exception(&self, url: &Url) -> bool {
        let text = url.to_string();
        domain_matches(&self.domain_exceptions, url)
            || prefix_matches(&self.prefix_exceptions, &text)
            || self.exact_exceptions.contains(&text)
    }

    fn add_domain_pattern(&mut self, body: &str, exception: bool) -> RuleOutcome {
        let split = body
            .find(['^', '/', '*', '|', '?', '#'])
            .unwrap_or(body.len());
        let (domain_part, rest) = body.split_at(split);
        let domain = strip_port(domain_part);
        if domain.is_empty() || rest.contains('*') {
            return RuleOutcome::Unsupported;
        }
        let path = if rest.is_empty() {
            None
        } else {
            let after_separator = rest.strip_prefix('^').unwrap_or(rest);
            match after_separator.strip_prefix('/') {
                Some(path) => {
                    let path = path.trim_end_matches('^');
                    if path.is_empty() {
                        None
                    } else {
                        Some(format!("/{path}"))
                    }
                }
                None if after_separator.is_empty() => None,
                None => return RuleOutcome::Unsupported,
            }
        };
        self.add_domain(domain, path, exception)
    }

    fn add_domain(&mut self, domain: &str, path: Option<String>, exception: bool) -> RuleOutcome {
        let Some(domain) = normalize_domain(domain) else {
            return RuleOutcome::Unsupported;
        };
        let root = if exception {
            &mut self.domain_exceptions
        } else {
            &mut self.domains
        };
        let mut node = root;
        for label in domain.rsplit('.') {
            node = node.children.entry(label.to_owned()).or_default();
        }
        match path {
            Some(path) => {
                if node.path_prefixes.iter().any(|existing| existing == &path) {
                    return RuleOutcome::Duplicate;
                }
                if node.path_prefixes.len() >= MAX_PATHS_PER_DOMAIN {
                    return RuleOutcome::LimitReached;
                }
                node.path_prefixes.push(path);
            }
            None => {
                if node.terminal {
                    return RuleOutcome::Duplicate;
                }
                node.terminal = true;
            }
        }
        RuleOutcome::Accepted
    }

    fn add_prefix(&mut self, prefix: &str, exception: bool) -> RuleOutcome {
        if prefix.is_empty() {
            return RuleOutcome::Unsupported;
        }
        let root = if exception {
            &mut self.prefix_exceptions
        } else {
            &mut self.prefixes
        };
        let mut node = root;
        for byte in prefix.bytes() {
            node = node.children.entry(byte).or_default();
        }
        if node.terminal {
            RuleOutcome::Duplicate
        } else {
            node.terminal = true;
            RuleOutcome::Accepted
        }
    }

    fn add_exact(&mut self, exact: &str, exception: bool) -> RuleOutcome {
        if exact.is_empty() {
            return RuleOutcome::Unsupported;
        }
        let set = if exception {
            &mut self.exact_exceptions
        } else {
            &mut self.exact
        };
        if set.insert(exact.to_owned()) {
            RuleOutcome::Accepted
        } else {
            RuleOutcome::Duplicate
        }
    }
}

/// Strips an EasyList `$option,option` suffix when it looks like options.
fn strip_rule_options(rule: &str) -> &str {
    match rule.rsplit_once('$') {
        Some((head, options))
            if !head.is_empty()
                && !options.is_empty()
                && options.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric()
                        || matches!(
                            byte,
                            b'_' | b'-' | b'=' | b',' | b'~' | b'|' | b'.' | b':' | b'/'
                        )
                }) =>
        {
            head
        }
        _ => rule,
    }
}

/// Port suffix is irrelevant for host matching (`example.com:8080`).
fn strip_port(domain: &str) -> &str {
    match domain.rsplit_once(':') {
        Some((host, port))
            if !host.is_empty()
                && !host.contains(':')
                && !port.is_empty()
                && port.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            host
        }
        _ => domain,
    }
}

/// Hosts-file line (`0.0.0.0 example.com`) domain, if present.
fn hosts_file_domain(line: &str) -> Option<&str> {
    let mut parts = line.split_whitespace();
    let first = parts.next()?;
    if first.parse::<std::net::IpAddr>().is_err() {
        return None;
    }
    let second = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    Some(second)
}

fn looks_like_domain(text: &str) -> bool {
    !text.contains('/')
        && !text.contains('?')
        && !text.contains('#')
        && !text.contains('|')
        && !text.contains('^')
        && normalize_domain(strip_port(text)).is_some()
}

fn domain_matches(root: &RuleDomainNode, url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    let path = url.path();
    let mut node = root;
    for label in host.rsplit('.') {
        let Some(child) = node.children.get(label) else {
            return false;
        };
        node = child;
        if node.terminal {
            return true;
        }
        if node
            .path_prefixes
            .iter()
            .any(|prefix| path.starts_with(prefix))
        {
            return true;
        }
    }
    node.terminal
}

fn prefix_matches(root: &PrefixNode, text: &str) -> bool {
    let mut node = root;
    for byte in text.bytes() {
        let Some(child) = node.children.get(&byte) else {
            return false;
        };
        node = child;
        if node.terminal {
            return true;
        }
    }
    false
}

fn normalize_domain(raw: &str) -> Option<String> {
    let domain = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if domain.is_empty() || domain.len() > MAX_DOMAIN_BYTES {
        return None;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() > MAX_DOMAIN_LABELS {
        return None;
    }
    for label in labels {
        if label.is_empty() || label.len() > MAX_LABEL_BYTES {
            return None;
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return None;
        }
    }
    Some(domain)
}

#[cfg(test)]
mod tests {
    use browser_core::{TabId, Url};

    use super::{BlockerResource, FilterRuleSet, HostBlocker, RuleOutcome};

    fn parse(text: &str) -> Option<Url> {
        Url::parse(text).ok()
    }

    #[test]
    fn blocks_domain_and_subdomains_but_not_lookalikes() {
        let mut blocker = HostBlocker::new();
        assert!(blocker.add_domain("tracker.test"));
        assert!(blocker.host_blocked("tracker.test"));
        assert!(blocker.host_blocked("ads.tracker.test"));
        assert!(blocker.host_blocked("TRACKER.TEST."));
        assert!(!blocker.host_blocked("nottracker.test"));
        assert!(!blocker.host_blocked("tracker.test.evil.example"));
        assert!(!blocker.host_blocked(""));
    }

    #[test]
    fn embedded_list_blocks_known_tracker_without_network() {
        let blocker = HostBlocker::new();
        assert!(blocker.host_blocked("ads.doubleclick.net"));
        assert!(!blocker.host_blocked("example.com"));
        assert!(!blocker.is_empty());
    }

    #[test]
    fn toggles_global_and_per_tab() {
        let Some(url) = parse("https://ads.doubleclick.net/pixel") else {
            return;
        };
        let tab = TabId::new(1);
        let other = TabId::new(2);
        let mut blocker = HostBlocker::new();
        assert!(blocker.should_block(tab, &url, BlockerResource::Subresource));

        blocker.set_global_enabled(false);
        assert!(!blocker.should_block(tab, &url, BlockerResource::Subresource));

        blocker.set_tab_enabled(tab, true);
        assert!(blocker.should_block(tab, &url, BlockerResource::Subresource));
        assert!(!blocker.should_block(other, &url, BlockerResource::Subresource));

        blocker.clear_tab(tab);
        assert!(!blocker.should_block(tab, &url, BlockerResource::Subresource));
    }

    #[test]
    fn top_level_navigation_is_never_blocked() {
        let Some(url) = parse("https://doubleclick.net/") else {
            return;
        };
        let blocker = HostBlocker::new();
        assert!(!blocker.should_block(TabId::new(1), &url, BlockerResource::TopLevelNavigation));
        assert!(blocker.should_block(TabId::new(1), &url, BlockerResource::Subresource));
    }

    #[test]
    fn domain_count_is_bounded() {
        let mut blocker = HostBlocker::with_embedded(&["a.test"], 2);
        assert_eq!(blocker.len(), 1);
        assert!(blocker.add_domain("b.test"));
        assert!(!blocker.add_domain("c.test"));
        assert_eq!(blocker.len(), 2);
        // Duplicate is rejected without consuming budget.
        assert!(!blocker.add_domain("a.test"));
    }

    #[test]
    fn invalid_domains_are_rejected() {
        let mut blocker = HostBlocker::with_embedded(&[], 10);
        assert!(!blocker.add_domain(""));
        assert!(!blocker.add_domain("bad domain.test"));
        assert!(!blocker.add_domain("a..test"));
        assert!(blocker.is_empty());
    }

    #[test]
    fn rule_subset_matches_domain_prefix_and_exact() {
        let mut rules = FilterRuleSet::new(16);
        assert_eq!(rules.add_rule("||ads.example^"), RuleOutcome::Accepted);
        assert_eq!(
            rules.add_rule("|https://cdn.example/ads/"),
            RuleOutcome::Accepted
        );
        assert_eq!(
            rules.add_rule("|https://example.com/exact.js|"),
            RuleOutcome::Accepted
        );
        assert_eq!(
            rules.add_rule("@@||ads.example/allowed^"),
            RuleOutcome::Accepted
        );

        let blocked = [
            "https://ads.example/pixel",
            "https://sub.ads.example/pixel",
            "https://cdn.example/ads/banner.png",
            "https://example.com/exact.js",
        ];
        for text in blocked {
            if let Some(url) = parse(text) {
                assert!(rules.should_block(&url), "{text} should be blocked");
            }
        }
        for text in [
            "https://notads.example/",
            "https://cdn.example/other/",
            "https://example.com/exact.js?v=1",
            "https://ads.example/allowed/page",
        ] {
            if let Some(url) = parse(text) {
                assert!(!rules.should_block(&url), "{text} should be allowed");
            }
        }
        // Domain path rules and hosts-file lines are supported too.
        assert_eq!(
            rules.add_rule("||media.example/video"),
            RuleOutcome::Accepted
        );
        assert_eq!(
            rules.add_rule("0.0.0.0 tracker.example"),
            RuleOutcome::Accepted
        );
        if let Some(url) = parse("https://media.example/video/clip.mp4") {
            assert!(rules.should_block(&url));
        }
        if let Some(url) = parse("https://tracker.example/x") {
            assert!(rules.should_block(&url));
        }
    }

    #[test]
    fn rule_count_respects_max_filter_rules() {
        let mut rules = FilterRuleSet::new(3);
        for index in 0..3 {
            assert_eq!(
                rules.add_rule(&format!("||site{index}.example^")),
                RuleOutcome::Accepted
            );
        }
        assert_eq!(rules.len(), 3);
        assert_eq!(
            rules.add_rule("||overflow.example^"),
            RuleOutcome::LimitReached
        );
        assert_eq!(rules.len(), 3);
    }

    #[test]
    fn pathological_rules_and_urls_stay_linear() {
        let mut rules = FilterRuleSet::new(16);
        assert_eq!(rules.add_rule("||evil.example^"), RuleOutcome::Accepted);
        assert_eq!(
            rules.add_rule("|https://evil.example/ads"),
            RuleOutcome::Accepted
        );
        // Regex and wildcard rules are rejected, never compiled.
        assert_eq!(rules.add_rule("/(a+)+$/"), RuleOutcome::Unsupported);
        assert_eq!(
            rules.add_rule(&format!("|{}", "*a".repeat(500))),
            RuleOutcome::Unsupported
        );

        let long_url = format!("https://evil.example/{}", "a".repeat(500_000));
        let Some(url) = parse(&long_url) else {
            return;
        };
        let started = std::time::Instant::now();
        assert!(rules.should_block(&url));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));

        // A URL that misses every branch is also bounded by its length.
        let miss = format!("https://other.example/{}", "b".repeat(500_000));
        if let Some(url) = parse(&miss) {
            let started = std::time::Instant::now();
            assert!(!rules.should_block(&url));
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
        }
    }

    #[test]
    fn host_blocker_consults_url_rules() {
        let mut blocker = HostBlocker::with_embedded(&[], 10);
        blocker.set_max_filter_rules(4);
        assert_eq!(
            blocker.add_filter_rule("||ads.example^"),
            RuleOutcome::Accepted
        );
        assert_eq!(blocker.filter_rule_count(), 1);
        let Some(url) = parse("https://ads.example/pixel") else {
            return;
        };
        assert!(blocker.should_block(TabId::new(1), &url, BlockerResource::Subresource));
        assert!(!blocker.should_block(TabId::new(1), &url, BlockerResource::TopLevelNavigation));
    }
}
