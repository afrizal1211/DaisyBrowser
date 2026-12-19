//! Versioned persistent storage for bookmarks, history and preferences.
//!
//! On-disk layout: every value is a [`SchemaEnvelope`] header followed
//! by a versioned payload. Payload DTOs are prefixed `Stored*` so the
//! persisted schema stays stable even when core domain types evolve.
//! All untrusted preference values pass through
//! [`StorageConfig::sanitize_preferences`] before use.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use browser_core::{Bookmark, HistoryEntry, StorageStore, UiPreferences, Url};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Current on-disk schema version. Bump only with a migration path.
pub const CURRENT_SCHEMA_VERSION: u32 = 1;

/// Storage key for the schema marker record.
pub const KEY_SCHEMA: &str = "schema";
/// Storage key for serialized [`UiPreferences`] (as [`StoredPreferences`]).
pub const KEY_PREFERENCES: &str = "preferences";
/// Storage key for serialized bookmarks.
pub const KEY_BOOKMARKS: &str = "bookmarks";
/// Storage key for serialized history entries.
pub const KEY_HISTORY: &str = "history";
/// Storage key for the previous session's open URLs.
pub const KEY_SESSION: &str = "session";

/// Container-partitioned localStorage and site preferences (Phase 12).
pub mod container_store;
/// Disk backend with atomic writes (Fase 1).
pub mod fs_backend;
/// Typed JSON store over a [`StorageBackend`] (Fase 1).
pub mod json_store;
/// Per-origin web storage with private-mode isolation (Phase 9).
pub mod origin_store;
/// Filesystem component sanitizer (Phase 12).
pub mod path_safety;
/// Encrypted offline sync bundle (Phase 12).
pub mod sync_bundle;
/// UserCSS/userscript local registry (Phase 12).
pub mod user_assets;

pub use fs_backend::{FsStorageBackend, DEFAULT_MAX_FILE_BYTES};
pub use json_store::JsonStore;
pub use origin_store::{
    LocalStorage, OriginStorage, OriginStorageError, SessionStorage, StorageQuota,
};

/// Errors reported by the storage layer.
#[derive(Debug, Error)]
pub enum StorageError {
    #[error("storage backend failed: {0}")]
    Backend(String),
    #[error("stored data is corrupt: {0}")]
    Corrupt(String),
    #[error("unsupported schema version {found}, current is {current}")]
    UnsupportedVersion {
        /// Version found on disk.
        found: u32,
        /// Version this build writes/reads natively.
        current: u32,
    },
    #[error("stored value invalid: {0}")]
    InvalidValue(String),
}

/// Storage policy: retention caps and sanitization rules.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StorageConfig {
    /// Maximum retained history entries (oldest dropped first).
    pub max_history_entries: usize,
    /// Maximum retained bookmarks.
    pub max_bookmarks: usize,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            max_history_entries: 10_000,
            max_bookmarks: 5_000,
        }
    }
}

impl StorageConfig {
    /// Clamps `value` into `min..=max`; non-finite values and values
    /// outside the range fall back to `fallback` when `fallback` itself
    /// is inside the range, otherwise to the nearest bound.
    #[must_use]
    pub fn sanitize_f32(value: f32, min: f32, max: f32, fallback: f32) -> f32 {
        // `f32::clamp` panics on inverted or NaN bounds; never trust them.
        if !min.is_finite() || !max.is_finite() || min > max {
            return if fallback.is_finite() { fallback } else { 0.0 };
        }
        if !value.is_finite() {
            return fallback.clamp(min, max);
        }
        value.clamp(min, max)
    }

