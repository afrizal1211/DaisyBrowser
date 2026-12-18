//! In-memory HTTP Strict Transport Security store (Fase 9).
//!
//! Entries live only for the lifetime of the process: nothing is
//! persisted to disk, [`HstsStore::clear`] wipes everything, and the
//! number of stored hosts is bounded. A known host (or a subdomain of
//! one marked `includeSubDomains`) upgrades `http` requests to
//! `https` before they are sent.

use std::collections::BTreeMap;

use browser_core::Url;

/// Default cap on stored hosts.
pub const MAX_HSTS_ENTRIES: usize = 1000;

/// Upper bound applied to a site's `max-age` (one year).
pub const MAX_HSTS_AGE_SECS: i64 = 31_536_000;

/// One stored host policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HstsEntry {
    /// Policy also applies to subdomains.
    pub include_subdomains: bool,
    /// Absolute expiry, Unix epoch milliseconds.
    pub expires_at_unix_ms: i64,
}

/// Bounded, non-persistent HSTS host table.
#[derive(Debug)]
pub struct HstsStore {
    entries: BTreeMap<String, HstsEntry>,
    max_entries: usize,
}

impl Default for HstsStore {
    fn default() -> Self {
        Self::new(MAX_HSTS_ENTRIES)
    }
}

impl HstsStore {
    /// Creates an empty store holding at most `max_entries` hosts.
    #[must_use]
    pub fn new(max_entries: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            max_entries: max_entries.max(1),
        }
    }

    /// Records `Strict-Transport-Security` headers from a response to
    /// `request_url`. Headers are honored only over HTTPS and never for
    /// IP-literal hosts (RFC 6797). `max-age=0` removes the host.
    pub fn observe_headers(
        &mut self,
        request_url: &Url,
        headers: &[(String, String)],
        now_unix_ms: i64,
    ) {
        if request_url.scheme() != "https" {
            return;
        }
        let Some(host) = host_of(request_url) else {
            return;
        };
        if host.parse::<std::net::IpAddr>().is_ok() {
            return;
        }
        for (name, value) in headers {
            if name.eq_ignore_ascii_case("strict-transport-security") {
                self.observe_one(&host, value, now_unix_ms);
            }
        }
    }

    fn observe_one(&mut self, host: &str, value: &str, now_unix_ms: i64) {
        let mut max_age: Option<i64> = None;
        let mut include_subdomains = false;
        for directive in value.split(';') {
            let directive = directive.trim();
            if directive.is_empty() {
                continue;
            }
            match directive.split_once('=') {
                Some((name, raw)) => {
                    if name.trim().eq_ignore_ascii_case("max-age") {
                        let raw = raw.trim().trim_matches('"');
                        match raw.parse::<i64>() {
                            Ok(secs) if secs >= 0 => max_age = Some(secs),
                            // Invalid max-age invalidates the header.
                            _ => return,
                        }
                    }
                }
                None => {
                    if directive.eq_ignore_ascii_case("includesubdomains") {
                        include_subdomains = true;
                    }
                }
            }
        }
        let Some(secs) = max_age else {
            return;
        };
        if secs == 0 {
            self.entries.remove(host);
            return;
        }
        let capped = secs.min(MAX_HSTS_AGE_SECS);
        let expires_at_unix_ms = now_unix_ms.saturating_add(capped.saturating_mul(1000));
        self.entries.insert(
            host.to_owned(),
            HstsEntry {
                include_subdomains,
                expires_at_unix_ms,
            },
        );
        self.enforce_cap();
    }

    fn enforce_cap(&mut self) {
        while self.entries.len() > self.max_entries {
            let victim = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.expires_at_unix_ms)
                .map(|(host, _)| host.clone());
            match victim {
                Some(host) => {
                    self.entries.remove(&host);
                }
                None => break,
            }
        }
    }

    /// Returns the HTTPS version of an `http` URL when an unexpired
    /// HSTS entry covers its host. `http://host:80` becomes the default
    /// `https` port; other explicit ports are preserved.
    #[must_use]
    pub fn upgrade_url(&self, url: &Url, now_unix_ms: i64) -> Option<Url> {
        if url.scheme() != "http" {
            return None;
        }
        let host = host_of(url)?;
        if host.parse::<std::net::IpAddr>().is_ok() {
            return None;
        }
        self.entry_for(&host, now_unix_ms)?;
        let mut upgraded = url.clone();
        if upgraded.port() == Some(80) {
            let _ = upgraded.set_port(Some(443));
        }
        upgraded.set_scheme("https").ok()?;
        Some(upgraded)
    }

    fn entry_for(&self, host: &str, now_unix_ms: i64) -> Option<&HstsEntry> {
        let mut candidate = host;
        loop {
            if let Some(entry) = self.entries.get(candidate) {
                if entry.expires_at_unix_ms > now_unix_ms
                    && (candidate == host || entry.include_subdomains)
                {
                    return Some(entry);
                }
            }
            let (_, parent) = candidate.split_once('.')?;
            candidate = parent;
        }
    }

    /// Drops expired entries.
    pub fn prune(&mut self, now_unix_ms: i64) {
        self.entries
            .retain(|_, entry| entry.expires_at_unix_ms > now_unix_ms);
    }

    /// Removes every entry.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Number of stored hosts (including expired entries not pruned).
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns true when nothing is stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn host_of(url: &Url) -> Option<String> {
    url.host_str()
        .map(|host| {
            host.trim_matches(|c| c == '[' || c == ']')
                .trim_end_matches('.')
                .to_ascii_lowercase()
        })
        .filter(|host| !host.is_empty())
}

