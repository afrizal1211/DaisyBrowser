//! Container-partitioned web storage and per-site preferences.
//!
//! Every document is keyed by `(ContainerId, Origin)`, so two
//! containers never see each other's localStorage or [`SitePrefs`] for
//! the same origin. [`ContainerStorage`] built for [`TabMode::Private`]
//! is RAM-only: it never creates or touches a directory, and its data
//! is dropped with the store.
//!
//! Backend keys are always `{fixed prefix}{numeric container id}-{safe
//! origin component}`. The origin component is the hashed,
//! filesystem-safe key from [`origin_storage_key`], passed through the
//! shared component sanitizer, so no caller-controlled text reaches a
//! file name.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use browser_core::{ContainerId, Origin, SitePrefs, TabMode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::fs_backend::FsStorageBackend;
use super::origin_store::{origin_storage_key, OriginStorageError, StorageQuota};
use super::path_safety::sanitize_component_with_max;
use super::{InMemoryStorage, SchemaEnvelope, StorageBackend, StorageConfig};

/// Backend key prefix for container localStorage documents.
pub(crate) const CONTAINER_LOCAL_PREFIX: &str = "container-local-";
/// Backend key prefix for container site-preference documents.
pub(crate) const CONTAINER_PREFS_PREFIX: &str = "container-prefs-";
/// Backend key holding the known container list.
pub(crate) const CONTAINER_REGISTRY_KEY: &str = "container-registry";

const LOCAL_KIND: &str = "container-local-storage";
const PREFS_KIND: &str = "container-site-prefs";
const REGISTRY_KIND: &str = "container-registry";

/// Maximum encoded bytes for one site-preference document.
const PREFS_DOCUMENT_CAP: usize = 64 * 1024;
/// Maximum encoded bytes for the container registry.
const REGISTRY_DOCUMENT_CAP: usize = 1024 * 1024;
/// Maximum number of container records kept in the registry.
pub const MAX_CONTAINERS: usize = 256;
/// Maximum container display-name length in characters.
pub const MAX_CONTAINER_NAME_CHARS: usize = 128;
/// Bytes charged per entry on top of key + value length.
const ENTRY_OVERHEAD_BYTES: usize = 32;

/// One entry of the known container list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerRecord {
    /// Raw container identifier.
    pub id: u64,
    /// User-visible container name.
    pub name: String,
}

/// Persisted form of [`SitePrefs`].
///
/// [`SitePrefs`] lives in browser-core and does not implement serde, so
/// the storage layer owns this DTO instead.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredSitePrefs {
    /// Allow page scripts on this origin.
    #[serde(default = "default_true")]
    pub js_enabled: bool,
    /// Tracker blocker on this origin.
    #[serde(default = "default_true")]
    pub blocker_enabled: bool,
    /// Per-site zoom override (percent).
    #[serde(default)]
    pub zoom_override: Option<f32>,
    /// Per-site theme override (dark flag).
    #[serde(default)]
    pub theme_override: Option<bool>,
    /// Apply registered UserCSS.
    #[serde(default = "default_true")]
    pub usercss_enabled: bool,
    /// Run registered userscripts.
    #[serde(default = "default_true")]
    pub userscript_enabled: bool,
}

const fn default_true() -> bool {
    true
}

fn sanitize_zoom(value: Option<f32>) -> Option<f32> {
    match value {
        Some(zoom) if zoom.is_finite() => {
            Some(StorageConfig::sanitize_f32(zoom, 25.0, 500.0, 100.0))
        }
        _ => None,
    }
}

impl From<&SitePrefs> for StoredSitePrefs {
    fn from(prefs: &SitePrefs) -> Self {
        Self {
            js_enabled: prefs.js_enabled,
            blocker_enabled: prefs.blocker_enabled,
            zoom_override: sanitize_zoom(prefs.zoom_override),
            theme_override: prefs.theme_override,
            usercss_enabled: prefs.usercss_enabled,
            userscript_enabled: prefs.userscript_enabled,
        }
    }
}

