//! Byte-bounded least-recently-used response cache.
//!
//! This cache is additive: the simpler [`super::ResponseCache`] in the
//! crate root still serves `NetClient`. This cache bounds total stored
//! bytes and evicts the least recently used entry first.
//!
//! Variants: responses carrying a `Vary` header are stored per
//! snapshot of the named request headers (missing header snapshots
//! as the empty string). `Vary: *` responses are never stored. At
//! most [`MAX_VARIANTS_PER_URL`] variants are kept per URL.

use std::collections::{BTreeMap, VecDeque};

use browser_core::{ContainerId, Origin, ResourceLimits, Url};

use super::CacheEntry;

/// Maximum variants stored for a single URL.
pub const MAX_VARIANTS_PER_URL: usize = 8;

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

/// Request-header names a cached response varies on, lowercased and
/// de-duplicated in first-seen order.
fn vary_names_of(entry: &CacheEntry) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for (name, value) in &entry.headers {
        if !name.eq_ignore_ascii_case("vary") {
            continue;
        }
        for part in value.split(',') {
            let lowered = part.trim().to_ascii_lowercase();
            if lowered.is_empty() || names.contains(&lowered) {
                continue;
            }
            names.push(lowered);
        }
    }
    names
}

/// Snapshot of `names` taken from `headers`: first case-insensitive
/// match, value trimmed, or the empty string when absent.
fn snapshot_for(names: &[String], headers: &[(String, String)]) -> Vec<(String, String)> {
    names
        .iter()
        .map(|name| {
            let value = match headers
                .iter()
                .find(|(header_name, _)| header_name.eq_ignore_ascii_case(name))
            {
                Some((_, value)) => value.trim().to_owned(),
                None => String::new(),
            };
            (name.clone(), value)
        })
        .collect()
}

/// Identity string for `order` bookkeeping. Variant matching at
/// lookup time always compares the stored snapshot itself; this key
/// only tracks LRU position and eviction identity.
fn snapshot_key(snapshot: &[(String, String)]) -> String {
    snapshot
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("\u{1f}")
}

/// One cached response plus the request-header snapshot it varies on.
struct Variant {
    entry: CacheEntry,
    vary_names: Vec<String>,
    snapshot: Vec<(String, String)>,
}

/// Response cache with a total byte budget and LRU eviction.
pub struct ByteLruCache {
    entries: BTreeMap<String, Vec<Variant>>,
    order: VecDeque<(String, String)>,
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

    /// Fresh entry for `url` whose `Vary` snapshot matches
    /// `request_headers`, at `now_unix_ms`, if any.
    ///
    /// A hit marks the variant most recently used. A stale matching
    /// variant is removed lazily and the search restarts, so other
    /// variants for the same URL can still match.
    pub fn get(
        &mut self,
        url: &Url,
        request_headers: &[(String, String)],
        now_unix_ms: i64,
    ) -> Option<CacheEntry> {
        let key = url.to_string();
        self.get_keyed(&key, request_headers, now_unix_ms)
    }

    /// Like [`ByteLruCache::get`], but under an explicit storage key.
    /// [`PartitionedCache`] uses this to isolate containers/origins inside
    /// one shared byte budget.
    pub fn get_keyed(
        &mut self,
        key: &str,
        request_headers: &[(String, String)],
        now_unix_ms: i64,
    ) -> Option<CacheEntry> {
        let key = key.to_owned();
        loop {
            let count = self.entries.get(&key).map_or(0, Vec::len);
            let mut removed_stale = false;
            let mut idx = 0usize;
            while idx < count {
                let (matched, fresh) = {
                    let variants = self.entries.get(&key)?;
                    let variant = match variants.get(idx) {
                        Some(variant) => variant,
                        None => break,
                    };
                    let candidate = snapshot_for(&variant.vary_names, request_headers);
                    let matched = candidate == variant.snapshot;
                    let fresh = if matched && variant.entry.is_fresh(now_unix_ms) {
                        Some((variant.entry.clone(), snapshot_key(&variant.snapshot)))
                    } else {
                        None
                    };
                    (matched, fresh)
                };
                if !matched {
                    idx = idx.saturating_add(1);
                    continue;
                }
                if let Some((entry, snap_key)) = fresh {
                    self.touch(&key, &snap_key);
                    return Some(entry);
                }
                // Matched but stale: drop it, then restart the scan.
                self.remove_variant_at(&key, idx);
                removed_stale = true;
                break;
            }
            if !removed_stale {
                return None;
            }
        }
    }