    /// Repairs a preferences value loaded from untrusted storage:
    /// clamps `glass_opacity` to 0.0..=1.0 and `font_scale_percent`
    /// to 50..=300, substituting defaults for non-finite/zero values.
    pub fn sanitize_preferences(&self, prefs: &mut UiPreferences) {
        let defaults = UiPreferences::default();
        prefs.glass_opacity =
            Self::sanitize_f32(prefs.glass_opacity, 0.0, 1.0, defaults.glass_opacity);
        if !(50..=300).contains(&prefs.font_scale_percent) {
            prefs.font_scale_percent = if prefs.font_scale_percent == 0 {
                defaults.font_scale_percent
            } else if prefs.font_scale_percent < 50 {
                50
            } else {
                300
            };
        }
        prefs.default_font_family = prefs.default_font_family.trim().chars().take(256).collect();
        if prefs.default_font_family.is_empty() {
            prefs.default_font_family = defaults.default_font_family;
        }
        let template = prefs.search_engine_template.trim();
        let parsed_template = Url::parse(&template.replace("{query}", "test")).ok();
        let template_ok = template.len() <= 2048
            && template.contains("{query}")
            && parsed_template
                .as_ref()
                .is_some_and(|url| matches!(url.scheme(), "http" | "https"));
        if !template_ok {
            prefs.search_engine_template = defaults.search_engine_template;
        }
        prefs.download_dir = prefs
            .download_dir
            .chars()
            .filter(|c| *c != '\0')
            .take(4096)
            .collect();
        prefs.keybindings = prefs
            .keybindings
            .iter()
            .filter(|(action, key)| {
                !action.is_empty() && !key.is_empty() && action.len() <= 128 && key.len() <= 128
            })
            .take(256)
            .map(|(action, key)| (action.clone(), key.clone()))
            .collect();
        prefs.hibernation_idle_secs = if prefs.hibernation_idle_secs == 0 {
            defaults.hibernation_idle_secs
        } else {
            prefs.hibernation_idle_secs.min(86_400)
        };
    }
}

/// Free-function form of [`StorageConfig::sanitize_f32`].
#[must_use]
pub fn sanitize_f32(value: f32, min: f32, max: f32, fallback: f32) -> f32 {
    StorageConfig::sanitize_f32(value, min, max, fallback)
}

/// Versioned storage envelope header.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaEnvelope {
    /// Schema version of `payload`.
    pub schema_version: u32,
    /// Logical record kind (e.g. `"preferences"`, `"bookmarks"`).
    pub kind: String,
    /// Versioned payload bytes (DTO serialized by the caller layer).
    pub payload: Vec<u8>,
}

impl SchemaEnvelope {
    /// Creates an envelope stamped with [`CURRENT_SCHEMA_VERSION`].
    #[must_use]
    pub fn new(kind: impl Into<String>, payload: Vec<u8>) -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            kind: kind.into(),
            payload,
        }
    }

    /// Rejects envelopes from newer schemas this build cannot read.
    ///
    /// # Errors
    /// Returns [`StorageError::UnsupportedVersion`] when
    /// `schema_version > CURRENT_SCHEMA_VERSION`.
    pub fn check_supported(&self) -> Result<(), StorageError> {
        if self.schema_version > CURRENT_SCHEMA_VERSION {
            return Err(StorageError::UnsupportedVersion {
                found: self.schema_version,
                current: CURRENT_SCHEMA_VERSION,
            });
        }
        Ok(())
    }
}

/// Persisted bookmark DTO (URL as string).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StoredBookmark {
    /// Bookmark title.
    pub title: String,
    /// Bookmarked URL text.
    pub url: String,
    /// Creation time, Unix epoch milliseconds.
    pub created_at_unix_ms: i64,
    /// Tags.
    pub tags: Vec<String>,
}

impl From<&Bookmark> for StoredBookmark {
    fn from(bookmark: &Bookmark) -> Self {
        Self {
            title: bookmark.title.clone(),
            url: bookmark.url.to_string(),
            created_at_unix_ms: bookmark.created_at_unix_ms,
            tags: bookmark.tags.clone(),
        }
    }
}

impl StoredBookmark {
    /// Converts back to a domain bookmark, re-attaching `id`.
    ///
    /// # Errors
    /// Returns [`StorageError::InvalidValue`] for unparsable URLs.
    pub fn into_bookmark(self, id: browser_core::ResourceId) -> Result<Bookmark, StorageError> {
        let url = Url::parse(&self.url)
            .map_err(|err| StorageError::InvalidValue(format!("bookmark URL: {err}")))?;
        Ok(Bookmark {
            id,
            title: self.title,
            url,
            created_at_unix_ms: self.created_at_unix_ms,
            tags: self.tags,
        })
    }
}

/// Persisted history-entry DTO (URL as string).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StoredHistoryEntry {
    /// Visited URL text.
    pub url: String,
    /// Page title at visit time.
    pub title: String,
    /// Visit time, Unix epoch milliseconds.
    pub visited_at_unix_ms: i64,
}

