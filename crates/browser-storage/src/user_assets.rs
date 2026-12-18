//! Local UserCSS and userscript registries.
//!
//! Each asset is one versioned JSON document under a sanitized backend
//! key. The registries only store and return source text: nothing here
//! parses, evaluates, or injects it, so a saved script can never run
//! from the storage layer.
//!
//! When a data root is configured, every read is confined to it:
//! the resolved path (after symlink resolution) must stay under the
//! canonical root, so a planted symlink cannot make the registry read
//! a file outside the browser data directory.

use std::path::PathBuf;
use std::sync::Arc;

use browser_core::ResourceLimits;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::fs_backend::FsStorageBackend;
use super::origin_store::OriginStorageError;
use super::path_safety::sanitize_component;
use super::{SchemaEnvelope, StorageBackend};

pub(crate) const USER_CSS_PREFIX: &str = "usercss-";
pub(crate) const USER_SCRIPT_PREFIX: &str = "userscript-";

const USER_CSS_KIND: &str = "usercss";
const USER_SCRIPT_KIND: &str = "userscript";
const MAX_ASSET_NAME_CHARS: usize = 128;
const RECORD_OVERHEAD_CAP: usize = 64 * 1024;

/// Which registry an asset belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UserAssetKind {
    /// UserCSS stylesheet.
    Css,
    /// Userscript source.
    Script,
}

impl UserAssetKind {
    pub(crate) const fn key_prefix(self) -> &'static str {
        match self {
            Self::Css => USER_CSS_PREFIX,
            Self::Script => USER_SCRIPT_PREFIX,
        }
    }

    pub(crate) const fn envelope_kind(self) -> &'static str {
        match self {
            Self::Css => USER_CSS_KIND,
            Self::Script => USER_SCRIPT_KIND,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Css => "UserCSS",
            Self::Script => "userscript",
        }
    }

    fn max_source_bytes(self, limits: &ResourceLimits) -> usize {
        match self {
            Self::Css => limits.max_usercss_bytes,
            Self::Script => limits.max_userscript_bytes,
        }
    }
}

/// One stored asset. `source` is inert text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserAsset {
    /// Sanitized storage id.
    pub id: String,
    /// User-visible name.
    pub name: String,
    /// Stylesheet or script source. Never executed by this crate.
    pub source: String,
    /// Whether the caller should apply it.
    pub enabled: bool,
}

/// Listing entry without the source text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserAssetMeta {
    /// Sanitized storage id.
    pub id: String,
    /// User-visible name.
    pub name: String,
    /// Whether the asset is enabled.
    pub enabled: bool,
    /// Source length in bytes.
    pub source_bytes: usize,
}

/// Registry for one asset kind over a shared backend.
#[derive(Clone)]
pub struct UserAssetRegistry {
    backend: Arc<dyn StorageBackend>,
    data_root: Option<PathBuf>,
    kind: UserAssetKind,
    max_source_bytes: usize,
}

impl UserAssetRegistry {
    /// Creates a registry over `backend`.
    ///
    /// `data_root` must be the filesystem root backing `backend` when the
    /// backend writes files; it enables read confinement. Pass `None`
    /// only for in-memory backends.
    #[must_use]
    pub fn from_shared(
        backend: Arc<dyn StorageBackend>,
        data_root: Option<PathBuf>,
        kind: UserAssetKind,
        limits: &ResourceLimits,
    ) -> Self {
        Self {
            backend,
            data_root,
            kind,
            max_source_bytes: kind.max_source_bytes(limits),
        }
    }

    /// Creates a registry rooted at `root` (the browser data directory).
    #[must_use]
    pub fn on_disk(root: impl Into<PathBuf>, kind: UserAssetKind, limits: &ResourceLimits) -> Self {
        let root = root.into();
        Self::from_shared(
            Arc::new(FsStorageBackend::new(root.clone())),
            Some(root),
            kind,
            limits,
        )
    }

    /// Asset kind served by this registry.
    #[must_use]
    pub const fn kind(&self) -> UserAssetKind {
        self.kind
    }

    /// Configured maximum source size in bytes.
    #[must_use]
    pub const fn max_source_bytes(&self) -> usize {
        self.max_source_bytes
    }

    fn key(&self, id: &str) -> String {
        format!("{}{}", self.kind.key_prefix(), sanitize_component(id))
    }

