//! Per-origin web storage (`localStorage`), per-tab `sessionStorage`,
//! private-mode isolation, and bounded site-data clearing.
//!
//! An [`Origin`] is never used verbatim as a path component.
//! [`origin_storage_key`] maps it to a short readable label plus a
//! SHA-256 digest using only `[a-z0-9-]`, so hostile hosts such as
//! `../`, Unicode text, or 10k-character names cannot escape the
//! storage root, collide with another origin, or exceed filename
//! limits. Item keys and values stay inside the JSON document and
//! never reach the filesystem layer either.
//!
//! `localStorage` is one versioned JSON document per origin, written
//! through a [`StorageBackend`]; with [`FsStorageBackend`] the write
//! protocol is temp file + `rename`, so a crash leaves either the old
//! document or the new one, never a truncated mix. A leftover temp
//! file is invisible to reads and can be reclaimed with
//! [`FsStorageBackend::recover_temp_files`].
//!
//! `sessionStorage` lives only in memory, keyed by [`TabId`], and is
//! dropped by [`SessionStorage::close_tab`]. [`OriginStorage`] selects
//! a disk backend for [`TabMode::Normal`] and an in-memory backend for
//! [`TabMode::Private`], so private mode never touches disk.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use browser_core::{Origin, TabId, TabMode};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::fs_backend::FsStorageBackend;
use super::{InMemoryStorage, SchemaEnvelope, StorageBackend, StorageError};

/// Backend key prefix owned by [`LocalStorage`].
const LOCAL_STORAGE_PREFIX: &str = "origin-local-";
/// Envelope kind for one origin's localStorage document.
const LOCAL_STORAGE_KIND: &str = "local-storage";
/// Bytes charged per entry on top of key + value length, so empty
/// entries still consume quota and origin count stays bounded.
const ENTRY_OVERHEAD_BYTES: usize = 32;
/// Maximum readable label characters in an origin storage key.
const ORIGIN_LABEL_MAX_CHARS: usize = 24;
/// Name reported for localStorage in [`ClearReport`].
pub const LOCAL_STORAGE_PARTICIPANT: &str = "local-storage";
/// Maximum number of extra site-data participants.
pub const MAX_SITE_DATA_PARTICIPANTS: usize = 16;
/// Default per-origin byte quota (5 MiB, matching common browser policy).
pub const DEFAULT_PER_ORIGIN_BYTES: usize = 5 * 1024 * 1024;
/// Default global byte quota shared by all origins.
pub const DEFAULT_GLOBAL_BYTES: usize = 64 * 1024 * 1024;
/// Default per-tab `sessionStorage` byte quota.
pub const DEFAULT_SESSION_TAB_BYTES: usize = 5 * 1024 * 1024;
/// Default maximum number of tabs holding `sessionStorage` data.
pub const DEFAULT_MAX_SESSION_TABS: usize = 1024;

/// Byte limits for [`LocalStorage`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StorageQuota {
    /// Maximum charged bytes for one origin.
    pub per_origin_bytes: usize,
    /// Maximum charged bytes across every origin.
    pub global_bytes: usize,
}

impl Default for StorageQuota {
    fn default() -> Self {
        Self {
            per_origin_bytes: DEFAULT_PER_ORIGIN_BYTES,
            global_bytes: DEFAULT_GLOBAL_BYTES,
        }
    }
}

/// Limits for [`SessionStorage`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionLimits {
    /// Maximum charged bytes for one tab.
    pub per_tab_bytes: usize,
    /// Maximum number of tabs holding data at once.
    pub max_tabs: usize,
}

impl Default for SessionLimits {
    fn default() -> Self {
        Self {
            per_tab_bytes: DEFAULT_SESSION_TAB_BYTES,
            max_tabs: DEFAULT_MAX_SESSION_TABS,
        }
    }
}

/// Errors reported by origin, session, and site-data storage.
#[derive(Debug, Error)]
pub enum OriginStorageError {
    #[error("storage backend failed: {0}")]
    Storage(#[from] StorageError),
    #[error("origin storage encoding failed: {0}")]
    Encoding(String),
    #[error("stored origin data is corrupt: {0}")]
    Corrupt(String),
    #[error("{scope} limit exceeded (limit {limit})")]
    QuotaExceeded {
        /// Which limit was hit.
        scope: &'static str,
        /// Configured maximum.
        limit: usize,
    },
    #[error("storage lock poisoned")]
    LockPoisoned,
    #[error("site-data participant error: {0}")]
    Participant(String),
}

/// One store that participates in site-data clearing (cookies, cache,
/// or any other origin-scoped data owned by another crate).
pub trait SiteDataParticipant: Send + Sync {
    /// Removes all data scoped to `origin`.
    ///
    /// # Errors
    /// Returns the participant's own failure, which is collected in
    /// the [`ClearReport`] without stopping the other participants.
    fn clear_origin(&self, origin: &Origin) -> Result<(), OriginStorageError>;

    /// Removes all data for every origin.
    ///
    /// # Errors
    /// Returns the participant's own failure, which is collected in
    /// the [`ClearReport`] without stopping the other participants.
    fn clear_all(&self) -> Result<(), OriginStorageError>;
}

/// Outcome of one site-data clearing request.
#[derive(Debug, Default)]
pub struct ClearReport {
    /// Stores cleared successfully, in deterministic order.
    pub cleared: Vec<String>,
    /// Stores that failed, with their error, in the same order.
    pub failures: Vec<(String, OriginStorageError)>,
}

impl ClearReport {
    /// True when every store cleared without error.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.failures.is_empty()
    }
}

/// Stable, filesystem-safe component for `origin`.
///
/// The result uses only `[a-z0-9-]`, is at most
/// [`ORIGIN_LABEL_MAX_CHARS`] + 1 + 64 bytes long, and never contains
/// raw origin text: a readable label is followed by the SHA-256
/// digest of [`Origin::key`], so different origins (including
/// different ports or schemes) get different keys.
#[must_use]
pub fn origin_storage_key(origin: &Origin) -> String {
    let mut label = String::new();
    for ch in origin
        .scheme
        .chars()
        .chain(std::iter::once('-'))
        .chain(origin.host.chars())
    {
        if label.len() >= ORIGIN_LABEL_MAX_CHARS {
            break;
        }
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            label.push(lower);
        } else {
            label.push('-');
        }
    }
    let label = label.trim_matches('-');
    let label = if label.is_empty() { "origin" } else { label };
    format!("{label}-{}", hex_encode(&sha256(origin.key().as_bytes())))
}