impl From<&HistoryEntry> for StoredHistoryEntry {
    fn from(entry: &HistoryEntry) -> Self {
        Self {
            url: entry.url.to_string(),
            title: entry.title.clone(),
            visited_at_unix_ms: entry.visited_at_unix_ms,
        }
    }
}

impl StoredHistoryEntry {
    /// Converts back to a domain history entry.
    ///
    /// # Errors
    /// Returns [`StorageError::InvalidValue`] for unparsable URLs.
    pub fn into_history_entry(self) -> Result<HistoryEntry, StorageError> {
        let url = Url::parse(&self.url)
            .map_err(|err| StorageError::InvalidValue(format!("history URL: {err}")))?;
        Ok(HistoryEntry {
            url,
            title: self.title,
            visited_at_unix_ms: self.visited_at_unix_ms,
            tab: None,
        })
    }
}

/// Persisted preferences DTO.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredPreferences {
    /// Prefer the dark chrome theme.
    pub dark_theme: bool,
    /// Glass opacity (sanitized on load).
    pub glass_opacity: f32,
    /// Disable transparency effects.
    pub reduce_transparency: bool,
    /// UI font scale percent (sanitized on load).
    pub font_scale_percent: u16,
    /// Restore previous session at startup.
    #[serde(default)]
    pub restore_session: bool,
    /// Prefer the discrete GPU adapter.
    #[serde(default)]
    pub high_perf_gpu: bool,
    /// Default UI/page font family.
    #[serde(default)]
    pub default_font_family: String,
    /// Search URL template.
    #[serde(default)]
    pub search_engine_template: String,
    /// Download directory.
    #[serde(default)]
    pub download_dir: String,
    /// Tracker blocker enabled.
    #[serde(default = "default_blocker_enabled")]
    pub blocker_enabled: bool,
    /// Custom keybinding overrides.
    #[serde(default)]
    pub keybindings: std::collections::BTreeMap<String, String>,
    /// Show the vertical tab rail.
    #[serde(default)]
    pub vertical_tabs: bool,
    /// Enable split view.
    #[serde(default)]
    pub split_view_enabled: bool,
    /// Adapt glass text scrim to the background.
    #[serde(default = "default_auto_contrast_scrim")]
    pub auto_contrast_scrim: bool,
    /// Idle seconds before hibernation.
    #[serde(default = "default_hibernation_idle_secs")]
    pub hibernation_idle_secs: u64,
}

const fn default_blocker_enabled() -> bool {
    true
}

const fn default_auto_contrast_scrim() -> bool {
    true
}

const fn default_hibernation_idle_secs() -> u64 {
    900
}

impl From<UiPreferences> for StoredPreferences {
    fn from(prefs: UiPreferences) -> Self {
        Self {
            dark_theme: prefs.dark_theme,
            glass_opacity: prefs.glass_opacity,
            reduce_transparency: prefs.reduce_transparency,
            font_scale_percent: prefs.font_scale_percent,
            restore_session: prefs.restore_session,
            high_perf_gpu: prefs.high_perf_gpu,
            default_font_family: prefs.default_font_family,
            search_engine_template: prefs.search_engine_template,
            download_dir: prefs.download_dir,
            blocker_enabled: prefs.blocker_enabled,
            keybindings: prefs.keybindings,
            vertical_tabs: prefs.vertical_tabs,
            split_view_enabled: prefs.split_view_enabled,
            auto_contrast_scrim: prefs.auto_contrast_scrim,
            hibernation_idle_secs: prefs.hibernation_idle_secs,
        }
    }
}

impl From<StoredPreferences> for UiPreferences {
    fn from(stored: StoredPreferences) -> Self {
        Self {
            dark_theme: stored.dark_theme,
            glass_opacity: stored.glass_opacity,
            reduce_transparency: stored.reduce_transparency,
            font_scale_percent: stored.font_scale_percent,
            restore_session: stored.restore_session,
            high_perf_gpu: stored.high_perf_gpu,
            default_font_family: stored.default_font_family,
            search_engine_template: stored.search_engine_template,
            download_dir: stored.download_dir,
            blocker_enabled: stored.blocker_enabled,
            keybindings: stored.keybindings,
            vertical_tabs: stored.vertical_tabs,
            split_view_enabled: stored.split_view_enabled,
            auto_contrast_scrim: stored.auto_contrast_scrim,
            hibernation_idle_secs: stored.hibernation_idle_secs,
        }
    }
}

