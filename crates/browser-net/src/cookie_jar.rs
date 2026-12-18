//! Per-tab cookie jars.
//!
//! Each tab owns an isolated cookie store, so cookies set while one tab is
//! active are never sent by another tab. Inside a tab, jars are further
//! partitioned by `(ContainerId, Origin)` so multi-account containers never
//! share cookies. Reads also consult parent-domain partitions, so an ordinary
//! `Domain=example.com` cookie set on `example.com` still reaches
//! `sub.example.com`. `Domain`-scoped cookies are stored under their
//! effective domain, so one set on `www.google.com` with
//! `Domain=.google.com` also reaches `google.com` and siblings.
//!
//! `TabMode::Private` tabs use the same in-RAM structure; `TabbedNetClient`
//! drops the whole tab entry on close, leaving nothing behind.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Mutex;

use browser_core::{ContainerId, Origin, TabId, Url};

use super::{CookieJar, NetError};

/// Maximum distinct `(container, origin)` partitions one tab holds.
pub const MAX_COOKIE_PARTITIONS_PER_TAB: usize = 512;

/// Maximum host labels walked when looking up parent-domain partitions.
const MAX_ORIGIN_CHAIN: usize = 33;

type TabJarMap = BTreeMap<TabId, BTreeMap<(ContainerId, Origin), CookieJar>>;

/// Cookie jars keyed by tab, then by `(container, origin)`.
pub struct TabCookieJars {
    jars: Mutex<TabJarMap>,
}

impl TabCookieJars {
    /// Creates an empty set of per-tab jars.
    #[must_use]
    pub fn new() -> Self {
        Self {
            jars: Mutex::new(BTreeMap::new()),
        }
    }

    /// `Cookie` header value for `tab` and `url` in the default container.
    ///
    /// Returns an empty string when the tab has no jar or the lock is
    /// poisoned.
    #[must_use]
    pub fn header_for(&self, tab: TabId, url: &Url) -> String {
        self.header_for_in(tab, ContainerId::DEFAULT, url)
    }

    /// `Cookie` header value for `tab`, `container` and `url`.
    ///
    /// Returns an empty string when the tab has no matching partition or
    /// the lock is poisoned.
    #[must_use]
    pub fn header_for_in(&self, tab: TabId, container: ContainerId, url: &Url) -> String {
        let Some(origin) = Origin::from_url(url) else {
            return String::new();
        };
        let guard = match self.jars.lock() {
            Ok(guard) => guard,
            Err(_) => return String::new(),
        };
        let Some(partitions) = guard.get(&tab) else {
            return String::new();
        };
        let mut headers: Vec<String> = Vec::new();
        for candidate in origin_chain(&origin) {
            if let Some(jar) = partitions.get(&(container, candidate)) {
                let header = jar.header_for(url);
                if !header.is_empty() {
                    headers.push(header);
                }
            }
        }
        headers.join("; ")
    }

    /// Stores a cookie from a `Set-Cookie` header value in `tab`'s jar
    /// for the default container.
    ///
    /// # Errors
    /// Returns [`NetError::Transport`] when the lock is poisoned or the
    /// per-tab partition bound is reached.
    pub fn set_from_header(
        &self,
        tab: TabId,
        header_value: &str,
        url: &Url,
    ) -> Result<(), NetError> {
        self.set_from_header_in(tab, ContainerId::DEFAULT, header_value, url)
    }

    /// Stores a cookie from a `Set-Cookie` header value in `tab`'s jar
    /// for `container`.
    ///
    /// # Errors
    /// Returns [`NetError::Transport`] when the lock is poisoned or the
    /// per-tab partition bound is reached.
    pub fn set_from_header_in(
        &self,
        tab: TabId,
        container: ContainerId,
        header_value: &str,
        url: &Url,
    ) -> Result<(), NetError> {
        let Some(origin) = Origin::from_url(url) else {
            return Ok(());
        };
        let mut guard = self
            .jars
            .lock()
            .map_err(|_| NetError::Transport("cookie lock poisoned".to_owned()))?;
        let partitions = guard.entry(tab).or_default();
        let key = (container, partition_origin(&origin, header_value));
        if !partitions.contains_key(&key) && partitions.len() >= MAX_COOKIE_PARTITIONS_PER_TAB {
            return Err(NetError::Transport(
                "cookie partition limit reached".to_owned(),
            ));
        }
        partitions
            .entry(key)
            .or_insert_with(CookieJar::new)
            .set_from_header(header_value, url);
        Ok(())
    }

    /// Drops expired cookies from every tab and container jar.
    ///
    /// Does nothing when the lock is poisoned.
    pub fn clear_expired_all(&self) {
        if let Ok(mut guard) = self.jars.lock() {
            for partitions in guard.values_mut() {
                for jar in partitions.values_mut() {
                    jar.clear_expired();
                }
            }
        }
    }

