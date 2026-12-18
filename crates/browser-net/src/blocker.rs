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

use std::collections::BTreeMap;

use browser_core::{TabId, Url};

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
            Some(host) => self.host_blocked(host),
            None => false,
        }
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

    use super::{BlockerResource, HostBlocker};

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
}