/// One persisted tab group (plain data; the UI maps ids/colors).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StoredTabGroup {
    /// Persisted group id (unique within the session payload).
    #[serde(default)]
    pub id: u64,
    /// Display name.
    #[serde(default)]
    pub name: String,
    /// Color token name (`GroupColor::as_str` vocabulary).
    #[serde(default)]
    pub color: String,
    /// Collapsed state.
    #[serde(default)]
    pub collapsed: bool,
}

/// Persisted session DTO: URLs open at shutdown, in tab order.
///
/// Group fields are additive `#[serde(default)]` fields: v1
/// payloads written before groups existed load with empty group
/// state, and the schema version stays 1 (no bump needed).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StoredSession {
    /// Open tab URLs in order.
    pub open_urls: Vec<String>,
    /// Index of the active tab (clamped to range on restore).
    pub active_index: usize,
    /// Groups that have at least one persisted member.
    #[serde(default)]
    pub tab_groups: Vec<StoredTabGroup>,
    /// Group id per `open_urls` entry (`None` = ungrouped).
    /// Private tabs never appear here: persist filters them
    /// before membership is recorded.
    #[serde(default)]
    pub tab_group_ids: Vec<Option<u64>>,
}

/// Pluggable storage backend. Object-safe.
pub trait StorageBackend: Send + Sync {
    /// Reads raw bytes for `key`.
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError>;

    /// Writes raw bytes for `key`, replacing any existing value.
    fn put(&self, key: &str, value: &[u8]) -> Result<(), StorageError>;

    /// Removes `key`; missing keys are not an error.
    fn delete(&self, key: &str) -> Result<(), StorageError>;

    /// Lists stored keys.
    fn keys(&self) -> Result<Vec<String>, StorageError>;
}

/// In-memory backend (tests, ephemeral profiles). Also implements
/// [`browser_core::StorageStore`] so it can back core-level consumers.
#[derive(Clone, Debug, Default)]
pub struct InMemoryStorage {
    data: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
}

impl InMemoryStorage {
    /// Creates an empty in-memory store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl StorageBackend for InMemoryStorage {
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        let data = self
            .data
            .lock()
            .map_err(|_| StorageError::Backend("lock poisoned".to_owned()))?;
        Ok(data.get(key).cloned())
    }

    fn put(&self, key: &str, value: &[u8]) -> Result<(), StorageError> {
        let mut data = self
            .data
            .lock()
            .map_err(|_| StorageError::Backend("lock poisoned".to_owned()))?;
        data.insert(key.to_owned(), value.to_vec());
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<(), StorageError> {
        let mut data = self
            .data
            .lock()
            .map_err(|_| StorageError::Backend("lock poisoned".to_owned()))?;
        data.remove(key);
        Ok(())
    }

    fn keys(&self) -> Result<Vec<String>, StorageError> {
        let data = self
            .data
            .lock()
            .map_err(|_| StorageError::Backend("lock poisoned".to_owned()))?;
        Ok(data.keys().cloned().collect())
    }
}

impl StorageStore for InMemoryStorage {
    fn get(&self, key: &str) -> browser_core::CoreResult<Option<Vec<u8>>> {
        StorageBackend::get(self, key)
            .map_err(|err| browser_core::CoreError::Storage(format!("{err}")))
    }

    fn put(&self, key: &str, value: &[u8]) -> browser_core::CoreResult<()> {
        StorageBackend::put(self, key, value)
            .map_err(|err| browser_core::CoreError::Storage(format!("{err}")))
    }

    fn delete(&self, key: &str) -> browser_core::CoreResult<()> {
        StorageBackend::delete(self, key)
            .map_err(|err| browser_core::CoreError::Storage(format!("{err}")))
    }

    fn keys(&self) -> browser_core::CoreResult<Vec<String>> {
        StorageBackend::keys(self).map_err(|err| browser_core::CoreError::Storage(format!("{err}")))
    }
}

/// Test doubles.
///
/// Available under `cfg(test)` or the `test-support` feature.
#[cfg(any(test, feature = "test-support"))]
pub mod mock {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::{InMemoryStorage, StorageBackend, StorageError};

    /// Mock backend: the in-memory store under a test-friendly name.
    pub type MockStorage = InMemoryStorage;

    /// In-memory backend (via [`InMemoryStorage`]) with one-shot write
    /// fault injection for error-path tests.
    #[derive(Debug, Default)]
    pub struct MockStorageBackend {
        inner: InMemoryStorage,
        fail_next: AtomicBool,
    }