    /// Rejects paths that resolve outside the configured data root.
    fn check_confinement(&self, key: &str) -> Result<(), OriginStorageError> {
        let Some(root) = &self.data_root else {
            return Ok(());
        };
        let canonical_root = match std::fs::canonicalize(root) {
            Ok(path) => path,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                return Err(OriginStorageError::Encoding(format!(
                    "asset root {}: {err}",
                    root.display()
                )))
            }
        };
        let path = root.join(key);
        match std::fs::canonicalize(&path) {
            Ok(target) if target.starts_with(&canonical_root) => Ok(()),
            Ok(_) => Err(OriginStorageError::Encoding(format!(
                "asset path for {key} escapes the browser data directory"
            ))),
            // Missing target: the key is one sanitized component under
            // the root, so the parent is the root itself.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(OriginStorageError::Encoding(format!(
                "asset path for {key}: {err}"
            ))),
        }
    }

    fn record_cap(&self) -> usize {
        // Worst case JSON escaping of source bytes (up to 6x) plus metadata.
        self.max_source_bytes
            .saturating_mul(6)
            .saturating_add(RECORD_OVERHEAD_CAP)
    }

    fn get_by_key(&self, key: &str) -> Result<Option<UserAsset>, OriginStorageError> {
        self.check_confinement(key)?;
        let Some(bytes) = self.backend.get(key)? else {
            return Ok(None);
        };
        if bytes.len() > self.record_cap() {
            return Err(OriginStorageError::Corrupt(format!(
                "asset record under {key} exceeds the size cap"
            )));
        }
        let asset: UserAsset = decode_envelope(&bytes, self.kind.envelope_kind(), key)?;
        if asset.source.len() > self.max_source_bytes {
            return Err(OriginStorageError::Corrupt(format!(
                "asset source under {key} exceeds {} bytes",
                self.max_source_bytes
            )));
        }
        if self.key(&asset.id) != key {
            return Err(OriginStorageError::Corrupt(format!(
                "asset under {key} claims id {:?}",
                asset.id
            )));
        }
        Ok(Some(asset))
    }

    fn store(&self, asset: &UserAsset) -> Result<(), OriginStorageError> {
        if asset.source.len() > self.max_source_bytes {
            return Err(OriginStorageError::QuotaExceeded {
                scope: self.kind.label(),
                limit: self.max_source_bytes,
            });
        }
        let key = self.key(&asset.id);
        self.check_confinement(&key)?;
        let bytes = encode_envelope(self.kind.envelope_kind(), asset)?;
        if bytes.len() > self.record_cap() {
            return Err(OriginStorageError::QuotaExceeded {
                scope: self.kind.label(),
                limit: self.record_cap(),
            });
        }
        self.backend.put(&key, &bytes)?;
        Ok(())
    }

    /// Saves (or replaces) `source` under `id`, preserving the existing
    /// enabled flag. New assets start enabled.
    pub fn save(
        &self,
        id: &str,
        name: &str,
        source: &str,
    ) -> Result<UserAsset, OriginStorageError> {
        if source.len() > self.max_source_bytes {
            return Err(OriginStorageError::QuotaExceeded {
                scope: self.kind.label(),
                limit: self.max_source_bytes,
            });
        }
        let id = sanitize_component(id);
        let name = sanitize_name(name)?;
        let enabled = self.get(&id)?.is_none_or(|asset| asset.enabled);
        let asset = UserAsset {
            id,
            name,
            source: source.to_owned(),
            enabled,
        };
        self.store(&asset)?;
        Ok(asset)
    }

    /// Reads one asset by id.
    pub fn get(&self, id: &str) -> Result<Option<UserAsset>, OriginStorageError> {
        let key = self.key(id);
        self.get_by_key(&key)
    }

    /// Lists metadata for every stored asset, sorted by backend key.
    pub fn list(&self) -> Result<Vec<UserAssetMeta>, OriginStorageError> {
        let mut metas = Vec::new();
        for key in self.backend.keys()? {
            if !key.starts_with(self.kind.key_prefix()) {
                continue;
            }
            if let Some(asset) = self.get_by_key(&key)? {
                metas.push(UserAssetMeta {
                    id: asset.id,
                    name: asset.name,
                    enabled: asset.enabled,
                    source_bytes: asset.source.len(),
                });
            }
        }
        Ok(metas)
    }

    /// Toggles `id`. Returns false when no such asset exists.
    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<bool, OriginStorageError> {
        let Some(mut asset) = self.get(id)? else {
            return Ok(false);
        };
        if asset.enabled == enabled {
            return Ok(true);
        }
        asset.enabled = enabled;
        self.store(&asset)?;
        Ok(true)
    }

    /// Deletes `id`. Returns true when it existed.
    pub fn remove(&self, id: &str) -> Result<bool, OriginStorageError> {
        let key = self.key(id);
        self.check_confinement(&key)?;
        let existed = self.backend.keys()?.iter().any(|stored| stored == &key);
        self.backend.delete(&key)?;
        Ok(existed)
    }

    /// Full assets for sync export, sorted by backend key.
    pub fn export_all(&self) -> Result<Vec<UserAsset>, OriginStorageError> {
        let mut assets = Vec::new();
        for key in self.backend.keys()? {
            if !key.starts_with(self.kind.key_prefix()) {
                continue;
            }
            if let Some(asset) = self.get_by_key(&key)? {
                assets.push(asset);
            }
        }
        Ok(assets)
    }
}

fn sanitize_name(name: &str) -> Result<String, OriginStorageError> {
    let cleaned: String = name
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_ASSET_NAME_CHARS)
        .collect();
    let cleaned = cleaned.trim().to_owned();
    if cleaned.is_empty() {
        return Err(OriginStorageError::Encoding(
            "asset name is empty".to_owned(),
        ));
    }
    Ok(cleaned)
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