    /// Stores `entry`, evicting least recently used entries until it fits.
    ///
    /// Entries with `max_age_secs == 0`, bodies over
    /// `limits.max_response_bytes`, a total size over the byte
    /// budget, or a `Vary: *` header are not stored. Storing a
    /// variant whose snapshot matches an existing variant for the
    /// same URL replaces it; per-URL variants beyond
    /// [`MAX_VARIANTS_PER_URL`] evict the oldest variant of that URL.
    pub fn put(&mut self, entry: CacheEntry, request_headers: &[(String, String)]) {
        let key = entry.url.to_string();
        self.put_keyed(key, entry, request_headers);
    }

    /// Like [`ByteLruCache::put`], but under an explicit storage key.
    pub fn put_keyed(
        &mut self,
        key: String,
        entry: CacheEntry,
        request_headers: &[(String, String)],
    ) {
        if entry.max_age_secs == 0 || entry.body.len() > self.limits.max_response_bytes {
            return;
        }
        let byte_len = entry_byte_len(&entry);
        if byte_len > self.max_bytes {
            return;
        }
        let vary_names = vary_names_of(&entry);
        if vary_names.iter().any(|name| name == "*") {
            return;
        }
        let snapshot = snapshot_for(&vary_names, request_headers);

        // Replace any existing variant with the same snapshot.
        let duplicate = self.entries.get(&key).and_then(|variants| {
            variants
                .iter()
                .position(|variant| variant.snapshot == snapshot)
        });
        if let Some(idx) = duplicate {
            self.remove_variant_at(&key, idx);
        }

        // Per-URL variant cap: evict this URL's oldest variants.
        while self.entries.get(&key).map_or(0, Vec::len) >= MAX_VARIANTS_PER_URL {
            let oldest = self
                .order
                .iter()
                .find(|(url_key, _)| url_key == &key)
                .map(|(_, snap_key)| snap_key.clone());
            let Some(oldest_key) = oldest else {
                break;
            };
            if !self.remove_variant_by_key(&key, &oldest_key) {
                self.drop_from_order(&key, &oldest_key);
            }
        }

        // Global byte budget: evict from the front of the LRU order.
        while self.current_bytes.saturating_add(byte_len) > self.max_bytes {
            let Some(front) = self.order.pop_front() else {
                break;
            };
            let _removed = self.remove_variant_by_key(&front.0, &front.1);
        }

        let snap_key = snapshot_key(&snapshot);
        self.entries.entry(key.clone()).or_default().push(Variant {
            entry,
            vary_names,
            snapshot,
        });
        self.order.push_back((key, snap_key));
        self.current_bytes = self.current_bytes.saturating_add(byte_len);
    }

    /// Number of stored entries (total variants across all URLs).
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.values().map(Vec::len).sum()
    }

    /// Returns true when no entries are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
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

    fn touch(&mut self, url_key: &str, snap_key: &str) {
        self.drop_from_order(url_key, snap_key);
        self.order
            .push_back((url_key.to_owned(), snap_key.to_owned()));
    }

    fn drop_from_order(&mut self, url_key: &str, snap_key: &str) {
        if let Some(pos) = self
            .order
            .iter()
            .position(|(key, candidate)| key == url_key && candidate == snap_key)
        {
            let _removed = self.order.remove(pos);
        }
    }

    fn remove_variant_at(&mut self, url_key: &str, idx: usize) -> bool {
        let (snap_key, byte_len) = {
            let variants = match self.entries.get_mut(url_key) {
                Some(variants) => variants,
                None => return false,
            };
            if idx >= variants.len() {
                return false;
            }
            let removed = variants.remove(idx);
            (
                snapshot_key(&removed.snapshot),
                entry_byte_len(&removed.entry),
            )
        };
        self.current_bytes = self.current_bytes.saturating_sub(byte_len);
        self.drop_from_order(url_key, &snap_key);
        if self
            .entries
            .get(url_key)
            .is_some_and(|variants| variants.is_empty())
        {
            self.entries.remove(url_key);
        }
        true
    }

    fn remove_variant_by_key(&mut self, url_key: &str, snap_key: &str) -> bool {
        let idx = self.entries.get(url_key).and_then(|variants| {
            variants
                .iter()
                .position(|variant| snapshot_key(&variant.snapshot) == snap_key)
        });
        match idx {
            Some(idx) => self.remove_variant_at(url_key, idx),
            None => false,
        }
    }
}