    impl MockStorageBackend {
        /// Creates an empty mock backend.
        #[must_use]
        pub fn new() -> Self {
            Self::default()
        }

        /// Makes the next write (`put`/`delete`) fail once with
        /// [`StorageError::Backend`]; subsequent writes delegate again.
        pub fn fail_next_write(&self) {
            self.fail_next.store(true, Ordering::SeqCst);
        }

        fn take_failure(&self) -> bool {
            self.fail_next.swap(false, Ordering::SeqCst)
        }
    }

    impl StorageBackend for MockStorageBackend {
        fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
            self.inner.get(key)
        }

        fn put(&self, key: &str, value: &[u8]) -> Result<(), StorageError> {
            if self.take_failure() {
                return Err(StorageError::Backend("injected write failure".to_owned()));
            }
            self.inner.put(key, value)
        }

        fn delete(&self, key: &str) -> Result<(), StorageError> {
            if self.take_failure() {
                return Err(StorageError::Backend("injected write failure".to_owned()));
            }
            self.inner.delete(key)
        }

        fn keys(&self) -> Result<Vec<String>, StorageError> {
            self.inner.keys()
        }
    }

    /// Creates a mock storage pre-seeded with the schema marker key.
    #[must_use]
    pub fn seeded_storage() -> MockStorage {
        let storage = MockStorage::new();
        if let Ok(()) = storage.put(
            super::KEY_SCHEMA,
            &super::CURRENT_SCHEMA_VERSION.to_le_bytes(),
        ) {
            // Seeded marker stored.
        }
        storage
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_preferences_and_floats() {
        let config = StorageConfig::default();
        let mut prefs = UiPreferences {
            glass_opacity: f32::NAN,
            font_scale_percent: 0,
            ..UiPreferences::default()
        };
        config.sanitize_preferences(&mut prefs);
        assert!((prefs.glass_opacity - 0.85).abs() < 0.001);
        assert_eq!(prefs.font_scale_percent, 100);

        let mut prefs = UiPreferences {
            glass_opacity: 7.5,
            font_scale_percent: 999,
            ..UiPreferences::default()
        };
        config.sanitize_preferences(&mut prefs);
        assert!((prefs.glass_opacity - 1.0).abs() < 0.001);
        assert_eq!(prefs.font_scale_percent, 300);

        assert!(StorageConfig::sanitize_f32(f32::INFINITY, 0.0, 1.0, 0.5) == 0.5);
        assert!(sanitize_f32(-3.0, 0.0, 1.0, 0.5) == 0.0);
    }

    #[test]
    fn envelope_version_gate() {
        let current = SchemaEnvelope::new("preferences", vec![1, 2, 3]);
        assert!(current.check_supported().is_ok());
        let future = SchemaEnvelope {
            schema_version: CURRENT_SCHEMA_VERSION + 1,
            kind: "preferences".to_owned(),
            payload: Vec::new(),
        };
        assert!(matches!(
            future.check_supported(),
            Err(StorageError::UnsupportedVersion { .. })
        ));
    }

    #[test]
    fn stored_dtos_roundtrip_through_url() {
        let Some(url) = Url::parse("https://example.com/a").ok() else {
            return;
        };
        let bookmark = Bookmark {
            id: browser_core::ResourceId::new(7),
            title: "A".to_owned(),
            url: url.clone(),
            created_at_unix_ms: 42,
            tags: vec!["x".to_owned()],
        };
        let stored = StoredBookmark::from(&bookmark);
        let restored = stored.into_bookmark(browser_core::ResourceId::new(7));
        assert!(restored.is_ok());
        if let Ok(back) = restored {
            assert_eq!(back.title, "A");
            assert_eq!(back.url, url);
        }
    }

    #[test]
    fn in_memory_backend_crud() {
        let store = InMemoryStorage::new();
        assert!(StorageBackend::put(&store, "k", b"v").is_ok());
        assert_eq!(
            StorageBackend::get(&store, "k").ok().flatten(),
            Some(b"v".to_vec())
        );
        assert_eq!(
            StorageBackend::keys(&store).ok(),
            Some(vec!["k".to_owned()])
        );
        assert!(StorageBackend::delete(&store, "k").is_ok());
        assert_eq!(StorageBackend::get(&store, "k").ok().flatten(), None);
    }
}