/// Backend key for one asset.
pub(crate) fn asset_key(kind: UserAssetKind, id: &str) -> String {
    format!("{}{}", kind.key_prefix(), sanitize_component(id))
}

/// Encodes one asset document and its backend key for sync import.
pub(crate) fn asset_document(
    kind: UserAssetKind,
    asset: &UserAsset,
) -> Result<(String, Vec<u8>), OriginStorageError> {
    let bytes = encode_envelope(kind.envelope_kind(), asset)?;
    Ok((asset_key(kind, &asset.id), bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::InMemoryStorage;

    fn css_registry(root: &std::path::Path, limits: &ResourceLimits) -> UserAssetRegistry {
        UserAssetRegistry::on_disk(root, UserAssetKind::Css, limits)
    }

    #[test]
    fn save_read_toggle_and_remove() {
        let Some(dir) = tempfile::tempdir().ok() else {
            return;
        };
        let limits = ResourceLimits::default();
        let registry = css_registry(dir.path(), &limits);
        let saved = match registry.save("site", "Site CSS", "body { color: red; }") {
            Ok(asset) => asset,
            Err(_) => return,
        };
        assert!(saved.enabled);
        assert_eq!(
            registry
                .get("site")
                .ok()
                .flatten()
                .map(|asset| asset.source),
            Some("body { color: red; }".to_owned())
        );
        assert_eq!(registry.set_enabled("site", false).ok(), Some(true));
        assert_eq!(
            registry
                .get("site")
                .ok()
                .flatten()
                .map(|asset| asset.enabled),
            Some(false)
        );
        // Saving again keeps the disabled flag.
        assert!(registry.save("site", "Site CSS", "p {}").is_ok());
        assert_eq!(
            registry
                .get("site")
                .ok()
                .flatten()
                .map(|asset| asset.enabled),
            Some(false)
        );
        assert_eq!(registry.list().ok().map(|list| list.len()), Some(1));
        assert_eq!(registry.remove("site").ok(), Some(true));
        assert_eq!(registry.remove("site").ok(), Some(false));
        assert!(registry.get("site").ok().flatten().is_none());
    }

    #[test]
    fn size_cap_is_enforced() {
        let Some(dir) = tempfile::tempdir().ok() else {
            return;
        };
        let limits = ResourceLimits {
            max_usercss_bytes: 8,
            ..ResourceLimits::default()
        };
        let registry = css_registry(dir.path(), &limits);
        assert!(registry.save("ok", "Ok", "12345678").is_ok());
        assert!(matches!(
            registry.save("too-big", "Too big", "123456789"),
            Err(OriginStorageError::QuotaExceeded { .. })
        ));
    }

    #[test]
    fn ids_are_sanitized_on_disk() {
        let Some(dir) = tempfile::tempdir().ok() else {
            return;
        };
        let limits = ResourceLimits::default();
        let registry = css_registry(dir.path(), &limits);
        let saved = match registry.save("../../evil", "Evil", "a {}") {
            Ok(asset) => asset,
            Err(_) => return,
        };
        assert!(!saved.id.contains('/'));
        assert!(!saved.id.contains(".."));
        let names = match std::fs::read_dir(dir.path()) {
            Ok(entries) => entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            Err(_) => Vec::new(),
        };
        assert_eq!(names.len(), 1);
        assert!(names[0].starts_with(USER_CSS_PREFIX));
        assert!(!names[0].contains(".."));
    }

    #[test]
    fn reserved_device_ids_are_neutralized() {
        let Some(dir) = tempfile::tempdir().ok() else {
            return;
        };
        let registry = css_registry(dir.path(), &ResourceLimits::default());
        let saved = match registry.save("CON", "Reserved", "a {}") {
            Ok(asset) => asset,
            Err(_) => return,
        };
        assert!(!super::super::path_safety::is_windows_reserved(&saved.id));
    }

    #[test]
    fn in_memory_registry_works_without_a_root() {
        let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryStorage::new());
        let registry = UserAssetRegistry::from_shared(
            backend,
            None,
            UserAssetKind::Script,
            &ResourceLimits::default(),
        );
        assert!(registry.save("script", "Script", "console.log(1);").is_ok());
        assert_eq!(
            registry
                .get("script")
                .ok()
                .flatten()
                .map(|asset| asset.name),
            Some("Script".to_owned())
        );
    }

    #[cfg(unix)]
    #[test]
    fn reads_never_follow_symlinks_outside_the_data_root() {
        let Some(dir) = tempfile::tempdir().ok() else {
            return;
        };
        let Some(outside) = tempfile::tempdir().ok() else {
            return;
        };
        let target = outside.path().join("secret");
        if std::fs::write(&target, b"{}").is_err() {
            return;
        }
        let link = dir.path().join(format!("{USER_CSS_PREFIX}escape"));
        if std::os::unix::fs::symlink(&target, &link).is_err() {
            return;
        }
        let registry = css_registry(dir.path(), &ResourceLimits::default());
        assert!(matches!(
            registry.get("escape"),
            Err(OriginStorageError::Encoding(_))
        ));
    }
}