impl StoredSitePrefs {
    fn sanitized(self) -> Self {
        Self {
            zoom_override: sanitize_zoom(self.zoom_override),
            ..self
        }
    }

    fn into_site_prefs(self) -> SitePrefs {
        let prefs = self.sanitized();
        SitePrefs {
            js_enabled: prefs.js_enabled,
            blocker_enabled: prefs.blocker_enabled,
            zoom_override: prefs.zoom_override,
            theme_override: prefs.theme_override,
            usercss_enabled: prefs.usercss_enabled,
            userscript_enabled: prefs.userscript_enabled,
        }
    }
}

/// One `(container, origin)` site-preference record used by sync
/// export/import.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContainerSitePrefs {
    /// Raw container identifier.
    pub container_id: u64,
    /// Canonical origin key (`scheme://host:port`).
    pub origin: String,
    /// Preferences for this pair.
    pub prefs: StoredSitePrefs,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct StoredContainerEntries {
    container_id: u64,
    origin: String,
    entries: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct StoredContainerPrefs {
    container_id: u64,
    origin: String,
    prefs: StoredSitePrefs,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct StoredContainerRegistry {
    #[serde(default)]
    containers: Vec<ContainerRecord>,
}

/// Safe origin component for a backend key.
fn origin_component(origin: &Origin) -> String {
    sanitize_component_with_max(&origin_storage_key(origin), 128)
}

/// Safe container component for a backend key.
fn container_component(container: ContainerId) -> String {
    sanitize_component_with_max(&container.get().to_string(), 32)
}

pub(crate) fn container_local_key(container: ContainerId, origin: &Origin) -> String {
    format!(
        "{CONTAINER_LOCAL_PREFIX}{}-{}",
        container_component(container),
        origin_component(origin)
    )
}

pub(crate) fn container_prefs_key(container: ContainerId, origin: &Origin) -> String {
    format!(
        "{CONTAINER_PREFS_PREFIX}{}-{}",
        container_component(container),
        origin_component(origin)
    )
}

/// Parses a canonical origin key (`scheme://host:port`) back into an
/// [`Origin`], rejecting anything non-canonical.
pub(crate) fn parse_origin_key(text: &str) -> Result<Origin, OriginStorageError> {
    let invalid = || OriginStorageError::Encoding(format!("invalid origin key: {text:?}"));
    if text.is_empty() || text.len() > 512 || text.chars().any(char::is_control) {
        return Err(invalid());
    }
    let (scheme, rest) = text.split_once("://").ok_or_else(invalid)?;
    let (host, port) = rest.rsplit_once(':').ok_or_else(invalid)?;
    let scheme_ok = !scheme.is_empty()
        && scheme.len() <= 32
        && scheme.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.')
        });
    let host_ok = !host.is_empty()
        && host.len() <= 255
        && host.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'.' | b'-' | b'_' | b':' | b'[' | b']')
        });
    if !scheme_ok || !host_ok {
        return Err(invalid());
    }
    let port: u16 = port.parse().map_err(|_| invalid())?;
    let origin = Origin {
        scheme: scheme.to_owned(),
        host: host.to_owned(),
        port,
    };
    if origin.key() != text {
        return Err(invalid());
    }
    Ok(origin)
}

fn encode_envelope<T: Serialize>(kind: &str, value: &T) -> Result<Vec<u8>, OriginStorageError> {
    let payload = serde_json::to_vec(value)
        .map_err(|err| OriginStorageError::Encoding(format!("{kind} payload: {err}")))?;
    serde_json::to_vec(&SchemaEnvelope::new(kind, payload))
        .map_err(|err| OriginStorageError::Encoding(format!("{kind} envelope: {err}")))
}