/// Backend key holding one origin's localStorage document.
fn backend_key(origin: &Origin) -> String {
    format!("{LOCAL_STORAGE_PREFIX}{}", origin_storage_key(origin))
}

/// Charged cost of one entry.
fn entry_cost(key: &str, value: &str) -> usize {
    key.len()
        .saturating_add(value.len())
        .saturating_add(ENTRY_OVERHEAD_BYTES)
}

/// Charged cost of one origin's or tab's entries.
fn entries_cost(entries: &BTreeMap<String, String>) -> usize {
    entries.iter().fold(0usize, |total, (key, value)| {
        total.saturating_add(entry_cost(key, value))
    })
}

/// Persisted payload for one origin.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct StoredOriginEntries {
    origin: String,
    entries: BTreeMap<String, String>,
}

fn encode_origin_entries(
    origin: &Origin,
    entries: &BTreeMap<String, String>,
) -> Result<Vec<u8>, OriginStorageError> {
    let stored = StoredOriginEntries {
        origin: origin.key(),
        entries: entries.clone(),
    };
    let payload = serde_json::to_vec(&stored)
        .map_err(|err| OriginStorageError::Encoding(format!("origin entries: {err}")))?;
    serde_json::to_vec(&SchemaEnvelope::new(LOCAL_STORAGE_KIND, payload))
        .map_err(|err| OriginStorageError::Encoding(format!("origin envelope: {err}")))
}

fn decode_origin_entries(bytes: &[u8]) -> Result<StoredOriginEntries, OriginStorageError> {
    let envelope: SchemaEnvelope = serde_json::from_slice(bytes).map_err(|err| {
        OriginStorageError::Corrupt(format!("origin record is not an envelope: {err}"))
    })?;
    envelope.check_supported()?;
    if envelope.kind != LOCAL_STORAGE_KIND {
        return Err(OriginStorageError::Corrupt(format!(
            "origin record has kind {:?}, expected {LOCAL_STORAGE_KIND:?}",
            envelope.kind
        )));
    }
    serde_json::from_slice(&envelope.payload)
        .map_err(|err| OriginStorageError::Corrupt(format!("origin payload is corrupt: {err}")))
}

/// Persistent per-origin key/value storage with byte quotas.
///
/// One versioned JSON document per origin is stored under a hashed
/// backend key. Every mutation is a read-check-write serialized by an
/// internal lock, and the document is committed with a single
/// [`StorageBackend::put`], which [`FsStorageBackend`] implements as
/// temp file + `rename`.
#[derive(Clone)]
pub struct LocalStorage {
    backend: Arc<dyn StorageBackend>,
    quota: StorageQuota,
    operations: Arc<Mutex<()>>,
}

impl LocalStorage {
    /// Creates storage over `backend` with [`StorageQuota::default`].
    #[must_use]
    pub fn new(backend: impl StorageBackend + 'static) -> Self {
        Self::with_quota(backend, StorageQuota::default())
    }

    /// Creates storage over `backend` with explicit quotas.
    #[must_use]
    pub fn with_quota(backend: impl StorageBackend + 'static, quota: StorageQuota) -> Self {
        Self::from_shared(Arc::new(backend), quota)
    }

    /// Creates storage over an already shared backend.
    #[must_use]
    pub fn from_shared(backend: Arc<dyn StorageBackend>, quota: StorageQuota) -> Self {
        Self {
            backend,
            quota,
            operations: Arc::new(Mutex::new(())),
        }
    }

    /// The wrapped backend.
    #[must_use]
    pub fn backend(&self) -> &Arc<dyn StorageBackend> {
        &self.backend
    }

    /// Configured byte quotas.
    #[must_use]
    pub const fn quota(&self) -> StorageQuota {
        self.quota
    }