    /// Removes `tab`'s jars. Returns true when anything was removed.
    #[must_use]
    pub fn remove_tab(&self, tab: TabId) -> bool {
        match self.jars.lock() {
            Ok(mut guard) => guard.remove(&tab).is_some(),
            Err(_) => false,
        }
    }

    /// Removes every origin partition belonging to `container` from all
    /// tabs (used when a container profile is deleted).
    pub fn clear_container(&self, container: ContainerId) {
        if let Ok(mut guard) = self.jars.lock() {
            for partitions in guard.values_mut() {
                partitions.retain(|key, _| key.0 != container);
            }
            guard.retain(|_, partitions| !partitions.is_empty());
        }
    }

    /// Number of tabs that currently have a jar.
    #[must_use]
    pub fn tab_count(&self) -> usize {
        match self.jars.lock() {
            Ok(guard) => guard.len(),
            Err(_) => 0,
        }
    }

    /// Number of `(container, origin)` partitions held by `tab`.
    #[must_use]
    pub fn partition_count(&self, tab: TabId) -> usize {
        match self.jars.lock() {
            Ok(guard) => guard.get(&tab).map_or(0, BTreeMap::len),
            Err(_) => 0,
        }
    }
}

impl Default for TabCookieJars {
    /// Creates an empty set of per-tab jars.
    fn default() -> Self {
        Self::new()
    }
}

/// Partition a `Set-Cookie` value belongs in: the request origin for
/// host-only cookies, or the effective `Domain` (leading dot stripped)
/// when the attribute domain-matches the request host. Storing a
/// `Domain=.google.com` cookie set on `www.google.com` under just the
/// `www` origin made it invisible to `google.com` and to sibling
/// subdomains such as `accounts.google.com`, even though the inner
/// [`CookieJar`] domain-match would have allowed sending it there.
/// A non-matching `Domain` keeps the request origin; the inner jar
/// rejects such cookies, so no unrelated partition is created.
fn partition_origin(origin: &Origin, header_value: &str) -> Origin {
    let bare = origin.host.trim_start_matches('[').trim_end_matches(']');
    let Some(domain) = header_value
        .split(';')
        .skip(1)
        .filter_map(|attribute| attribute.split_once('='))
        // Last `Domain` wins, matching `CookieJar::set_from_header`.
        .filter(|(key, _)| key.trim().eq_ignore_ascii_case("domain"))
        .last()
        .map(|(_, value)| {
            value
                .trim()
                .trim_start_matches('.')
                .trim_end_matches('.')
                .to_ascii_lowercase()
        })
    else {
        return origin.clone();
    };
    if domain.is_empty() || domain == bare {
        return origin.clone();
    }
    if bare.ends_with(&format!(".{domain}")) {
        return Origin {
            scheme: origin.scheme.clone(),
            host: domain,
            port: origin.port,
        };
    }
    origin.clone()
}

/// Candidate lookup partitions for one origin: the exact origin first,
/// then each parent host with the same scheme and port.
fn origin_chain(origin: &Origin) -> Vec<Origin> {
    let mut chain = vec![origin.clone()];
    let bare = origin.host.trim_start_matches('[').trim_end_matches(']');
    if bare.parse::<IpAddr>().is_ok() {
        return chain;
    }
    let mut host = origin.host.as_str();
    while let Some((_, parent)) = host.split_once('.') {
        if parent.is_empty() {
            break;
        }
        chain.push(Origin {
            scheme: origin.scheme.clone(),
            host: parent.to_owned(),
            port: origin.port,
        });
        host = parent;
        if chain.len() >= MAX_ORIGIN_CHAIN {
            break;
        }
    }
    chain
}

#[cfg(test)]
mod tests {
    use browser_core::{ContainerId, TabId, Url};

    use super::{TabCookieJars, MAX_COOKIE_PARTITIONS_PER_TAB};

    fn parse(text: &str) -> Option<Url> {
        Url::parse(text).ok()
    }

    #[test]
    fn jars_are_isolated_per_tab() {
        let Some(origin) = parse("https://example.com/") else {
            return;
        };
        let Some(page) = parse("https://example.com/page") else {
            return;
        };
        let tab_a = TabId::new(1);
        let tab_b = TabId::new(2);
        let jars = TabCookieJars::new();

        let stored_a = jars.set_from_header(tab_a, "sid=one; Path=/", &origin);
        let stored_b = jars.set_from_header(tab_b, "sid=two; Path=/", &origin);
        assert!(stored_a.is_ok());
        assert!(stored_b.is_ok());
        assert_eq!(jars.tab_count(), 2);

        let header_a = jars.header_for(tab_a, &page);
        let header_b = jars.header_for(tab_b, &page);
        assert!(header_a.contains("sid=one"));
        assert!(!header_a.contains("sid=two"));
        assert!(header_b.contains("sid=two"));
        assert!(!header_b.contains("sid=one"));

        assert!(jars.remove_tab(tab_a));
        assert!(!jars.remove_tab(tab_a));
        assert_eq!(jars.header_for(tab_a, &page), "");
        assert_eq!(jars.header_for(tab_b, &page), "sid=two");
        assert_eq!(jars.tab_count(), 1);
    }