fn decode_envelope<T: DeserializeOwned>(
    bytes: &[u8],
    kind: &str,
    key: &str,
) -> Result<T, OriginStorageError> {
    let envelope: SchemaEnvelope = serde_json::from_slice(bytes).map_err(|err| {
        OriginStorageError::Corrupt(format!("record under {key} is not an envelope: {err}"))
    })?;
    envelope.check_supported()?;
    if envelope.kind != kind {
        return Err(OriginStorageError::Corrupt(format!(
            "record under {key} has kind {:?}, expected {kind:?}",
            envelope.kind
        )));
    }
    serde_json::from_slice(&envelope.payload).map_err(|err| {
        OriginStorageError::Corrupt(format!("payload under {key} is corrupt: {err}"))
    })
}

fn entry_cost(key: &str, value: &str) -> usize {
    key.len()
        .saturating_add(value.len())
        .saturating_add(ENTRY_OVERHEAD_BYTES)
}

fn entries_cost(entries: &BTreeMap<String, String>) -> usize {
    entries.iter().fold(0usize, |total, (key, value)| {
        total.saturating_add(entry_cost(key, value))
    })
}

/// Container-partitioned localStorage and [`SitePrefs`] over one
/// backend.
///
/// All mutations are read-check-write sequences serialized by an
/// internal lock and committed with a single [`StorageBackend::put`],
/// which [`FsStorageBackend`] implements as temp file plus rename.
#[derive(Clone)]
pub struct ContainerStorage {
    mode: TabMode,
    backend: Arc<dyn StorageBackend>,
    quota: StorageQuota,
    operations: Arc<Mutex<()>>,
}

impl ContainerStorage {
    /// Creates storage for `mode`, rooted at `disk_root` when normal.
    ///
    /// `disk_root` is ignored for [`TabMode::Private`]; no directory is
    /// created or touched in that mode.
    #[must_use]
    pub fn for_mode(mode: TabMode, disk_root: impl Into<PathBuf>, quota: StorageQuota) -> Self {
        let backend: Arc<dyn StorageBackend> = match mode {
            TabMode::Normal => Arc::new(FsStorageBackend::new(disk_root)),
            TabMode::Private => Arc::new(InMemoryStorage::new()),
        };
        Self::from_shared(backend, mode, quota)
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

    /// Builds over an already shared backend.
    ///
    /// Private mode always replaces `backend` with an in-memory store,
    /// so a private [`ContainerStorage`] can never write to disk even
    /// when a filesystem backend is passed by mistake.
    #[must_use]
    pub(crate) fn from_shared(
        backend: Arc<dyn StorageBackend>,
        mode: TabMode,
        quota: StorageQuota,
    ) -> Self {
        let backend: Arc<dyn StorageBackend> = if mode == TabMode::Private {
            Arc::new(InMemoryStorage::new())
        } else {
            backend
        };
        Self {
            mode,
            backend,
            quota,
            operations: Arc::new(Mutex::new(())),
        }
    }

    /// Mode this storage was built for.
    #[must_use]
    pub const fn mode(&self) -> TabMode {
        self.mode
    }

    /// The wrapped backend (in-memory for private mode).
    #[must_use]
    pub fn backend(&self) -> &Arc<dyn StorageBackend> {
        &self.backend
    }

    /// Configured byte quotas for localStorage.
    #[must_use]
    pub const fn quota(&self) -> StorageQuota {
        self.quota
    }

    fn lock_operations(&self) -> Result<MutexGuard<'_, ()>, OriginStorageError> {
        self.operations
            .lock()
            .map_err(|_| OriginStorageError::LockPoisoned)
    }

    fn document_cap(&self) -> usize {
        self.quota
            .per_origin_bytes
            .saturating_mul(2)
            .saturating_add(4096)
    }