    fn lock_operations(&self) -> Result<MutexGuard<'_, ()>, OriginStorageError> {
        self.operations
            .lock()
            .map_err(|_| OriginStorageError::LockPoisoned)
    }

    /// Largest document accepted for one origin; keeps parsing bounded.
    fn document_cap(&self) -> usize {
        self.quota
            .per_origin_bytes
            .saturating_mul(2)
            .saturating_add(4096)
    }

    fn load_entries(
        &self,
        origin: &Origin,
    ) -> Result<BTreeMap<String, String>, OriginStorageError> {
        let key = backend_key(origin);
        let Some(bytes) = self.backend.get(&key)? else {
            return Ok(BTreeMap::new());
        };
        if bytes.len() > self.document_cap() {
            return Err(OriginStorageError::Corrupt(format!(
                "origin record under {key} is {} bytes, over the {} byte cap",
                bytes.len(),
                self.document_cap()
            )));
        }
        let stored = decode_origin_entries(&bytes)?;
        if stored.origin != origin.key() {
            return Err(OriginStorageError::Corrupt(format!(
                "origin record under {key} belongs to {:?}, not {:?}",
                stored.origin,
                origin.key()
            )));
        }
        Ok(stored.entries)
    }

    fn store_entries(
        &self,
        origin: &Origin,
        entries: &BTreeMap<String, String>,
    ) -> Result<(), OriginStorageError> {
        let key = backend_key(origin);
        if entries.is_empty() {
            self.backend.delete(&key)?;
            return Ok(());
        }
        let bytes = encode_origin_entries(origin, entries)?;
        self.backend.put(&key, &bytes)?;
        Ok(())
    }

    fn origin_backend_keys(&self) -> Result<Vec<String>, OriginStorageError> {
        let mut keys = self.backend.keys()?;
        keys.retain(|key| key.starts_with(LOCAL_STORAGE_PREFIX));
        keys.sort();
        keys.dedup();
        Ok(keys)
    }

    /// Total charged bytes; caller must hold the operation lock.
    fn total_bytes_unlocked(&self) -> Result<usize, OriginStorageError> {
        let mut total = 0usize;
        for key in self.origin_backend_keys()? {
            let Some(bytes) = self.backend.get(&key)? else {
                continue;
            };
            if bytes.len() > self.document_cap() {
                continue;
            }
            if let Ok(stored) = decode_origin_entries(&bytes) {
                total = total.saturating_add(entries_cost(&stored.entries));
            }
        }
        Ok(total)
    }

    /// Reads `key` from `origin`.
    ///
    /// # Errors
    /// Returns [`OriginStorageError::Corrupt`] for unreadable records
    /// and backend errors unchanged.
    pub fn get(&self, origin: &Origin, key: &str) -> Result<Option<String>, OriginStorageError> {
        let _guard = self.lock_operations()?;
        let entries = self.load_entries(origin)?;
        Ok(entries.get(key).cloned())
    }

    /// Stores `value` under `key` for `origin`.
    ///
    /// # Errors
    /// Returns [`OriginStorageError::QuotaExceeded`] when the
    /// per-origin or global byte quota would be exceeded, and
    /// [`OriginStorageError::Corrupt`] when the stored record is
    /// unreadable (clear it first to recover).
    pub fn set(&self, origin: &Origin, key: &str, value: &str) -> Result<(), OriginStorageError> {
        let _guard = self.lock_operations()?;
        let mut entries = self.load_entries(origin)?;
        let old_cost = entries.get(key).map_or(0, |old| entry_cost(key, old));
        let new_cost = entry_cost(key, value);
        let projected_origin = entries_cost(&entries)
            .saturating_sub(old_cost)
            .saturating_add(new_cost);
        if projected_origin > self.quota.per_origin_bytes {
            return Err(OriginStorageError::QuotaExceeded {
                scope: "origin storage",
                limit: self.quota.per_origin_bytes,
            });
        }
        let projected_global = self
            .total_bytes_unlocked()?
            .saturating_sub(old_cost)
            .saturating_add(new_cost);
        if projected_global > self.quota.global_bytes {
            return Err(OriginStorageError::QuotaExceeded {
                scope: "global storage",
                limit: self.quota.global_bytes,
            });
        }
        entries.insert(key.to_owned(), value.to_owned());
        self.store_entries(origin, &entries)
    }

    /// Removes `key` from `origin`. Returns true when it existed.
    ///
    /// # Errors
    /// Returns [`OriginStorageError::Corrupt`] for unreadable records
    /// and backend errors unchanged.
    pub fn remove(&self, origin: &Origin, key: &str) -> Result<bool, OriginStorageError> {
        let _guard = self.lock_operations()?;
        let mut entries = self.load_entries(origin)?;
        if entries.remove(key).is_none() {
            return Ok(false);
        }
        self.store_entries(origin, &entries)?;
        Ok(true)
    }

    /// All keys for `origin`, sorted.
    ///
    /// # Errors
    /// Returns [`OriginStorageError::Corrupt`] for unreadable records
    /// and backend errors unchanged.
    pub fn keys(&self, origin: &Origin) -> Result<Vec<String>, OriginStorageError> {
        let _guard = self.lock_operations()?;
        Ok(self.load_entries(origin)?.into_keys().collect())
    }

    /// Charged bytes used by `origin`.
    ///
    /// # Errors
    /// Returns [`OriginStorageError::Corrupt`] for unreadable records
    /// and backend errors unchanged.
    pub fn origin_bytes(&self, origin: &Origin) -> Result<usize, OriginStorageError> {
        let _guard = self.lock_operations()?;
        Ok(entries_cost(&self.load_entries(origin)?))
    }

    /// Charged bytes used by every origin.
    ///
    /// # Errors
    /// Returns backend errors unchanged. Unreadable origin records are
    /// skipped; read them with [`Self::get`] to see their error.
    pub fn total_bytes(&self) -> Result<usize, OriginStorageError> {
        let _guard = self.lock_operations()?;
        self.total_bytes_unlocked()
    }

    /// Number of origins with a stored record.
    ///
    /// # Errors
    /// Returns backend errors unchanged.
    pub fn origin_count(&self) -> Result<usize, OriginStorageError> {
        let _guard = self.lock_operations()?;
        Ok(self.origin_backend_keys()?.len())
    }

    /// Removes every entry for `origin`. Returns true when a record
    /// existed. Works on corrupt records, so it is the recovery path.
    ///
    /// # Errors
    /// Returns backend errors unchanged.
    pub fn clear_origin(&self, origin: &Origin) -> Result<bool, OriginStorageError> {
        let _guard = self.lock_operations()?;
        let key = backend_key(origin);
        // Check by key listing, not by reading: recovery must work even
        // when the stored document is corrupt or oversized.
        let existed = self.backend.keys()?.iter().any(|stored| stored == &key);
        self.backend.delete(&key)?;
        Ok(existed)
    }

    /// Removes every origin record and returns how many were deleted.
    ///
    /// Unrelated backend keys (preferences, bookmarks, ...) are kept.
    ///
    /// # Errors
    /// Returns backend errors unchanged; deletion order is sorted, so
    /// a partial failure is deterministic.
    pub fn clear_all(&self) -> Result<usize, OriginStorageError> {
        let _guard = self.lock_operations()?;
        let mut removed = 0;
        for key in self.origin_backend_keys()? {
            self.backend.delete(&key)?;
            removed += 1;
        }
        Ok(removed)
    }
}

/// In-memory `sessionStorage`: key/value data isolated per tab and
/// discarded when the tab closes. Never touches disk.
/// Guard alias for the session-tab map lock.
type TabsGuard<'a> = MutexGuard<'a, BTreeMap<TabId, BTreeMap<String, String>>>;

/// Snapshot of registered site-data participants.
type ParticipantSnapshot = Vec<(String, Arc<dyn SiteDataParticipant>)>;

#[derive(Clone, Debug)]
pub struct SessionStorage {
    tabs: Arc<Mutex<BTreeMap<TabId, BTreeMap<String, String>>>>,
    limits: SessionLimits,
}