#[cfg(test)]
mod tests {
    use browser_core::Url;

    use super::HstsStore;

    fn parse(text: &str) -> Option<Url> {
        Url::parse(text).ok()
    }

    fn header(value: &str) -> Vec<(String, String)> {
        vec![("Strict-Transport-Security".to_owned(), value.to_owned())]
    }

    #[test]
    fn upgrades_known_host_and_keeps_other_hosts() {
        let Some(source) = parse("https://example.com/") else {
            return;
        };
        let Some(plain) = parse("http://example.com/page") else {
            return;
        };
        let Some(other) = parse("http://other.test/page") else {
            return;
        };
        let mut store = HstsStore::default();
        store.observe_headers(&source, &header("max-age=60"), 1_000);
        let upgraded = store.upgrade_url(&plain, 2_000);
        assert!(upgraded.is_some());
        if let Some(url) = upgraded {
            assert_eq!(url.scheme(), "https");
            assert_eq!(url.as_str(), "https://example.com/page");
        }
        assert!(store.upgrade_url(&other, 2_000).is_none());
    }

    #[test]
    fn include_subdomains_controls_subdomain_upgrade() {
        let Some(source) = parse("https://example.com/") else {
            return;
        };
        let Some(sub) = parse("http://static.example.com/x") else {
            return;
        };
        let mut store = HstsStore::default();
        store.observe_headers(&source, &header("max-age=60"), 1_000);
        assert!(store.upgrade_url(&sub, 2_000).is_none());

        store.observe_headers(&source, &header("max-age=60; includeSubDomains"), 1_000);
        assert!(store.upgrade_url(&sub, 2_000).is_some());
    }

    #[test]
    fn expired_entries_do_not_upgrade() {
        let Some(source) = parse("https://example.com/") else {
            return;
        };
        let Some(plain) = parse("http://example.com/") else {
            return;
        };
        let mut store = HstsStore::default();
        store.observe_headers(&source, &header("max-age=1"), 1_000);
        assert!(store.upgrade_url(&plain, 500).is_some());
        assert!(store.upgrade_url(&plain, 2_000).is_none());
        store.prune(2_000);
        assert!(store.is_empty());
    }

    #[test]
    fn zero_max_age_removes_entry() {
        let Some(source) = parse("https://example.com/") else {
            return;
        };
        let Some(plain) = parse("http://example.com/") else {
            return;
        };
        let mut store = HstsStore::default();
        store.observe_headers(&source, &header("max-age=60"), 1_000);
        assert_eq!(store.len(), 1);
        store.observe_headers(&source, &header("max-age=0"), 1_000);
        assert!(store.is_empty());
        assert!(store.upgrade_url(&plain, 2_000).is_none());
    }

    #[test]
    fn plain_http_response_and_ip_hosts_are_ignored() {
        let Some(plain_source) = parse("http://example.com/") else {
            return;
        };
        let Some(ip_source) = parse("https://127.0.0.1/") else {
            return;
        };
        let mut store = HstsStore::default();
        store.observe_headers(&plain_source, &header("max-age=60"), 1_000);
        store.observe_headers(&ip_source, &header("max-age=60"), 1_000);
        assert!(store.is_empty());
    }

    #[test]
    fn invalid_max_age_is_ignored() {
        let Some(source) = parse("https://example.com/") else {
            return;
        };
        let mut store = HstsStore::default();
        store.observe_headers(&source, &header("max-age=abc"), 1_000);
        store.observe_headers(&source, &header("includeSubDomains"), 1_000);
        assert!(store.is_empty());
    }

    #[test]
    fn entry_count_is_bounded_and_clearable() {
        let mut store = HstsStore::new(2);
        for idx in 0..3 {
            let Some(source) = parse(&format!("https://host{idx}.test/")) else {
                return;
            };
            store.observe_headers(&source, &header("max-age=60"), 1_000);
            assert!(store.len() <= 2);
        }
        store.clear();
        assert!(store.is_empty());
    }

    #[test]
    fn explicit_port_80_becomes_default_https_port() {
        let Some(source) = parse("https://example.com/") else {
            return;
        };
        let Some(plain) = parse("http://example.com:80/x") else {
            return;
        };
        let mut store = HstsStore::default();
        store.observe_headers(&source, &header("max-age=60"), 1_000);
        let upgraded = store.upgrade_url(&plain, 2_000);
        assert_eq!(
            upgraded.as_ref().map(Url::as_str),
            Some("https://example.com/x")
        );
    }
}