    fn load_entries(
        &self,
        container: ContainerId,
        origin: &Origin,
    ) -> Result<BTreeMap<String, String>, OriginStorageError> {
        let key = container_local_key(container, origin);
        let Some(bytes) = self.backend.get(&key)? else {
            return Ok(BTreeMap::new());
        };
        if bytes.len() > self.document_cap() {
            return Err(OriginStorageError::Corrupt(format!(
                "container record under {key} is {} bytes, over the {} byte cap",
                bytes.len(),
                self.document_cap()
            )));
        }
        let stored: StoredContainerEntries = decode_envelope(&bytes, LOCAL_KIND, &key)?;
        if stored.container_id != container.get() || stored.origin != origin.key() {
            return Err(OriginStorageError::Corrupt(format!(
                "container record under {key} belongs to ({}, {:?})",
                stored.container_id, stored.origin
            )));
        }
        Ok(stored.entries)
    }

    fn store_entries(
        &self,
        container: ContainerId,
        origin: &Origin,
        entries: &BTreeMap<String, String>,
    ) -> Result<(), OriginStorageError> {
        let key = container_local_key(container, origin);
        if entries.is_empty() {
            self.backend.delete(&key)?;
            return Ok(());
        }
        let stored = StoredContainerEntries {
            container_id: container.get(),
            origin: origin.key(),
            entries: entries.clone(),
        };
        let bytes = encode_envelope(LOCAL_KIND, &stored)?;
        if bytes.len() > self.document_cap() {
            return Err(OriginStorageError::Corrupt(format!(
                "encoded container record for {key} exceeds the {} byte cap",
                self.document_cap()
            )));
        }
        self.backend.put(&key, &bytes)?;
        Ok(())
    }

    fn local_keys(&self) -> Result<Vec<String>, OriginStorageError> {
        let mut keys: Vec<String> = self
            .backend
            .keys()?
            .into_iter()
            .filter(|key| key.starts_with(CONTAINER_LOCAL_PREFIX))
            .collect();
        keys.sort();
        keys.dedup();
        Ok(keys)
    }

    fn total_bytes_unlocked(&self) -> Result<usize, OriginStorageError> {
        let mut total = 0usize;
        for key in self.local_keys()? {
            let Some(bytes) = self.backend.get(&key)? else {
                continue;
            };
            if bytes.len() > self.document_cap() {
                continue;
            }
            if let Ok(stored) = decode_envelope::<StoredContainerEntries>(&bytes, LOCAL_KIND, &key)
            {
                total = total.saturating_add(entries_cost(&stored.entries));
            }
        }
        Ok(total)
    }

    /// Reads `key` from `(container, origin)` localStorage.
    ///
    /// # Errors
    /// Returns [`OriginStorageError::Corrupt`] for unreadable records
    /// and backend errors unchanged.
    pub fn get(
        &self,
        container: ContainerId,
        origin: &Origin,
        key: &str,
    ) -> Result<Option<String>, OriginStorageError> {
        let _guard = self.lock_operations()?;
        Ok(self.load_entries(container, origin)?.get(key).cloned())
    }

    /// Stores `value` under `key` for `(container, origin)`.
    ///
    /// # Errors
    /// Returns [`OriginStorageError::QuotaExceeded`] when the
    /// per-origin or global byte quota would be exceeded.
    pub fn set(
        &self,
        container: ContainerId,
        origin: &Origin,
        key: &str,
        value: &str,
    ) -> Result<(), OriginStorageError> {
        let _guard = self.lock_operations()?;
        let mut entries = self.load_entries(container, origin)?;
        let old_cost = entries.get(key).map_or(0, |old| entry_cost(key, old));
        let new_cost = entry_cost(key, value);
        let projected_origin = entries_cost(&entries)
            .saturating_sub(old_cost)
            .saturating_add(new_cost);
        if projected_origin > self.quota.per_origin_bytes {
            return Err(OriginStorageError::QuotaExceeded {
                scope: "container origin storage",
                limit: self.quota.per_origin_bytes,
            });
        }
        let projected_global = self
            .total_bytes_unlocked()?
            .saturating_sub(old_cost)
            .saturating_add(new_cost);
        if projected_global > self.quota.global_bytes {
            return Err(OriginStorageError::QuotaExceeded {
                scope: "container global storage",
                limit: self.quota.global_bytes,
            });
        }
        entries.insert(key.to_owned(), value.to_owned());
        self.store_entries(container, origin, &entries)
    }