impl SessionStorage {
    /// Creates empty session storage with [`SessionLimits::default`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(SessionLimits::default())
    }

    /// Creates empty session storage with explicit limits.
    #[must_use]
    pub fn with_limits(limits: SessionLimits) -> Self {
        Self {
            tabs: Arc::new(Mutex::new(BTreeMap::new())),
            limits,
        }
    }

    /// Configured limits.
    #[must_use]
    pub const fn limits(&self) -> SessionLimits {
        self.limits
    }

    fn lock_tabs(&self) -> Result<TabsGuard<'_>, OriginStorageError> {
        self.tabs
            .lock()
            .map_err(|_| OriginStorageError::LockPoisoned)
    }

    /// Reads `key` from `tab`'s session storage.
    ///
    /// # Errors
    /// Returns [`OriginStorageError::LockPoisoned`] after a panic
    /// while the lock was held.
    pub fn get(&self, tab: TabId, key: &str) -> Result<Option<String>, OriginStorageError> {
        let tabs = self.lock_tabs()?;
        Ok(tabs.get(&tab).and_then(|entries| entries.get(key)).cloned())
    }

    /// Stores `value` under `key` for `tab`.
    ///
    /// # Errors
    /// Returns [`OriginStorageError::QuotaExceeded`] when the tab byte
    /// quota or the maximum tab count would be exceeded.
    pub fn set(&self, tab: TabId, key: &str, value: &str) -> Result<(), OriginStorageError> {
        let mut tabs = self.lock_tabs()?;
        let used = tabs.get(&tab).map_or(0, entries_cost);
        let old_cost = tabs
            .get(&tab)
            .and_then(|entries| entries.get(key))
            .map_or(0, |old| entry_cost(key, old));
        let new_cost = entry_cost(key, value);
        let projected = used.saturating_sub(old_cost).saturating_add(new_cost);
        if projected > self.limits.per_tab_bytes {
            return Err(OriginStorageError::QuotaExceeded {
                scope: "session storage tab",
                limit: self.limits.per_tab_bytes,
            });
        }
        if !tabs.contains_key(&tab) && tabs.len() >= self.limits.max_tabs {
            return Err(OriginStorageError::QuotaExceeded {
                scope: "session storage tabs",
                limit: self.limits.max_tabs,
            });
        }
        let _previous = tabs
            .entry(tab)
            .or_default()
            .insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    /// Removes `key` from `tab`. Returns true when it existed.
    ///
    /// # Errors
    /// Returns [`OriginStorageError::LockPoisoned`] after a panic
    /// while the lock was held.
    pub fn remove(&self, tab: TabId, key: &str) -> Result<bool, OriginStorageError> {
        let mut tabs = self.lock_tabs()?;
        let removed = tabs
            .get_mut(&tab)
            .and_then(|entries| entries.remove(key))
            .is_some();
        if tabs.get(&tab).is_some_and(|entries| entries.is_empty()) {
            let _removed = tabs.remove(&tab);
        }
        Ok(removed)
    }

    /// All keys for `tab`, sorted.
    ///
    /// # Errors
    /// Returns [`OriginStorageError::LockPoisoned`] after a panic
    /// while the lock was held.
    pub fn keys(&self, tab: TabId) -> Result<Vec<String>, OriginStorageError> {
        let tabs = self.lock_tabs()?;
        Ok(tabs
            .get(&tab)
            .map(|entries| entries.keys().cloned().collect())
            .unwrap_or_default())
    }

    /// Drops all session data for `tab`. Returns true when the tab had
    /// data. This is the "tab closed" path.
    #[must_use]
    pub fn close_tab(&self, tab: TabId) -> bool {
        match self.tabs.lock() {
            Ok(mut tabs) => tabs.remove(&tab).is_some(),
            Err(_) => false,
        }
    }

    /// Drops data for every tab.
    pub fn clear_all(&self) {
        if let Ok(mut tabs) = self.tabs.lock() {
            tabs.clear();
        }
    }

    /// Number of tabs currently holding data.
    #[must_use]
    pub fn tab_count(&self) -> usize {
        self.tabs.lock().map(|tabs| tabs.len()).unwrap_or(0)
    }

    /// Charged bytes used by `tab`.
    #[must_use]
    pub fn bytes_for_tab(&self, tab: TabId) -> usize {
        self.tabs
            .lock()
            .map(|tabs| tabs.get(&tab).map_or(0, entries_cost))
            .unwrap_or(0)
    }
}

impl Default for SessionStorage {
    fn default() -> Self {
        Self::new()
    }
}

/// Facade over localStorage, sessionStorage, and site-data clearing
/// for one browser profile or private session.
///
/// [`OriginStorage::for_mode`] picks [`FsStorageBackend`] for
/// [`TabMode::Normal`] and [`InMemoryStorage`] for [`TabMode::Private`],
/// so private mode performs no filesystem access at all.
#[derive(Clone)]
pub struct OriginStorage {
    mode: TabMode,
    local: LocalStorage,
    session: SessionStorage,
    participants: Arc<Mutex<BTreeMap<String, Arc<dyn SiteDataParticipant>>>>,
}

