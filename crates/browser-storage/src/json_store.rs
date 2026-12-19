//! Typed JSON persistence on top of a [`StorageBackend`].
//!
//! Every record is a [`SchemaEnvelope`] (version + kind) whose payload
//! is the JSON serialization of a `Stored*` DTO. Preferences are
//! sanitized on BOTH save and load so non-finite or out-of-range
//! values can never round-trip into the UI. Retention caps from
//! [`StorageConfig`] are applied on save (bookmarks keep the first N,
//! history keeps the most recent tail).

use browser_core::{
    Bookmark, CoreError, CoreResult, HistoryEntry, ResourceId, StorageStore, UiPreferences,
};

use super::{
    SchemaEnvelope, StorageBackend, StorageConfig, StorageError, StoredBookmark,
    StoredHistoryEntry, StoredPreferences, StoredSession, KEY_BOOKMARKS, KEY_HISTORY,
    KEY_PREFERENCES, KEY_SESSION,
};

/// Typed JSON store over any [`StorageBackend`].
pub struct JsonStore<B> {
    backend: B,
    config: StorageConfig,
}

impl<B> JsonStore<B> {
    /// Creates a store with the default [`StorageConfig`].
    #[must_use]
    pub fn new(backend: B) -> Self {
        Self::with_config(backend, StorageConfig::default())
    }

    /// Creates a store with an explicit config (retention + sanitization).
    #[must_use]
    pub fn with_config(backend: B, config: StorageConfig) -> Self {
        Self { backend, config }
    }

    /// The wrapped backend.
    #[must_use]
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Mutable access to the wrapped backend (e.g. fault injection in tests).
    #[must_use]
    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Retention/sanitization config.
    #[must_use]
    pub fn config(&self) -> StorageConfig {
        self.config
    }
}

impl<B: StorageBackend> JsonStore<B> {
    fn write_envelope<T: serde::Serialize>(
        &self,
        key: &str,
        kind: &str,
        value: &T,
    ) -> Result<(), StorageError> {
        let payload = serde_json::to_vec(value)
            .map_err(|err| StorageError::Backend(format!("serialize {kind} failed: {err}")))?;
        let envelope = SchemaEnvelope::new(kind, payload);
        let bytes = serde_json::to_vec(&envelope)
            .map_err(|err| StorageError::Backend(format!("serialize envelope failed: {err}")))?;
        self.backend.put(key, &bytes)
    }

    fn read_envelope<T: serde::de::DeserializeOwned>(
        &self,
        key: &str,
        expected_kind: &str,
    ) -> Result<Option<T>, StorageError> {
        let Some(bytes) = self.backend.get(key)? else {
            return Ok(None);
        };
        let envelope: SchemaEnvelope = serde_json::from_slice(&bytes).map_err(|err| {
            StorageError::Corrupt(format!("stored record for {key} is not an envelope: {err}"))
        })?;
        envelope.check_supported()?;
        if envelope.kind != expected_kind {
            return Err(StorageError::Corrupt(format!(
                "stored record for {key} has kind {:?}, expected {expected_kind:?}",
                envelope.kind
            )));
        }
        let value: T = serde_json::from_slice(&envelope.payload).map_err(|err| {
            StorageError::Corrupt(format!("stored payload for {key} is corrupt: {err}"))
        })?;
        Ok(Some(value))
    }

    /// Saves preferences, sanitizing a copy first.
    pub fn save_preferences(&self, prefs: &UiPreferences) -> Result<(), StorageError> {
        let mut sanitized = prefs.clone();
        self.config.sanitize_preferences(&mut sanitized);
        self.write_envelope(
            KEY_PREFERENCES,
            "preferences",
            &StoredPreferences::from(sanitized),
        )
    }

    /// Loads preferences, sanitizing again before returning.
    pub fn load_preferences(&self) -> Result<Option<UiPreferences>, StorageError> {
        let stored: Option<StoredPreferences> =
            self.read_envelope(KEY_PREFERENCES, "preferences")?;
        match stored {
            Some(stored) => {
                let mut prefs = UiPreferences::from(stored);
                self.config.sanitize_preferences(&mut prefs);
                Ok(Some(prefs))
            }
            None => Ok(None),
        }
    }