/// Response cache partitioned by `(ContainerId, Origin)`.
///
/// Partitions are storage keys inside one [`ByteLruCache`], so the total
/// byte budget and LRU eviction stay global: adding containers cannot
/// multiply memory use.
pub struct PartitionedCache {
    inner: ByteLruCache,
}

impl PartitionedCache {
    /// Creates an empty partitioned cache with a total byte budget.
    #[must_use]
    pub fn new(max_bytes: usize, limits: ResourceLimits) -> Self {
        Self {
            inner: ByteLruCache::new(max_bytes, limits),
        }
    }

    /// Fresh entry for `url` in `container`'s origin partition.
    pub fn get(
        &mut self,
        container: ContainerId,
        url: &Url,
        request_headers: &[(String, String)],
        now_unix_ms: i64,
    ) -> Option<CacheEntry> {
        let key = partition_key(container, url);
        self.inner.get_keyed(&key, request_headers, now_unix_ms)
    }

    /// Stores `entry` in `container`'s origin partition.
    pub fn put(
        &mut self,
        container: ContainerId,
        entry: CacheEntry,
        request_headers: &[(String, String)],
    ) {
        let key = partition_key(container, &entry.url);
        self.inner.put_keyed(key, entry, request_headers);
    }

    /// Number of stored entries across all partitions.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns true when no entries are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Total charged bytes of stored entries.
    #[must_use]
    pub const fn current_bytes(&self) -> usize {
        self.inner.current_bytes()
    }

    /// Removes all entries and resets the charged byte count.
    pub fn clear(&mut self) {
        self.inner.clear();
    }
}

/// Stable cache key: container, normalized origin, then URL.
fn partition_key(container: ContainerId, url: &Url) -> String {
    match Origin::from_url(url) {
        Some(origin) => format!("{}\u{1f}{}\u{1f}{}", container.get(), origin.key(), url),
        None => format!("{}\u{1f}opaque\u{1f}{}", container.get(), url),
    }
}

#[cfg(test)]
mod tests {
    use browser_core::{ContainerId, ResourceLimits, Url};

    use super::{entry_byte_len, partition_key, ByteLruCache, PartitionedCache};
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

    fn vary_entry(url: Url, vary: &str) -> CacheEntry {
        let mut entry = entry(url, vec![b'x'; 3], 1_000, 60);
        entry.headers = vec![("Vary".to_owned(), vary.to_owned())];
        entry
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
        cache.put(first, &[]);
        cache.put(entry(url_b.clone(), body.clone(), 1_000, 60), &[]);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.current_bytes(), size * 2);

        // Touch A so B becomes the least recently used entry.
        assert!(cache.get(&url_a, &[], 2_000).is_some());

