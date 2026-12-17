//! Byte-bounded least-recently-used response cache.
//!
//! This cache is additive: the simpler [`super::ResponseCache`] in the
//! crate root still serves `NetClient`. This cache bounds total stored
//! bytes and evicts the least recently used entry first.

use std::collections::{BTreeMap, VecDeque};

use browser_core::{ResourceLimits, Url};

use super::CacheEntry;

/// Total byte size charged for an entry: URL text, header name and
/// value text, and body bytes.
#[must_use]
pub(crate) fn entry_byte_len(entry: &CacheEntry) -> usize {
    let mut total = entry.url.as_str().len();
    total = total.saturating_add(entry.body.len());
    for (name, value) in &entry.headers {
        total = total.saturating_add(name.len()).saturating_add(value.len());
    }
    total
}

/// Response cache with a total byte budget and LRU eviction.
pub struct ByteLruCache {
    entries: BTreeMap<String, CacheEntry>,
    order: VecDeque<String>,
    current_bytes: usize,
    max_bytes: usize,
    limits: ResourceLimits,
}

impl ByteLruCache {
    /// Creates an empty cache holding at most `max_bytes` of entries.
    #[must_use]
    pub fn new(max_bytes: usize, limits: ResourceLimits) -> Self {
        Self {
            entries: BTreeMap::new(),
            order: VecDeque::new(),
            current_bytes: 0,
            max_bytes,
            limits,
        }
    }

    /// Fresh entry for `url` at `now_unix_ms`, if any.
    ///
    /// A hit marks the entry most recently used. A stale entry is
    /// removed lazily and reported as a miss.
    pub fn get(&mut self, url: &Url, now_unix_ms: i64) -> Option<CacheEntry> {
        let key = url.to_string();
        let entry = match self.entries.get(&key) {
            Some(entry) if entry.is_fresh(now_unix_ms) => entry.clone(),
            Some(_) => {
                self.remove_key(&key);
                return None;
            }
            None => return None,
        };
        self.touch(&key);
        Some(entry)
    }

    /// Stores `entry`, evicting least recently used entries until it fits.
    ///
    /// Entries with `max_age_secs == 0`, bodies over
    /// `limits.max_response_bytes`, or a total size over the byte
    /// budget are not stored.
    pub fn put(&mut self, entry: CacheEntry) {
        if entry.max_age_secs == 0 || entry.body.len() > self.limits.max_response_bytes {
            return;
        }
        let byte_len = entry_byte_len(&entry);
        if byte_len > self.max_bytes {
            return;
        }
        let key = entry.url.to_string();
        if let Some(old) = self.entries.insert(key.clone(), entry) {
            self.current_bytes = self.current_bytes.saturating_sub(entry_byte_len(&old));
        }
        self.drop_from_order(&key);
        while self.current_bytes.saturating_add(byte_len) > self.max_bytes {
            let Some(front) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&front) {
                self.current_bytes = self.current_bytes.saturating_sub(entry_byte_len(&evicted));
            }
        }
        self.order.push_back(key);
        self.current_bytes = self.current_bytes.saturating_add(byte_len);
    }

    /// Number of stored entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns true when no entries are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Total charged bytes of stored entries.
    #[must_use]
    pub const fn current_bytes(&self) -> usize {
        self.current_bytes
    }

    /// Configured total byte budget.
    #[must_use]
    pub const fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Removes all entries and resets the charged byte count.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.current_bytes = 0;
    }

    fn touch(&mut self, key: &str) {
        self.drop_from_order(key);
        self.order.push_back(key.to_owned());
    }

    fn drop_from_order(&mut self, key: &str) {
        if let Some(pos) = self.order.iter().position(|item| item == key) {
            let _removed = self.order.remove(pos);
        }
    }

    fn remove_key(&mut self, key: &str) {
        if let Some(old) = self.entries.remove(key) {
            self.current_bytes = self.current_bytes.saturating_sub(entry_byte_len(&old));
        }
        self.drop_from_order(key);
    }
}

#[cfg(test)]
mod tests {
    use browser_core::{ResourceLimits, Url};

    use super::{entry_byte_len, ByteLruCache};
    use crate::CacheEntry;

    fn parse(text: &str) -> Option<Url> {
        Url::parse(text).ok()
    }

    fn entry(url: Url, body: Vec<u8>, stored_at_unix_ms: i64, max_age_secs: u64) -> CacheEntry {
        CacheEntry {
            url,
            status: 200,
            headers: Vec::new(),
            body,
            stored_at_unix_ms,
            max_age_secs,
        }
    }

    #[test]
    fn eviction_uses_byte_budget_and_recency() {
        let (Some(url_a), Some(url_b), Some(url_c)) = (
            parse("https://example.com/a"),
            parse("https://example.com/b"),
            parse("https://example.com/c"),
        ) else {
            return;
        };
        let body = vec![b'x'; 10];
        let first = entry(url_a.clone(), body.clone(), 1_000, 60);
        let size = entry_byte_len(&first);
        assert_eq!(size, 31);
        let mut cache = ByteLruCache::new(size * 2, ResourceLimits::default());
        cache.put(first);
        cache.put(entry(url_b.clone(), body.clone(), 1_000, 60));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.current_bytes(), size * 2);

        // Touch A so B becomes the least recently used entry.
        assert!(cache.get(&url_a, 2_000).is_some());

        cache.put(entry(url_c.clone(), body, 1_000, 60));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.current_bytes(), size * 2);
        assert!(cache.get(&url_b, 2_000).is_none());
        assert!(cache.get(&url_a, 2_000).is_some());
        assert!(cache.get(&url_c, 2_000).is_some());
    }

    #[test]
    fn oversize_entries_are_skipped() {
        let Some(url) = parse("https://example.com/a") else {
            return;
        };
        let mut tiny_budget = ByteLruCache::new(10, ResourceLimits::default());
        tiny_budget.put(entry(url.clone(), vec![b'x'; 20], 1_000, 60));
        assert!(tiny_budget.is_empty());

        let limits = ResourceLimits {
            max_response_bytes: 4,
            ..ResourceLimits::default()
        };
        let mut small_responses = ByteLruCache::new(1_000_000, limits);
        small_responses.put(entry(url, vec![b'x'; 5], 1_000, 60));
        assert!(small_responses.is_empty());
    }

    #[test]
    fn stale_entries_are_not_returned() {
        let Some(url) = parse("https://example.com/a") else {
            return;
        };
        let mut cache = ByteLruCache::new(1_000_000, ResourceLimits::default());
        cache.put(entry(url.clone(), vec![b'x'; 3], 1_000, 60));
        assert!(cache.get(&url, 2_000).is_some());
        assert!(cache.get(&url, 100_000).is_none());
        assert!(cache.is_empty());
    }

    #[test]
    fn clear_resets_budget_use() {
        let Some(url) = parse("https://example.com/a") else {
            return;
        };
        let mut cache = ByteLruCache::new(1_000_000, ResourceLimits::default());
        cache.put(entry(url, vec![b'x'; 3], 1_000, 60));
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.current_bytes(), 0);
        assert_eq!(cache.max_bytes(), 1_000_000);
    }
}