    /// Saves bookmarks, keeping at most `max_bookmarks` (first N).
    pub fn save_bookmarks(&self, bookmarks: &[Bookmark]) -> Result<(), StorageError> {
        let kept: Vec<StoredBookmark> = bookmarks
            .iter()
            .take(self.config.max_bookmarks)
            .map(StoredBookmark::from)
            .collect();
        self.write_envelope(KEY_BOOKMARKS, "bookmarks", &kept)
    }

    /// Loads bookmarks. DTOs carry no id, so ids are assigned
    /// sequentially starting at 1 in stored order.
    pub fn load_bookmarks(&self) -> Result<Vec<Bookmark>, StorageError> {
        let stored: Option<Vec<StoredBookmark>> = self.read_envelope(KEY_BOOKMARKS, "bookmarks")?;
        let mut bookmarks = Vec::new();
        for (index, entry) in stored.unwrap_or_default().into_iter().enumerate() {
            let bookmark = entry.into_bookmark(ResourceId::new((index + 1) as u64))?;
            bookmarks.push(bookmark);
        }
        Ok(bookmarks)
    }

    /// Saves history, keeping at most `max_history_entries` (most recent tail).
    pub fn save_history(&self, entries: &[HistoryEntry]) -> Result<(), StorageError> {
        let kept: &[HistoryEntry] = if entries.len() > self.config.max_history_entries {
            &entries[entries.len() - self.config.max_history_entries..]
        } else {
            entries
        };
        let stored: Vec<StoredHistoryEntry> = kept.iter().map(StoredHistoryEntry::from).collect();
        self.write_envelope(KEY_HISTORY, "history", &stored)
    }

    /// Loads history entries (tab association is not persisted).
    pub fn load_history(&self) -> Result<Vec<HistoryEntry>, StorageError> {
        let stored: Option<Vec<StoredHistoryEntry>> = self.read_envelope(KEY_HISTORY, "history")?;
        let mut entries = Vec::new();
        for entry in stored.unwrap_or_default() {
            entries.push(entry.into_history_entry()?);
        }
        Ok(entries)
    }

    /// Saves the session DTO (open URLs + active index).
    pub fn save_session(&self, session: &StoredSession) -> Result<(), StorageError> {
        self.write_envelope(KEY_SESSION, "session", session)
    }

    /// Loads the session DTO, if one was saved.
    pub fn load_session(&self) -> Result<Option<StoredSession>, StorageError> {
        self.read_envelope(KEY_SESSION, "session")
    }
}

impl<B: StorageBackend> StorageStore for JsonStore<B> {
    fn get(&self, key: &str) -> CoreResult<Option<Vec<u8>>> {
        self.backend
            .get(key)
            .map_err(|err| CoreError::Storage(format!("{err}")))
    }

    fn put(&self, key: &str, value: &[u8]) -> CoreResult<()> {
        self.backend
            .put(key, value)
            .map_err(|err| CoreError::Storage(format!("{err}")))
    }

    fn delete(&self, key: &str) -> CoreResult<()> {
        self.backend
            .delete(key)
            .map_err(|err| CoreError::Storage(format!("{err}")))
    }