    /// Removes `key` from `(container, origin)`. Returns true when it
    /// existed.
    pub fn remove(
        &self,
        container: ContainerId,
        origin: &Origin,
        key: &str,
    ) -> Result<bool, OriginStorageError> {
        let _guard = self.lock_operations()?;
        let mut entries = self.load_entries(container, origin)?;
        if entries.remove(key).is_none() {
            return Ok(false);
        }
        self.store_entries(container, origin, &entries)?;
        Ok(true)
    }

    /// All localStorage keys for `(container, origin)`, sorted.
    pub fn keys(
        &self,
        container: ContainerId,
        origin: &Origin,
    ) -> Result<Vec<String>, OriginStorageError> {
        let _guard = self.lock_operations()?;
        Ok(self.load_entries(container, origin)?.into_keys().collect())
    }

    /// Charged localStorage bytes used by `(container, origin)`.
    pub fn origin_bytes(
        &self,
        container: ContainerId,
        origin: &Origin,
    ) -> Result<usize, OriginStorageError> {
        let _guard = self.lock_operations()?;
        Ok(entries_cost(&self.load_entries(container, origin)?))
    }

    /// Charged localStorage bytes across every container and origin.
    pub fn total_bytes(&self) -> Result<usize, OriginStorageError> {
        let _guard = self.lock_operations()?;
        self.total_bytes_unlocked()
    }

    /// Preferences for `(container, origin)`, or [`SitePrefs::default`].
    pub fn site_prefs(
        &self,
        container: ContainerId,
        origin: &Origin,
    ) -> Result<SitePrefs, OriginStorageError> {
        let _guard = self.lock_operations()?;
        let key = container_prefs_key(container, origin);
        let Some(bytes) = self.backend.get(&key)? else {
            return Ok(SitePrefs::default());
        };
        if bytes.len() > PREFS_DOCUMENT_CAP {
            return Err(OriginStorageError::Corrupt(format!(
                "site preferences under {key} exceed {PREFS_DOCUMENT_CAP} bytes"
            )));
        }
        let stored: StoredContainerPrefs = decode_envelope(&bytes, PREFS_KIND, &key)?;
        if stored.container_id != container.get() || stored.origin != origin.key() {
            return Err(OriginStorageError::Corrupt(format!(
                "site preferences under {key} belong to ({}, {:?})",
                stored.container_id, stored.origin
            )));
        }
        Ok(stored.prefs.into_site_prefs())
    }

    /// Replaces preferences for `(container, origin)`.
    pub fn set_site_prefs(
        &self,
        container: ContainerId,
        origin: &Origin,
        prefs: &SitePrefs,
    ) -> Result<(), OriginStorageError> {
        let _guard = self.lock_operations()?;
        let stored = StoredContainerPrefs {
            container_id: container.get(),
            origin: origin.key(),
            prefs: StoredSitePrefs::from(prefs).sanitized(),
        };
        let key = container_prefs_key(container, origin);
        let bytes = encode_envelope(PREFS_KIND, &stored)?;
        if bytes.len() > PREFS_DOCUMENT_CAP {
            return Err(OriginStorageError::QuotaExceeded {
                scope: "site preferences",
                limit: PREFS_DOCUMENT_CAP,
            });
        }
        self.backend.put(&key, &bytes)?;
        Ok(())
    }

