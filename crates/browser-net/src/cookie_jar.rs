//! Per-tab cookie jars.
//!
//! Each tab owns an isolated [`CookieJar`] so cookies set while one
//! tab is active are never sent by another tab.

use std::collections::BTreeMap;
use std::sync::Mutex;

use browser_core::{TabId, Url};

use super::{CookieJar, NetError};

/// Cookie jars keyed by tab.
pub struct TabCookieJars {
    jars: Mutex<BTreeMap<TabId, CookieJar>>,
}

impl TabCookieJars {
    /// Creates an empty set of per-tab jars.
    #[must_use]
    pub fn new() -> Self {
        Self {
            jars: Mutex::new(BTreeMap::new()),
        }
    }

    /// `Cookie` header value for `tab` and `url`.
    ///
    /// Returns an empty string when the tab has no jar or the lock is
    /// poisoned.
    #[must_use]
    pub fn header_for(&self, tab: TabId, url: &Url) -> String {
        match self.jars.lock() {
            Ok(guard) => match guard.get(&tab) {
                Some(jar) => jar.header_for(url),
                None => String::new(),
            },
            Err(_) => String::new(),
        }
    }

    /// Stores a cookie from a `Set-Cookie` header value in `tab`'s jar.
    ///
    /// # Errors
    /// Returns [`NetError::Transport`] when the lock is poisoned.
    pub fn set_from_header(
        &self,
        tab: TabId,
        header_value: &str,
        url: &Url,
    ) -> Result<(), NetError> {
        let mut guard = self
            .jars
            .lock()
            .map_err(|_| NetError::Transport("cookie lock poisoned".to_owned()))?;
        guard
            .entry(tab)
            .or_insert_with(CookieJar::new)
            .set_from_header(header_value, url);
        Ok(())
    }

    /// Drops expired cookies from every tab jar.
    ///
    /// Does nothing when the lock is poisoned.
    pub fn clear_expired_all(&self) {
        if let Ok(mut guard) = self.jars.lock() {
            for jar in guard.values_mut() {
                jar.clear_expired();
            }
        }
    }

    /// Removes `tab`'s jar. Returns true when a jar was removed.
    #[must_use]
    pub fn remove_tab(&self, tab: TabId) -> bool {
        match self.jars.lock() {
            Ok(mut guard) => guard.remove(&tab).is_some(),
            Err(_) => false,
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
}

impl Default for TabCookieJars {
    /// Creates an empty set of per-tab jars.
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use browser_core::{TabId, Url};

    use super::TabCookieJars;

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
}