        cache.put(entry(url_c.clone(), body, 1_000, 60), &[]);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.current_bytes(), size * 2);
        assert!(cache.get(&url_b, &[], 2_000).is_none());
        assert!(cache.get(&url_a, &[], 2_000).is_some());
        assert!(cache.get(&url_c, &[], 2_000).is_some());
    }

    #[test]
    fn oversize_entries_are_skipped() {
        let Some(url) = parse("https://example.com/a") else {
            return;
        };
        let mut tiny_budget = ByteLruCache::new(10, ResourceLimits::default());
        tiny_budget.put(entry(url.clone(), vec![b'x'; 20], 1_000, 60), &[]);
        assert!(tiny_budget.is_empty());

        let limits = ResourceLimits {
            max_response_bytes: 4,
            ..ResourceLimits::default()
        };
        let mut small_responses = ByteLruCache::new(1_000_000, limits);
        small_responses.put(entry(url, vec![b'x'; 5], 1_000, 60), &[]);
        assert!(small_responses.is_empty());
    }

    #[test]
    fn stale_entries_are_not_returned() {
        let Some(url) = parse("https://example.com/a") else {
            return;
        };
        let mut cache = ByteLruCache::new(1_000_000, ResourceLimits::default());
        cache.put(entry(url.clone(), vec![b'x'; 3], 1_000, 60), &[]);
        assert!(cache.get(&url, &[], 2_000).is_some());
        assert!(cache.get(&url, &[], 100_000).is_none());
        assert!(cache.is_empty());
    }

    #[test]
    fn clear_resets_budget_use() {
        let Some(url) = parse("https://example.com/a") else {
            return;
        };
        let mut cache = ByteLruCache::new(1_000_000, ResourceLimits::default());
        cache.put(entry(url, vec![b'x'; 3], 1_000, 60), &[]);
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.current_bytes(), 0);
        assert_eq!(cache.max_bytes(), 1_000_000);
    }

    #[test]
    fn vary_snapshot_hit_and_miss() {
        let Some(url) = parse("https://example.com/a") else {
            return;
        };
        let mut cache = ByteLruCache::new(1_000_000, ResourceLimits::default());
        cache.put(
            vary_entry(url.clone(), "Accept-Language"),
            &[("Accept-Language".to_owned(), "en".to_owned())],
        );
        let hit = cache.get(
            &url,
            &[("Accept-Language".to_owned(), "en".to_owned())],
            2_000,
        );
        assert!(hit.is_some());
        if let Some(hit_entry) = hit {
            assert_eq!(hit_entry.body, vec![b'x'; 3]);
        }
        let miss = cache.get(
            &url,
            &[("Accept-Language".to_owned(), "fr".to_owned())],
            2_000,
        );
        assert!(miss.is_none());
        // A fresh get with no Accept-Language header snapshots as ""
        // and must not match the "en" variant either.
        assert!(cache.get(&url, &[], 2_000).is_none());
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn vary_star_is_not_stored() {
        let Some(url) = parse("https://example.com/a") else {
            return;
        };
        let mut cache = ByteLruCache::new(1_000_000, ResourceLimits::default());
        cache.put(vary_entry(url.clone(), "*"), &[]);
        assert!(cache.is_empty());
        assert!(cache.get(&url, &[], 2_000).is_none());
    }

    #[test]
    fn variant_cap_per_url() {
        let Some(url) = parse("https://example.com/a") else {
            return;
        };
        let mut cache = ByteLruCache::new(1_000_000, ResourceLimits::default());
        for idx in 0..10 {
            cache.put(
                vary_entry(url.clone(), "Accept-Language"),
                &[("Accept-Language".to_owned(), format!("v{idx}"))],
            );
        }
        assert_eq!(cache.len(), 8);
        // Oldest variants were evicted; the newest still hits.
        assert!(cache
            .get(
                &url,
                &[("Accept-Language".to_owned(), "v0".to_owned())],
                2_000,
            )
            .is_none());
        assert!(cache
            .get(
                &url,
                &[("Accept-Language".to_owned(), "v9".to_owned())],
                2_000,
            )
            .is_some());
    }

    #[test]
    fn partitioned_cache_isolates_containers() {
        let Some(url) = parse("https://example.com/a") else {
            return;
        };
        let mut cache = PartitionedCache::new(1_000_000, ResourceLimits::default());
        cache.put(
            ContainerId::DEFAULT,
            entry(url.clone(), b"default".to_vec(), 1_000, 60),
            &[],
        );
        assert!(cache.get(ContainerId::DEFAULT, &url, &[], 2_000).is_some());
        assert!(cache.get(ContainerId::WORK, &url, &[], 2_000).is_none());

        cache.put(
            ContainerId::WORK,
            entry(url.clone(), b"work".to_vec(), 1_000, 60),
            &[],
        );
        let work = cache.get(ContainerId::WORK, &url, &[], 2_000);
        assert_eq!(work.map(|hit| hit.body), Some(b"work".to_vec()));
        let default = cache.get(ContainerId::DEFAULT, &url, &[], 2_000);
        assert_eq!(default.map(|hit| hit.body), Some(b"default".to_vec()));
        assert_eq!(cache.len(), 2);

        // The partition key names the container and normalized origin.
        let key = partition_key(ContainerId::DEV, &url);
        assert!(key.starts_with("1\u{1f}https://example.com:443\u{1f}"));
    }
}