    fn keys(&self) -> CoreResult<Vec<String>> {
        self.backend
            .keys()
            .map_err(|err| CoreError::Storage(format!("{err}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{MockStorage, MockStorageBackend};
    use crate::{InMemoryStorage, StoredTabGroup};
    use browser_core::Url;

    fn sample_url(text: &str) -> Option<Url> {
        Url::parse(text).ok()
    }

    #[test]
    fn preferences_sanitized_on_save_and_load() {
        let store = JsonStore::new(MockStorageBackend::new());
        let cases: [(f32, f32); 4] = [
            (f32::NAN, 0.85),
            (f32::INFINITY, 0.85),
            (-0.5, 0.0),
            (1.5, 1.0),
        ];
        for (raw, expected) in cases {
            let prefs = UiPreferences {
                glass_opacity: raw,
                font_scale_percent: 999,
                ..UiPreferences::default()
            };
            assert!(store.save_preferences(&prefs).is_ok());
            let loaded = store.load_preferences().ok().flatten();
            assert_eq!(loaded.map(|prefs| prefs.glass_opacity), Some(expected));
            let loaded = store.load_preferences().ok().flatten();
            assert_eq!(loaded.map(|prefs| prefs.font_scale_percent), Some(300));
        }

        // Font scale 0 falls back to the default (100) on save.
        let prefs = UiPreferences {
            font_scale_percent: 0,
            ..UiPreferences::default()
        };
        assert!(store.save_preferences(&prefs).is_ok());
        assert_eq!(
            store
                .load_preferences()
                .ok()
                .flatten()
                .map(|prefs| prefs.font_scale_percent),
            Some(100)
        );

        // Load-side sanitization: hand-write an out-of-range stored
        // value, bypassing save, and check load repairs it.
        let stored = StoredPreferences {
            dark_theme: true,
            glass_opacity: 1.5,
            reduce_transparency: false,
            font_scale_percent: 0,
            restore_session: false,
            high_perf_gpu: false,
            default_font_family: String::new(),
            search_engine_template: String::new(),
            download_dir: String::new(),
            blocker_enabled: true,
            keybindings: std::collections::BTreeMap::new(),
            vertical_tabs: false,
            split_view_enabled: false,
            auto_contrast_scrim: true,
            hibernation_idle_secs: 900,
        };
        let Ok(payload) = serde_json::to_vec(&stored) else {
            return;
        };
        let envelope = SchemaEnvelope::new("preferences", payload);
        let Ok(bytes) = serde_json::to_vec(&envelope) else {
            return;
        };
        assert!(store.backend().put(KEY_PREFERENCES, &bytes).is_ok());
        let loaded = store.load_preferences().ok().flatten();
        assert_eq!(loaded.map(|prefs| prefs.glass_opacity), Some(1.0));
        assert_eq!(
            store
                .load_preferences()
                .ok()
                .flatten()
                .map(|prefs| prefs.font_scale_percent),
            Some(100)
        );
    }

    #[test]
    fn corrupt_and_future_records_rejected() {
        let store = JsonStore::new(MockStorageBackend::new());
        // Raw garbage under the preferences key.
        assert!(store.backend().put(KEY_PREFERENCES, b"not json").is_ok());
        assert!(matches!(
            store.load_preferences(),
            Err(StorageError::Corrupt(_))
        ));

        // Valid envelope, garbage payload.
        let envelope = SchemaEnvelope::new("preferences", b"junk".to_vec());
        let Ok(bytes) = serde_json::to_vec(&envelope) else {
            return;
        };
        assert!(store.backend().put(KEY_PREFERENCES, &bytes).is_ok());
        assert!(matches!(
            store.load_preferences(),
            Err(StorageError::Corrupt(_))
        ));

        // Future schema version.
        let Ok(payload) = serde_json::to_vec(&StoredPreferences::from(UiPreferences::default()))
        else {
            return;
        };
        let future = SchemaEnvelope {
            schema_version: super::super::CURRENT_SCHEMA_VERSION + 1,
            kind: "preferences".to_owned(),
            payload,
        };
        let Ok(bytes) = serde_json::to_vec(&future) else {
            return;
        };
        assert!(store.backend().put(KEY_PREFERENCES, &bytes).is_ok());
        assert!(matches!(
            store.load_preferences(),
            Err(StorageError::UnsupportedVersion { .. })
        ));
    }

    #[test]
    fn write_failure_injection_recovers() {
        let mock = MockStorageBackend::new();
        mock.fail_next_write();
        let store = JsonStore::new(mock);
        assert!(matches!(
            store.save_preferences(&UiPreferences::default()),
            Err(StorageError::Backend(_))
        ));
        // One-shot: the retry succeeds.
        assert!(store.save_preferences(&UiPreferences::default()).is_ok());
        assert!(store.load_preferences().ok().flatten().is_some());
    }

    #[test]
    fn bookmarks_history_session_roundtrip_with_retention() {
        let (Some(url_a), Some(url_b), Some(url_c)) = (
            sample_url("https://example.com/a"),
            sample_url("https://example.com/b"),
            sample_url("https://example.com/c"),
        ) else {
            return;
        };
        let config = StorageConfig {
            max_history_entries: 2,
            max_bookmarks: 10_000,
        };
        let store = JsonStore::with_config(MockStorage::new(), config);

        // Empty store loads as empty collections, not errors.
        assert_eq!(store.load_bookmarks().ok().map(|list| list.len()), Some(0));
        assert_eq!(store.load_history().ok().map(|list| list.len()), Some(0));
        assert_eq!(store.load_session().ok().flatten(), None);

        let bookmark = Bookmark {
            id: ResourceId::new(9),
            title: "A".to_owned(),
            url: url_a.clone(),
            created_at_unix_ms: 7,
            tags: vec!["t".to_owned()],
        };
        assert!(store.save_bookmarks(&[bookmark]).is_ok());
        let loaded = store.load_bookmarks().ok();
        assert_eq!(loaded.as_ref().map(|list| list.len()), Some(1));
        if let Some(loaded) = loaded {
            if let Some(first) = loaded.first() {
                assert_eq!(first.title, "A");
                assert_eq!(first.id, ResourceId::new(1));
                assert_eq!(first.url, url_a);
            }
        }

        let history = [
            HistoryEntry {
                url: url_a,
                title: "a".to_owned(),
                visited_at_unix_ms: 1,
                tab: None,
            },
            HistoryEntry {
                url: url_b.clone(),
                title: "b".to_owned(),
                visited_at_unix_ms: 2,
                tab: None,
            },
            HistoryEntry {
                url: url_c,
                title: "c".to_owned(),
                visited_at_unix_ms: 3,
                tab: None,
            },
        ];
        assert!(store.save_history(&history).is_ok());
        let loaded = store.load_history().ok();
        assert_eq!(loaded.as_ref().map(|list| list.len()), Some(2));
        if let Some(loaded) = loaded {
            if let Some(first) = loaded.first() {
                assert_eq!(first.url, url_b);
                assert_eq!(first.title, "b");
            }
            if let Some(last) = loaded.last() {
                assert_eq!(last.title, "c");
                assert!(last.tab.is_none());
            }
        }

        let session = StoredSession {
            open_urls: vec!["https://example.com/".to_owned()],
            active_index: 0,
            tab_groups: vec![StoredTabGroup {
                id: 7,
                name: "Work".to_owned(),
                color: "blue".to_owned(),
                collapsed: true,
            }],
            tab_group_ids: vec![Some(7)],
        };
        assert!(store.save_session(&session).is_ok());
        assert_eq!(store.load_session().ok().flatten(), Some(session));
    }

    #[test]
    fn session_v1_payload_without_groups_loads_with_defaults() {
        // Pre-group v1 payloads must read with empty group state.
        let loaded: StoredSession =
            serde_json::from_str(r#"{"open_urls":["https://example.com/"],"active_index":0}"#)
                .expect("v1 session payload");
        assert_eq!(loaded.open_urls, vec!["https://example.com/".to_owned()]);
        assert!(loaded.tab_groups.is_empty());
        assert!(loaded.tab_group_ids.is_empty());
        // Explicit group data round-trips through the DTO.
        let with_groups: StoredSession = serde_json::from_str(
            r#"{"open_urls":["https://example.com/"],"active_index":0,"tab_groups":[{"id":3,"name":"W","color":"red","collapsed":true}],"tab_group_ids":[3]}"#,
        )
        .expect("grouped session payload");
        assert_eq!(with_groups.tab_group_ids, vec![Some(3)]);
        assert_eq!(with_groups.tab_groups[0].color, "red");
        assert!(with_groups.tab_groups[0].collapsed);
    }

    #[test]
    fn raw_storage_store_delegation() {
        let store = JsonStore::new(InMemoryStorage::new());
        assert!(store.put("raw", b"bytes").is_ok());
        assert_eq!(store.get("raw").ok().flatten(), Some(b"bytes".to_vec()));
        assert_eq!(store.keys().ok(), Some(vec!["raw".to_owned()]));
        assert!(store.delete("raw").is_ok());
        assert_eq!(store.get("raw").ok().flatten(), None);
    }
}