    /// Removes preferences for `(container, origin)`. Returns true when
    /// a record existed.
    pub fn clear_site_prefs(
        &self,
        container: ContainerId,
        origin: &Origin,
    ) -> Result<bool, OriginStorageError> {
        let _guard = self.lock_operations()?;
        let key = container_prefs_key(container, origin);
        let existed = self.backend.keys()?.iter().any(|stored| stored == &key);
        self.backend.delete(&key)?;
        Ok(existed)
    }

    /// Known containers, sorted by id.
    pub fn containers(&self) -> Result<Vec<ContainerRecord>, OriginStorageError> {
        let _guard = self.lock_operations()?;
        self.load_registry()
    }

    /// Inserts or renames a container record.
    pub fn upsert_container(
        &self,
        container: ContainerId,
        name: &str,
    ) -> Result<ContainerRecord, OriginStorageError> {
        let name: String = name
            .chars()
            .filter(|ch| !ch.is_control())
            .take(MAX_CONTAINER_NAME_CHARS)
            .collect();
        let name = name.trim().to_owned();
        if name.is_empty() {
            return Err(OriginStorageError::Encoding(
                "container name is empty".to_owned(),
            ));
        }
        let _guard = self.lock_operations()?;
        let mut containers = self.load_registry()?;
        let record = ContainerRecord {
            id: container.get(),
            name,
        };
        match containers.iter().position(|entry| entry.id == record.id) {
            Some(index) => containers[index].name = record.name.clone(),
            None => {
                if containers.len() >= MAX_CONTAINERS {
                    return Err(OriginStorageError::QuotaExceeded {
                        scope: "containers",
                        limit: MAX_CONTAINERS,
                    });
                }
                containers.push(record.clone());
            }
        }
        containers.sort_by_key(|entry| entry.id);
        let bytes = encode_envelope(
            REGISTRY_KIND,
            &StoredContainerRegistry {
                containers: containers.clone(),
            },
        )?;
        if bytes.len() > REGISTRY_DOCUMENT_CAP {
            return Err(OriginStorageError::QuotaExceeded {
                scope: "container registry",
                limit: REGISTRY_DOCUMENT_CAP,
            });
        }
        self.backend.put(CONTAINER_REGISTRY_KEY, &bytes)?;
        Ok(record)
    }

    fn load_registry(&self) -> Result<Vec<ContainerRecord>, OriginStorageError> {
        let Some(bytes) = self.backend.get(CONTAINER_REGISTRY_KEY)? else {
            return Ok(Vec::new());
        };
        if bytes.len() > REGISTRY_DOCUMENT_CAP {
            return Err(OriginStorageError::Corrupt(format!(
                "container registry exceeds {REGISTRY_DOCUMENT_CAP} bytes"
            )));
        }
        let stored: StoredContainerRegistry =
            decode_envelope(&bytes, REGISTRY_KIND, CONTAINER_REGISTRY_KEY)?;
        let mut containers = stored.containers;
        containers.sort_by_key(|entry| entry.id);
        containers.dedup_by_key(|entry| entry.id);
        Ok(containers)
    }

    /// Removes localStorage and preferences for `(container, origin)`.
    /// Returns true when anything existed.
    pub fn clear_origin(
        &self,
        container: ContainerId,
        origin: &Origin,
    ) -> Result<bool, OriginStorageError> {
        let _guard = self.lock_operations()?;
        let local = container_local_key(container, origin);
        let prefs = container_prefs_key(container, origin);
        let mut existed = false;
        for key in [local, prefs] {
            if self.backend.keys()?.iter().any(|stored| stored == &key) {
                existed = true;
            }
            self.backend.delete(&key)?;
        }
        Ok(existed)
    }