    #[test]
    fn containers_are_isolated_within_one_tab() {
        let Some(origin) = parse("https://example.com/") else {
            return;
        };
        let Some(page) = parse("https://example.com/page") else {
            return;
        };
        let tab = TabId::new(3);
        let jars = TabCookieJars::new();
        assert!(jars
            .set_from_header_in(tab, ContainerId::DEFAULT, "sid=default; Path=/", &origin)
            .is_ok());
        assert!(jars
            .set_from_header_in(tab, ContainerId::WORK, "sid=work; Path=/", &origin)
            .is_ok());

        let default = jars.header_for_in(tab, ContainerId::DEFAULT, &page);
        let work = jars.header_for_in(tab, ContainerId::WORK, &page);
        let dev = jars.header_for_in(tab, ContainerId::DEV, &page);
        assert!(default.contains("sid=default"));
        assert!(!default.contains("sid=work"));
        assert!(work.contains("sid=work"));
        assert!(!work.contains("sid=default"));
        assert_eq!(dev, "");
        assert_eq!(jars.partition_count(tab), 2);
    }

    #[test]
    fn parent_domain_partition_is_consulted() {
        let Some(origin) = parse("https://example.com/") else {
            return;
        };
        let Some(sub) = parse("https://sub.example.com/page") else {
            return;
        };
        let tab = TabId::new(4);
        let jars = TabCookieJars::new();
        assert!(jars
            .set_from_header_in(
                tab,
                ContainerId::DEFAULT,
                "shared=1; Domain=example.com; Path=/",
                &origin,
            )
            .is_ok());
        assert!(jars
            .header_for_in(tab, ContainerId::DEFAULT, &sub)
            .contains("shared=1"));
        // Another container never sees the parent partition.
        assert_eq!(jars.header_for_in(tab, ContainerId::WORK, &sub), "");
    }

    #[test]
    fn leading_dot_domain_cookie_reaches_parent_and_sibling() {
        let Some(www) = parse("https://www.google.com/") else {
            return;
        };
        let Some(apex) = parse("https://google.com/") else {
            return;
        };
        let Some(sibling) = parse("https://accounts.google.com/") else {
            return;
        };
        let Some(other) = parse("https://www.google.evil.com/") else {
            return;
        };
        let tab = TabId::new(5);
        let jars = TabCookieJars::new();
        assert!(jars
            .set_from_header_in(
                tab,
                ContainerId::DEFAULT,
                "sid=shared; Domain=.google.com; Path=/",
                &www,
            )
            .is_ok());
        assert!(jars
            .header_for_in(tab, ContainerId::DEFAULT, &www)
            .contains("sid=shared"));
        assert!(jars
            .header_for_in(tab, ContainerId::DEFAULT, &apex)
            .contains("sid=shared"));
        assert!(jars
            .header_for_in(tab, ContainerId::DEFAULT, &sibling)
            .contains("sid=shared"));
        assert_eq!(jars.header_for_in(tab, ContainerId::DEFAULT, &other), "");
        assert_eq!(jars.header_for_in(tab, ContainerId::WORK, &sibling), "");
    }

    #[test]
    fn container_clear_drops_only_that_container() {
        let Some(origin) = parse("https://example.com/") else {
            return;
        };
        let tab = TabId::new(6);
        let jars = TabCookieJars::new();
        assert!(jars
            .set_from_header_in(tab, ContainerId::DEFAULT, "a=1; Path=/", &origin)
            .is_ok());
        assert!(jars
            .set_from_header_in(tab, ContainerId::WORK, "b=1; Path=/", &origin)
            .is_ok());
        jars.clear_container(ContainerId::WORK);
        assert!(jars
            .header_for_in(tab, ContainerId::DEFAULT, &origin)
            .contains("a=1"));
        assert_eq!(jars.header_for_in(tab, ContainerId::WORK, &origin), "");
        assert_eq!(jars.partition_count(tab), 1);
    }

    #[test]
    fn partition_count_is_bounded() {
        let Some(origin) = parse("https://example.com/") else {
            return;
        };
        let tab = TabId::new(7);
        let jars = TabCookieJars::new();
        for index in 0..MAX_COOKIE_PARTITIONS_PER_TAB {
            let stored = jars.set_from_header_in(
                tab,
                ContainerId::new(index as u64),
                "k=v; Path=/",
                &origin,
            );
            assert!(stored.is_ok());
        }
        assert_eq!(jars.partition_count(tab), MAX_COOKIE_PARTITIONS_PER_TAB);
        let overflow =
            jars.set_from_header_in(tab, ContainerId::new(u64::MAX), "k=v; Path=/", &origin);
        assert!(overflow.is_err());
    }
}