impl OriginStorage {
    /// Creates storage for `mode`, rooted at `disk_root` when normal.
    ///
    /// `disk_root` is ignored for [`TabMode::Private`]; no directory
    /// is created or touched in that mode.
    #[must_use]
    pub fn for_mode(mode: TabMode, disk_root: impl Into<PathBuf>, quota: StorageQuota) -> Self {
        let backend: Arc<dyn StorageBackend> = match mode {
            TabMode::Normal => Arc::new(FsStorageBackend::new(disk_root)),
            TabMode::Private => Arc::new(InMemoryStorage::new()),
        };
        Self {
            mode,
            local: LocalStorage::from_shared(backend, quota),
            session: SessionStorage::new(),
            participants: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// Persistent storage for [`TabMode::Normal`].
    #[must_use]
    pub fn persistent(disk_root: impl Into<PathBuf>, quota: StorageQuota) -> Self {
        Self::for_mode(TabMode::Normal, disk_root, quota)
    }

    /// RAM-only storage for [`TabMode::Private`].
    #[must_use]
    pub fn private(quota: StorageQuota) -> Self {
        Self::for_mode(TabMode::Private, PathBuf::new(), quota)
    }

    /// Mode this storage was built for.
    #[must_use]
    pub fn mode(&self) -> TabMode {
        self.mode
    }

    /// Per-origin persistent storage.
    #[must_use]
    pub fn local(&self) -> &LocalStorage {
        &self.local
    }

    /// Per-tab session storage.
    #[must_use]
    pub fn session(&self) -> &SessionStorage {
        &self.session
    }

    /// Drops `tab`'s session data. Returns true when it had data.
    #[must_use]
    pub fn close_tab(&self, tab: TabId) -> bool {
        self.session.close_tab(tab)
    }

    /// Registers an extra store (cookies, cache, ...) for site-data
    /// clearing.
    ///
    /// # Errors
    /// Returns [`OriginStorageError::Participant`] for an invalid or
    /// duplicate name and [`OriginStorageError::QuotaExceeded`] when
    /// [`MAX_SITE_DATA_PARTICIPANTS`] is reached.
    pub fn register_site_data(
        &self,
        name: impl Into<String>,
        participant: Arc<dyn SiteDataParticipant>,
    ) -> Result<(), OriginStorageError> {
        let name = name.into();
        if name.is_empty() || name.len() > 64 {
            return Err(OriginStorageError::Participant(format!(
                "invalid participant name length: {}",
                name.len()
            )));
        }
        if name.chars().any(char::is_control) {
            return Err(OriginStorageError::Participant(
                "participant name contains control characters".to_owned(),
            ));
        }
        let mut participants = self
            .participants
            .lock()
            .map_err(|_| OriginStorageError::LockPoisoned)?;
        if participants.contains_key(&name) {
            return Err(OriginStorageError::Participant(format!(
                "duplicate site-data participant {name:?}"
            )));
        }
        if participants.len() >= MAX_SITE_DATA_PARTICIPANTS {
            return Err(OriginStorageError::QuotaExceeded {
                scope: "site-data participants",
                limit: MAX_SITE_DATA_PARTICIPANTS,
            });
        }
        participants.insert(name, participant);
        Ok(())
    }

    /// Removes a registered site-data participant.
    #[must_use]
    pub fn unregister_site_data(&self, name: &str) -> bool {
        self.participants
            .lock()
            .map(|mut participants| participants.remove(name).is_some())
            .unwrap_or(false)
    }

    fn participant_snapshot(&self) -> Result<ParticipantSnapshot, OriginStorageError> {
        let participants = self
            .participants
            .lock()
            .map_err(|_| OriginStorageError::LockPoisoned)?;
        Ok(participants
            .iter()
            .map(|(name, participant)| (name.clone(), Arc::clone(participant)))
            .collect())
    }

    /// Clears cookies/cache/localStorage for `origin`.
    ///
    /// Order is deterministic: localStorage first, then registered
    /// participants sorted by name. Every participant is attempted;
    /// failures are reported instead of aborting the sweep.
    #[must_use]
    pub fn clear_site_data(&self, origin: &Origin) -> ClearReport {
        let mut report = ClearReport::default();
        match self.local.clear_origin(origin) {
            Ok(_) => report.cleared.push(LOCAL_STORAGE_PARTICIPANT.to_owned()),
            Err(err) => report
                .failures
                .push((LOCAL_STORAGE_PARTICIPANT.to_owned(), err)),
        }
        match self.participant_snapshot() {
            Ok(participants) => {
                for (name, participant) in participants {
                    match participant.clear_origin(origin) {
                        Ok(()) => report.cleared.push(name),
                        Err(err) => report.failures.push((name, err)),
                    }
                }
            }
            Err(err) => report.failures.push(("participants".to_owned(), err)),
        }
        report
    }

    /// Clears cookies/cache/localStorage for every origin.
    ///
    /// Same deterministic order and error collection as
    /// [`Self::clear_site_data`].
    #[must_use]
    pub fn clear_all_site_data(&self) -> ClearReport {
        let mut report = ClearReport::default();
        match self.local.clear_all() {
            Ok(_) => report.cleared.push(LOCAL_STORAGE_PARTICIPANT.to_owned()),
            Err(err) => report
                .failures
                .push((LOCAL_STORAGE_PARTICIPANT.to_owned(), err)),
        }
        match self.participant_snapshot() {
            Ok(participants) => {
                for (name, participant) in participants {
                    match participant.clear_all() {
                        Ok(()) => report.cleared.push(name),
                        Err(err) => report.failures.push((name, err)),
                    }
                }
            }
            Err(err) => report.failures.push(("participants".to_owned(), err)),
        }
        report
    }
}

// ---------------------------------------------------------------------
// SHA-256 (stable across Rust versions, unlike std's DefaultHasher).
// ---------------------------------------------------------------------

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks(64) {
        let mut words = [0u32; 64];
        for (index, word) in chunk.chunks(4).enumerate() {
            words[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..64 {
            let s0 = words[index - 15].rotate_right(7)
                ^ words[index - 15].rotate_right(18)
                ^ (words[index - 15] >> 3);
            let s1 = words[index - 2].rotate_right(17)
                ^ words[index - 2].rotate_right(19)
                ^ (words[index - 2] >> 10);
            words[index] = words[index - 16]
                .wrapping_add(s0)
                .wrapping_add(words[index - 7])
                .wrapping_add(s1);
        }

        let mut a = state[0];
        let mut b = state[1];
        let mut c = state[2];
        let mut d = state[3];
        let mut e = state[4];
        let mut f = state[5];
        let mut g = state[6];
        let mut h = state[7];

        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[index])
                .wrapping_add(words[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    let mut digest = [0u8; 32];
    for (index, word) in state.iter().enumerate() {
        digest[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    digest
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    use browser_core::{Origin, TabId, TabMode};

    use super::{
        backend_key, encode_origin_entries, entry_cost, hex_encode, origin_storage_key, sha256,
        LocalStorage, OriginStorage, OriginStorageError, SessionLimits, SessionStorage,
        SiteDataParticipant, StorageQuota, MAX_SITE_DATA_PARTICIPANTS, ORIGIN_LABEL_MAX_CHARS,
    };
    use crate::fs_backend::FsStorageBackend;
    use crate::{InMemoryStorage, StorageBackend};

    fn tempdir() -> Option<tempfile::TempDir> {
        tempfile::tempdir().ok()
    }

    fn origin(scheme: &str, host: &str, port: u16) -> Origin {
        Origin {
            scheme: scheme.to_owned(),
            host: host.to_owned(),
            port,
        }
    }

    fn example() -> Origin {
        origin("https", "example.com", 443)
    }

    fn dir_entries(path: &std::path::Path) -> Vec<String> {
        match std::fs::read_dir(path) {
            Ok(entries) => {
                let mut names: Vec<String> = entries
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect();
                names.sort();
                names
            }
            Err(_) => Vec::new(),
        }
    }

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            hex_encode(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_encode(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex_encode(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(hex_encode(&[0x00, 0xab, 0xff]), "00abff");
    }

    #[test]
    fn origin_keys_are_path_safe_and_distinct() {
        let long_host = "a".repeat(10_000);
        let origins = [
            origin("https", "../", 443),
            origin("https", "../../etc/passwd", 443),
            origin("https", "..\\..\\windows", 443),
            origin("https", "例え.テスト", 443),
            origin("https", "exa\u{202e}mple.com", 443),
            origin("https", &long_host, 443),
            origin("file", "", 0),
            origin("https", "example.com", 443),
            origin("https", "example.com", 8443),
            origin("http", "example.com", 443),
        ];
        let mut seen = BTreeSet::new();
        for candidate in &origins {
            let key = origin_storage_key(candidate);
            assert!(!key.is_empty());
            assert!(key.len() <= ORIGIN_LABEL_MAX_CHARS + 1 + 64);
            assert!(key
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-'));
            assert!(!key.contains(".."));
            assert!(!key.contains('/'));
            assert!(!key.contains('\\'));
            if !candidate.host.is_empty() {
                assert!(!key.contains(candidate.host.as_str()));
            }
            assert!(seen.insert(key), "origin key collision for {candidate}");
        }
    }

    #[test]
    fn hostile_origins_stay_inside_storage_root() {
        let Some(dir) = tempdir() else {
            return;
        };
        let root = dir.path().join("storage");
        let storage = LocalStorage::new(FsStorageBackend::new(root.as_path()));
        let long_host = "x".repeat(5_000);
        let origins = [
            origin("https", "../", 443),
            origin("https", "../../escape", 443),
            origin("https", "/absolute/path", 443),
            origin("https", "例え.テスト", 443),
            origin("https", &long_host, 443),
        ];
        for (index, candidate) in origins.iter().enumerate() {
            assert!(storage.set(candidate, "../../item", "value").is_ok());
            assert_eq!(
                storage
                    .get(candidate, "../../item")
                    .ok()
                    .flatten()
                    .as_deref(),
                Some("value")
            );
            // Item keys are JSON content, never path components.
            assert!(storage
                .set(candidate, &format!("../key-{index}\0"), "v")
                .is_ok());
        }

        let names = dir_entries(&root);
        assert_eq!(names.len(), origins.len());
        for name in &names {
            assert!(!name.contains(".."));
            assert!(!name.contains('/'));
            assert!(!name.contains('\\'));
        }
        assert_eq!(dir_entries(dir.path()), vec!["storage".to_owned()]);
    }

    #[test]
    fn same_host_different_ports_are_isolated() {
        let storage = LocalStorage::new(InMemoryStorage::new());
        let https = origin("https", "example.com", 443);
        let alt = origin("https", "example.com", 8443);
        assert!(storage.set(&https, "k", "a").is_ok());
        assert!(storage.set(&alt, "k", "b").is_ok());
        assert_eq!(
            storage.get(&https, "k").ok().flatten().as_deref(),
            Some("a")
        );
        assert_eq!(storage.get(&alt, "k").ok().flatten().as_deref(), Some("b"));
        assert!(storage.clear_origin(&https).ok().unwrap_or(false));
        assert_eq!(storage.get(&https, "k").ok().flatten(), None);
        assert_eq!(storage.get(&alt, "k").ok().flatten().as_deref(), Some("b"));
    }

    #[test]
    fn local_storage_persists_across_instances() {
        let Some(dir) = tempdir() else {
            return;
        };
        let target = example();
        {
            let storage = LocalStorage::new(FsStorageBackend::new(dir.path()));
            assert!(storage.set(&target, "theme", "dark").is_ok());
            assert!(storage.set(&target, "lang", "pt-BR").is_ok());
        }
        let reopened = LocalStorage::new(FsStorageBackend::new(dir.path()));
        assert_eq!(
            reopened.get(&target, "theme").ok().flatten().as_deref(),
            Some("dark")
        );
        assert_eq!(
            reopened.keys(&target).ok(),
            Some(vec!["lang".to_owned(), "theme".to_owned()])
        );
        assert_eq!(reopened.origin_count().ok(), Some(1));
        let per_origin = reopened.origin_bytes(&target).ok().unwrap_or(0);
        assert_eq!(reopened.total_bytes().ok(), Some(per_origin));
        assert_eq!(
            reopened
                .get(&origin("https", "other.example", 443), "theme")
                .ok()
                .flatten(),
            None
        );
    }

    #[test]
    fn stale_temp_file_is_ignored() {
        let Some(dir) = tempdir() else {
            return;
        };
        let target = example();
        let storage = LocalStorage::new(FsStorageBackend::new(dir.path()));
        assert!(storage.set(&target, "k", "committed").is_ok());
        let key = backend_key(&target);
        let stale = dir.path().join(format!("{key}.tmp-999999-1"));
        assert!(std::fs::write(&stale, b"{\"partial\":").is_ok());

        let reopened = LocalStorage::new(FsStorageBackend::new(dir.path()));
        assert_eq!(
            reopened.get(&target, "k").ok().flatten().as_deref(),
            Some("committed")
        );
        assert_eq!(reopened.clear_all().ok(), Some(1));
        assert!(stale.exists(), "temp file is reclaimed separately");
    }

    #[test]
    fn corrupt_document_reported_and_recoverable() {
        let backend = InMemoryStorage::new();
        let storage = LocalStorage::new(backend.clone());
        let target = example();
        let key = backend_key(&target);
        assert!(StorageBackend::put(&backend, &key, b"{\"partial\":").is_ok());
        assert!(matches!(
            storage.get(&target, "k"),
            Err(OriginStorageError::Corrupt(_))
        ));
        assert!(matches!(
            storage.set(&target, "k", "v"),
            Err(OriginStorageError::Corrupt(_))
        ));
        // Clearing is the recovery path: it does not parse the record.
        assert_eq!(storage.clear_origin(&target).ok(), Some(true));
        assert!(storage.set(&target, "k", "v").is_ok());
        assert_eq!(
            storage.get(&target, "k").ok().flatten().as_deref(),
            Some("v")
        );
    }

    #[test]
    fn origin_mismatch_rejected() {
        let backend = InMemoryStorage::new();
        let storage = LocalStorage::new(backend.clone());
        let victim = example();
        let attacker = origin("https", "evil.example", 443);
        let mut entries = std::collections::BTreeMap::new();
        entries.insert("k".to_owned(), "v".to_owned());
        let Ok(bytes) = encode_origin_entries(&attacker, &entries) else {
            return;
        };
        assert!(StorageBackend::put(&backend, &backend_key(&victim), &bytes).is_ok());
        assert!(matches!(
            storage.get(&victim, "k"),
            Err(OriginStorageError::Corrupt(_))
        ));
    }

    #[test]
    fn per_origin_quota_enforced() {
        let storage = LocalStorage::with_quota(
            InMemoryStorage::new(),
            StorageQuota {
                per_origin_bytes: 100,
                global_bytes: 10_000,
            },
        );
        let target = example();
        let sixty = "a".repeat(60);
        assert_eq!(entry_cost("a", &sixty), 93);
        assert!(storage.set(&target, "a", &sixty).is_ok());
        // 93 + 34 would exceed the 100 byte origin budget.
        assert!(matches!(
            storage.set(&target, "b", "y"),
            Err(OriginStorageError::QuotaExceeded {
                scope: "origin storage",
                ..
            })
        ));
        // Rejected write leaves the previous value untouched.
        assert_eq!(
            storage.get(&target, "a").ok().flatten().map(|v| v.len()),
            Some(60)
        );
        // Another origin has its own budget.
        assert!(storage
            .set(&origin("https", "other.example", 443), "a", &sixty)
            .is_ok());
        // Removing frees the budget.
        assert_eq!(storage.remove(&target, "a").ok(), Some(true));
        assert!(storage.set(&target, "b", "y").is_ok());
    }

    #[test]
    fn global_quota_enforced_and_scoped() {
        let backend = InMemoryStorage::new();
        // Unrelated browser data must not count against the global quota.
        assert!(StorageBackend::put(&backend, "preferences", &[0u8; 10_000]).is_ok());
        let storage = LocalStorage::with_quota(
            backend,
            StorageQuota {
                per_origin_bytes: 1_000,
                global_bytes: 200,
            },
        );
        let first = origin("https", "a.example", 443);
        let second = origin("https", "b.example", 443);
        let third = origin("https", "c.example", 443);
        let fifty = "a".repeat(50);
        assert!(storage.set(&first, "k", &fifty).is_ok());
        assert!(storage.set(&second, "k", &fifty).is_ok());
        assert!(matches!(
            storage.set(&third, "k", &fifty),
            Err(OriginStorageError::QuotaExceeded {
                scope: "global storage",
                ..
            })
        ));
        // Shrinking an existing entry frees global budget.
        let forty = "a".repeat(40);
        assert!(storage.set(&first, "k", &forty).is_ok());
        assert!(storage.set(&third, "k", "v").is_ok());
    }

    #[test]
    fn clear_all_keeps_unrelated_backend_data() {
        let backend = InMemoryStorage::new();
        assert!(StorageBackend::put(&backend, "preferences", b"keep").is_ok());
        let storage = LocalStorage::new(backend.clone());
        assert!(storage.set(&example(), "k", "v").is_ok());
        assert!(storage
            .set(&origin("https", "other.example", 443), "k", "v")
            .is_ok());
        assert_eq!(storage.clear_all().ok(), Some(2));
        assert_eq!(
            StorageBackend::get(&backend, "preferences").ok().flatten(),
            Some(b"keep".to_vec())
        );
        assert_eq!(storage.origin_count().ok(), Some(0));
    }

    #[test]
    fn concurrent_sets_are_serialized() {
        let storage = LocalStorage::new(InMemoryStorage::new());
        let target = example();
        let handles: Vec<_> = (0..4)
            .map(|thread| {
                let storage = storage.clone();
                let target = target.clone();
                std::thread::spawn(move || {
                    for index in 0..10 {
                        assert!(storage
                            .set(&target, &format!("k-{thread}-{index}"), "v")
                            .is_ok());
                    }
                })
            })
            .collect();
        for handle in handles {
            assert!(handle.join().is_ok());
        }
        assert_eq!(storage.keys(&target).ok().map(|keys| keys.len()), Some(40));
    }

    #[test]
    fn session_storage_is_per_tab_and_discarded_on_close() {
        let session = SessionStorage::new();
        let first = TabId::new(1);
        let second = TabId::new(2);
        assert!(session.set(first, "k", "a").is_ok());
        assert!(session.set(second, "k", "b").is_ok());
        assert_eq!(session.get(first, "k").ok().flatten().as_deref(), Some("a"));
        assert_eq!(
            session.get(second, "k").ok().flatten().as_deref(),
            Some("b")
        );
        assert_eq!(session.keys(first).ok(), Some(vec!["k".to_owned()]));
        assert!(session.close_tab(first));
        assert_eq!(session.get(first, "k").ok().flatten(), None);
        assert_eq!(
            session.get(second, "k").ok().flatten().as_deref(),
            Some("b")
        );
        assert!(!session.close_tab(first));
        assert_eq!(session.tab_count(), 1);
        session.clear_all();
        assert_eq!(session.tab_count(), 0);
    }

    #[test]
    fn session_storage_limits() {
        let session = SessionStorage::with_limits(SessionLimits {
            per_tab_bytes: 40,
            max_tabs: 2,
        });
        let first = TabId::new(1);
        // "k" + "v" + overhead = 34 bytes.
        assert!(session.set(first, "k", "v").is_ok());
        assert!(matches!(
            session.set(first, "k2", "v"),
            Err(OriginStorageError::QuotaExceeded {
                scope: "session storage tab",
                ..
            })
        ));
        assert!(session.set(TabId::new(2), "k", "v").is_ok());
        assert!(matches!(
            session.set(TabId::new(3), "k", "v"),
            Err(OriginStorageError::QuotaExceeded {
                scope: "session storage tabs",
                ..
            })
        ));
        assert_eq!(session.bytes_for_tab(first), 34);
        // Removing the last key also drops the tab.
        assert_eq!(session.remove(first, "k").ok(), Some(true));
        assert_eq!(session.tab_count(), 1);
        assert!(session.set(TabId::new(3), "k", "v").is_ok());
    }

    struct RecordingParticipant {
        name: &'static str,
        log: Arc<Mutex<Vec<String>>>,
        fail: bool,
    }

    impl SiteDataParticipant for RecordingParticipant {
        fn clear_origin(&self, origin: &Origin) -> Result<(), OriginStorageError> {
            if let Ok(mut log) = self.log.lock() {
                log.push(format!("{}:{}", self.name, origin.key()));
            }
            if self.fail {
                Err(OriginStorageError::Corrupt(format!("{} failed", self.name)))
            } else {
                Ok(())
            }
        }

        fn clear_all(&self) -> Result<(), OriginStorageError> {
            if let Ok(mut log) = self.log.lock() {
                log.push(format!("{}:all", self.name));
            }
            if self.fail {
                Err(OriginStorageError::Corrupt(format!("{} failed", self.name)))
            } else {
                Ok(())
            }
        }
    }

    struct NoopParticipant;

    impl SiteDataParticipant for NoopParticipant {
        fn clear_origin(&self, _origin: &Origin) -> Result<(), OriginStorageError> {
            Ok(())
        }

        fn clear_all(&self) -> Result<(), OriginStorageError> {
            Ok(())
        }
    }

    #[test]
    fn site_data_clearing_is_deterministic_and_reports_failures() {
        let Some(dir) = tempdir() else {
            return;
        };
        let storage = OriginStorage::persistent(dir.path(), StorageQuota::default());
        let target = example();
        assert!(storage.local().set(&target, "k", "v").is_ok());
        let log = Arc::new(Mutex::new(Vec::new()));
        assert!(storage
            .register_site_data(
                "cookies",
                Arc::new(RecordingParticipant {
                    name: "cookies",
                    log: Arc::clone(&log),
                    fail: false,
                })
            )
            .is_ok());
        assert!(storage
            .register_site_data(
                "cache",
                Arc::new(RecordingParticipant {
                    name: "cache",
                    log: Arc::clone(&log),
                    fail: true,
                })
            )
            .is_ok());

        let report = storage.clear_site_data(&target);
        assert!(!report.is_ok());
        assert_eq!(
            report.cleared,
            vec!["local-storage".to_owned(), "cookies".to_owned()]
        );
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.failures[0].0, "cache");
        // Sorted participant order, every participant attempted.
        let recorded = log.lock().map(|mut log| log.drain(..).collect::<Vec<_>>());
        assert_eq!(
            recorded.ok(),
            Some(vec![
                format!("cache:{}", target.key()),
                format!("cookies:{}", target.key())
            ])
        );
        assert_eq!(storage.local().get(&target, "k").ok().flatten(), None);

        assert!(storage.local().set(&target, "k", "v").is_ok());
        let report = storage.clear_all_site_data();
        assert_eq!(
            report.cleared,
            vec!["local-storage".to_owned(), "cookies".to_owned()]
        );
        assert_eq!(report.failures.len(), 1);
        let recorded = log.lock().map(|mut log| log.drain(..).collect::<Vec<_>>());
        assert_eq!(
            recorded.ok(),
            Some(vec!["cache:all".to_owned(), "cookies:all".to_owned()])
        );
        assert!(storage.unregister_site_data("cache"));
        assert!(!storage.unregister_site_data("cache"));
    }

    #[test]
    fn site_data_registration_bounded() {
        let storage = OriginStorage::private(StorageQuota::default());
        for index in 0..MAX_SITE_DATA_PARTICIPANTS {
            assert!(storage
                .register_site_data(format!("participant-{index}"), Arc::new(NoopParticipant))
                .is_ok());
        }
        assert!(matches!(
            storage.register_site_data("overflow", Arc::new(NoopParticipant)),
            Err(OriginStorageError::QuotaExceeded {
                scope: "site-data participants",
                ..
            })
        ));
        assert!(matches!(
            storage.register_site_data("participant-0", Arc::new(NoopParticipant)),
            Err(OriginStorageError::Participant(_))
        ));
        assert!(matches!(
            storage.register_site_data("", Arc::new(NoopParticipant)),
            Err(OriginStorageError::Participant(_))
        ));
    }

    #[test]
    fn private_mode_storage_never_touches_disk() {
        let Some(dir) = tempdir() else {
            return;
        };
        let storage =
            OriginStorage::for_mode(TabMode::Private, dir.path(), StorageQuota::default());
        assert_eq!(storage.mode(), TabMode::Private);
        let target = example();
        assert!(storage.local().set(&target, "k", "v").is_ok());
        assert_eq!(
            storage.local().get(&target, "k").ok().flatten().as_deref(),
            Some("v")
        );
        let tab = TabId::new(3);
        assert!(storage.session().set(tab, "s", "v").is_ok());
        assert!(storage.close_tab(tab));
        assert_eq!(dir_entries(dir.path()), Vec::<String>::new());
    }

    #[test]
    fn normal_mode_writes_disk_and_reloads() {
        let Some(dir) = tempdir() else {
            return;
        };
        let target = example();
        {
            let storage =
                OriginStorage::for_mode(TabMode::Normal, dir.path(), StorageQuota::default());
            assert_eq!(storage.mode(), TabMode::Normal);
            assert!(storage.local().set(&target, "k", "v").is_ok());
            assert!(!dir_entries(dir.path()).is_empty());
        }
        let storage = OriginStorage::for_mode(TabMode::Normal, dir.path(), StorageQuota::default());
        assert_eq!(
            storage.local().get(&target, "k").ok().flatten().as_deref(),
            Some("v")
        );
    }
}