    /// Removes every document belonging to `container`. Returns how many
    /// backend keys were deleted.
    pub fn clear_container(&self, container: ContainerId) -> Result<usize, OriginStorageError> {
        let _guard = self.lock_operations()?;
        let local_prefix = format!(
            "{CONTAINER_LOCAL_PREFIX}{}-",
            container_component(container)
        );
        let prefs_prefix = format!(
            "{CONTAINER_PREFS_PREFIX}{}-",
            container_component(container)
        );
        let mut removed = 0;
        for key in self.backend.keys()? {
            if key.starts_with(&local_prefix) || key.starts_with(&prefs_prefix) {
                self.backend.delete(&key)?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Removes all container-owned documents (localStorage, preferences,
    /// and the registry). Returns how many backend keys were deleted.
    pub fn clear_all(&self) -> Result<usize, OriginStorageError> {
        let _guard = self.lock_operations()?;
        let mut removed = 0;
        for key in self.backend.keys()? {
            let owned = key.starts_with(CONTAINER_LOCAL_PREFIX)
                || key.starts_with(CONTAINER_PREFS_PREFIX)
                || key == CONTAINER_REGISTRY_KEY;
            if owned {
                self.backend.delete(&key)?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Every site-preference record, sorted by `(container, origin)`.
    pub fn export_site_prefs(&self) -> Result<Vec<ContainerSitePrefs>, OriginStorageError> {
        let _guard = self.lock_operations()?;
        let mut entries = Vec::new();
        for key in self.backend.keys()? {
            if !key.starts_with(CONTAINER_PREFS_PREFIX) {
                continue;
            }
            let Some(bytes) = self.backend.get(&key)? else {
                continue;
            };
            if bytes.len() > PREFS_DOCUMENT_CAP {
                return Err(OriginStorageError::Corrupt(format!(
                    "site preferences under {key} exceed {PREFS_DOCUMENT_CAP} bytes"
                )));
            }
            let stored: StoredContainerPrefs = decode_envelope(&bytes, PREFS_KIND, &key)?;
            let origin = parse_origin_key(&stored.origin)?;
            if container_prefs_key(ContainerId::new(stored.container_id), &origin) != key {
                return Err(OriginStorageError::Corrupt(format!(
                    "site preferences under {key} do not match their key"
                )));
            }
            entries.push(ContainerSitePrefs {
                container_id: stored.container_id,
                origin: stored.origin,
                prefs: stored.prefs.sanitized(),
            });
        }
        entries.sort_by(|left, right| {
            (left.container_id, &left.origin).cmp(&(right.container_id, &right.origin))
        });
        Ok(entries)
    }
}

/// Encodes the container registry document written by sync import.
pub(crate) fn registry_document(
    containers: &[ContainerRecord],
) -> Result<Vec<u8>, OriginStorageError> {
    let mut sorted = containers.to_vec();
    sorted.sort_by_key(|entry| entry.id);
    encode_envelope(
        REGISTRY_KIND,
        &StoredContainerRegistry { containers: sorted },
    )
}

/// Encodes one site-preference document and its backend key.
pub(crate) fn site_prefs_document(
    entry: &ContainerSitePrefs,
) -> Result<(String, Vec<u8>), OriginStorageError> {
    let origin = parse_origin_key(&entry.origin)?;
    let container = ContainerId::new(entry.container_id);
    let stored = StoredContainerPrefs {
        container_id: entry.container_id,
        origin: origin.key(),
        prefs: entry.prefs.clone().sanitized(),
    };
    let bytes = encode_envelope(PREFS_KIND, &stored)?;
    if bytes.len() > PREFS_DOCUMENT_CAP {
        return Err(OriginStorageError::QuotaExceeded {
            scope: "site preferences",
            limit: PREFS_DOCUMENT_CAP,
        });
    }
    Ok((container_prefs_key(container, &origin), bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin() -> Option<Origin> {
        Origin::from_url(&browser_core::Url::parse("https://example.com/page").ok()?)
    }

    fn quota() -> StorageQuota {
        StorageQuota {
            per_origin_bytes: 4096,
            global_bytes: 16 * 1024,
        }
    }

    #[test]
    fn partitions_local_storage_and_prefs_by_container() {
        let Some(dir) = tempfile::tempdir().ok() else {
            return;
        };
        let Some(origin) = origin() else {
            return;
        };
        let storage = ContainerStorage::persistent(dir.path(), quota());
        let one = ContainerId::new(1);
        let two = ContainerId::new(2);

        assert!(storage.set(one, &origin, "k", "one").is_ok());
        assert!(storage.set(two, &origin, "k", "two").is_ok());
        assert_eq!(
            storage.get(one, &origin, "k").ok().flatten().as_deref(),
            Some("one")
        );
        assert_eq!(
            storage.get(two, &origin, "k").ok().flatten().as_deref(),
            Some("two")
        );

        let prefs = SitePrefs {
            js_enabled: false,
            zoom_override: Some(150.0),
            ..SitePrefs::default()
        };
        assert!(storage.set_site_prefs(one, &origin, &prefs).is_ok());
        assert_eq!(storage.site_prefs(one, &origin).ok(), Some(prefs));
        assert_eq!(
            storage.site_prefs(two, &origin).ok(),
            Some(SitePrefs::default())
        );
    }

    #[test]
    fn private_mode_never_touches_disk() {
        let Some(dir) = tempfile::tempdir().ok() else {
            return;
        };
        let Some(origin) = origin() else {
            return;
        };
        let root = dir.path().join("browser-data");
        let storage = ContainerStorage::for_mode(TabMode::Private, root.clone(), quota());
        assert_eq!(storage.mode(), TabMode::Private);
        assert!(storage.set(ContainerId::DEFAULT, &origin, "k", "v").is_ok());
        assert!(storage
            .set_site_prefs(ContainerId::DEFAULT, &origin, &SitePrefs::default())
            .is_ok());
        assert_eq!(
            storage
                .get(ContainerId::DEFAULT, &origin, "k")
                .ok()
                .flatten()
                .as_deref(),
            Some("v")
        );
        assert!(!root.exists());
    }

    #[test]
    fn quota_is_enforced_per_origin() {
        let Some(dir) = tempfile::tempdir().ok() else {
            return;
        };
        let Some(origin) = origin() else {
            return;
        };
        let storage = ContainerStorage::persistent(
            dir.path(),
            StorageQuota {
                per_origin_bytes: 48,
                global_bytes: 1024,
            },
        );
        let value = "x".repeat(64);
        assert!(matches!(
            storage.set(ContainerId::DEFAULT, &origin, "big", &value),
            Err(OriginStorageError::QuotaExceeded { .. })
        ));
    }

    #[test]
    fn origin_key_parser_rejects_non_canonical_text() {
        assert!(parse_origin_key("https://example.com:443").is_ok());
        for bad in [
            "",
            "https://example.com",
            "HTTPS://example.com:443",
            "https://example.com:99999",
            "https://exa mple.com:443",
            "../evil",
        ] {
            assert!(parse_origin_key(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn container_registry_roundtrips_and_replaces() {
        let Some(dir) = tempfile::tempdir().ok() else {
            return;
        };
        let storage = ContainerStorage::persistent(dir.path(), quota());
        assert!(storage
            .upsert_container(ContainerId::new(2), "Work")
            .is_ok());
        assert!(storage
            .upsert_container(ContainerId::new(1), "Home")
            .is_ok());
        assert!(storage
            .upsert_container(ContainerId::new(2), "Work 2")
            .is_ok());
        let list = storage.containers().unwrap_or_default();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, 1);
        assert_eq!(list[1].name, "Work 2");
    }

    #[test]
    fn key_components_are_filesystem_safe() {
        let Some(origin) = origin() else {
            return;
        };
        let key = container_local_key(ContainerId::new(7), &origin);
        assert!(key.starts_with(CONTAINER_LOCAL_PREFIX));
        assert!(!key.contains('/'));
        assert!(!key.contains('\\'));
        assert!(!key.contains(".."));
    }
}
