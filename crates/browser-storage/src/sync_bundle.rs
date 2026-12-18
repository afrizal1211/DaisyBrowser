//! Encrypted sync bundle: export, import, and atomic apply.
//!
//! Bundle format (all integers little-endian):
//!
//! ```text
//! magic "BRSYNC01" | format version u32 | Argon2 m_cost u32 |
//! t_cost u32 | p_cost u32 | salt [16] | nonce [12] | ciphertext
//! ```
//!
//! The ciphertext is ChaCha20-Poly1305 over the JSON [`SyncBundle`],
//! keyed by Argon2id (random salt) with the header as associated data.
//! The bundle carries bookmarks, per-`(container, origin)` site
//! preferences, the container list, UserCSS, and userscripts. It has no
//! field for form passwords, auth tokens, cookies, or private-mode data,
//! so those can never be exported.
//!
//! Import order is strict: total size is checked before any parsing or
//! key derivation, the AEAD tag is verified before the plaintext is
//! parsed, and storage is only touched after the whole bundle validates.

use std::collections::{BTreeMap, BTreeSet};

use argon2::{Algorithm, Argon2, Params, Version};
use browser_core::{ResourceLimits, SecretString, TabMode};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use zeroize::{Zeroize, Zeroizing};

use super::container_store::{
    parse_origin_key, registry_document, site_prefs_document, ContainerRecord, ContainerSitePrefs,
    ContainerStorage, CONTAINER_PREFS_PREFIX, CONTAINER_REGISTRY_KEY, MAX_CONTAINERS,
    MAX_CONTAINER_NAME_CHARS,
};
use super::origin_store::OriginStorageError;
use super::path_safety::sanitize_component;
use super::user_assets::{
    asset_document, UserAsset, UserAssetKind, UserAssetRegistry, USER_CSS_PREFIX,
    USER_SCRIPT_PREFIX,
};
use super::{SchemaEnvelope, StorageBackend, StorageError, StoredBookmark, KEY_BOOKMARKS};

/// Version of the plaintext bundle schema.
pub const SYNC_BUNDLE_VERSION: u32 = 1;

const MAGIC: [u8; 8] = *b"BRSYNC01";
const FORMAT_VERSION: u32 = 1;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;
const TAG_LEN: usize = 16;
const HEADER_LEN: usize = 8 + 4 + 4 + 4 + 4 + SALT_LEN + NONCE_LEN;
const M_COST: u32 = 19 * 1024;
const T_COST: u32 = 2;
const P_COST: u32 = 1;

const MAX_BOOKMARKS: usize = 5_000;
const MAX_SITE_PREFS: usize = 10_000;
const MAX_ASSETS: usize = 512;
const MAX_BOOKMARK_URL_BYTES: usize = 8_192;
const MAX_BOOKMARK_TITLE_BYTES: usize = 4_096;
const MAX_TAGS_PER_BOOKMARK: usize = 64;
const MAX_TAG_BYTES: usize = 256;
const MAX_ASSET_ID_BYTES: usize = 128;
const MAX_ASSET_NAME_CHARS: usize = 128;
const MAX_ORIGIN_KEY_BYTES: usize = 512;

/// Errors reported by encrypted sync.
#[derive(Debug, Error)]
pub enum SyncError {
    /// Input is larger than `ResourceLimits::max_sync_bundle_bytes`.
    #[error("sync bundle is {len} bytes, over the {max} byte limit")]
    Oversize {
        /// Observed size.
        len: usize,
        /// Configured maximum.
        max: usize,
    },
    /// Header, magic, version, or parameter block is malformed.
    #[error("invalid sync bundle format: {0}")]
    InvalidFormat(String),
    /// Passphrase is wrong or the ciphertext was modified.
    #[error("sync passphrase is wrong or the bundle is corrupt")]
    AuthenticationFailed,
    /// Authenticated plaintext does not satisfy the bundle schema.
    #[error("invalid sync bundle content: {0}")]
    InvalidBundle(String),
    /// A cryptographic primitive failed.
    #[error("sync cryptography failed")]
    Crypto,
    /// Private-mode data is never exported or replaced by sync.
    #[error("private-mode data is never exported or replaced by sync")]
    PrivateMode,
    /// Storage backend failure.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Apply failed and rollback was incomplete.
    #[error("sync apply failed: {cause}; rollback failed: {rollback}")]
    ApplyRollback {
        /// Original apply error.
        cause: String,
        /// Rollback errors, joined.
        rollback: String,
    },
}

impl From<OriginStorageError> for SyncError {
    fn from(err: OriginStorageError) -> Self {
        match err {
            OriginStorageError::Storage(inner) => Self::Storage(inner),
            other => Self::InvalidBundle(other.to_string()),
        }
    }
}

/// Plaintext content of one sync bundle.
///
/// Only these fields exist: private-mode storage, form passwords,
/// cookies, and auth tokens have no representation here.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncBundle {
    /// Bundle schema version ([`SYNC_BUNDLE_VERSION`]).
    pub version: u32,
    /// Saved bookmarks.
    #[serde(default)]
    pub bookmarks: Vec<StoredBookmark>,
    /// Per-container, per-origin preferences.
    #[serde(default)]
    pub site_prefs: Vec<ContainerSitePrefs>,
    /// Known container list.
    #[serde(default)]
    pub containers: Vec<ContainerRecord>,
    /// UserCSS stylesheets.
    #[serde(default)]
    pub usercss: Vec<UserAsset>,
    /// Userscript sources.
    #[serde(default)]
    pub userscripts: Vec<UserAsset>,
}

impl Default for SyncBundle {
    fn default() -> Self {
        Self {
            version: SYNC_BUNDLE_VERSION,
            bookmarks: Vec::new(),
            site_prefs: Vec::new(),
            containers: Vec::new(),
            usercss: Vec::new(),
            userscripts: Vec::new(),
        }
    }
}

impl SyncBundle {
    /// Collects syncable data from normal-mode stores.
    ///
    /// # Errors
    /// Returns [`SyncError::PrivateMode`] for private storage (its data
    /// must never leave RAM), and storage errors unchanged.
    pub fn capture(
        containers: &ContainerStorage,
        usercss: &UserAssetRegistry,
        userscripts: &UserAssetRegistry,
        bookmarks: Vec<StoredBookmark>,
    ) -> Result<Self, SyncError> {
        if containers.mode() != TabMode::Normal {
            return Err(SyncError::PrivateMode);
        }
        if usercss.kind() != UserAssetKind::Css || userscripts.kind() != UserAssetKind::Script {
            return Err(SyncError::InvalidBundle(
                "asset registries have the wrong kind".to_owned(),
            ));
        }
        Ok(Self {
            version: SYNC_BUNDLE_VERSION,
            bookmarks,
            site_prefs: containers.export_site_prefs()?,
            containers: containers.containers()?,
            usercss: usercss.export_all()?,
            userscripts: userscripts.export_all()?,
        })
    }
}

fn invalid(reason: &str) -> SyncError {
    SyncError::InvalidFormat(reason.to_owned())
}

fn argon2_params() -> Result<Params, SyncError> {
    Params::new(M_COST, T_COST, P_COST, Some(KEY_LEN)).map_err(|_| SyncError::Crypto)
}

fn derive_key(passphrase: &SecretString, salt: &[u8]) -> Result<[u8; KEY_LEN], SyncError> {
    let params = argon2_params()?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = [0u8; KEY_LEN];
    if argon
        .hash_password_into(passphrase.expose().as_bytes(), salt, &mut key)
        .is_err()
    {
        key.zeroize();
        return Err(SyncError::Crypto);
    }
    Ok(key)
}

fn build_header(salt: &[u8; SALT_LEN], nonce: &[u8; NONCE_LEN]) -> Vec<u8> {
    let mut header = Vec::with_capacity(HEADER_LEN);
    header.extend_from_slice(&MAGIC);
    header.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    header.extend_from_slice(&M_COST.to_le_bytes());
    header.extend_from_slice(&T_COST.to_le_bytes());
    header.extend_from_slice(&P_COST.to_le_bytes());
    header.extend_from_slice(salt);
    header.extend_from_slice(nonce);
    header
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, SyncError> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| invalid("header offset overflow"))?;
    let slice = bytes
        .get(offset..end)
        .ok_or_else(|| invalid("truncated header"))?;
    let mut raw = [0u8; 4];
    raw.copy_from_slice(slice);
    Ok(u32::from_le_bytes(raw))
}

/// Encrypts `bundle` into a self-describing sync file.
///
/// # Errors
/// Returns [`SyncError::Oversize`] when the result would exceed
/// `limits.max_sync_bundle_bytes`, and [`SyncError::InvalidBundle`] when
/// the content fails validation.
pub fn export_bundle(
    passphrase: &SecretString,
    bundle: &SyncBundle,
    limits: &ResourceLimits,
) -> Result<Vec<u8>, SyncError> {
    validate_bundle(bundle, limits)?;
    let plaintext = Zeroizing::new(
        serde_json::to_vec(bundle)
            .map_err(|err| SyncError::InvalidBundle(format!("serialize: {err}")))?,
    );
    let projected = plaintext
        .len()
        .saturating_add(HEADER_LEN)
        .saturating_add(TAG_LEN);
    if projected > limits.max_sync_bundle_bytes {
        return Err(SyncError::Oversize {
            len: projected,
            max: limits.max_sync_bundle_bytes,
        });
    }

    let mut salt = [0u8; SALT_LEN];
    rand::fill(&mut salt);
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rand::fill(&mut nonce_bytes);
    let header = build_header(&salt, &nonce_bytes);
    let nonce: &Nonce = (&nonce_bytes[..])
        .try_into()
        .map_err(|_| SyncError::Crypto)?;

    let mut key = derive_key(passphrase, &salt)?;
    let cipher = match ChaCha20Poly1305::new_from_slice(&key) {
        Ok(cipher) => cipher,
        Err(_) => {
            key.zeroize();
            return Err(SyncError::Crypto);
        }
    };
    let encrypted = cipher.encrypt(
        nonce,
        Payload {
            msg: plaintext.as_slice(),
            aad: header.as_slice(),
        },
    );
    key.zeroize();
    let ciphertext = encrypted.map_err(|_| SyncError::Crypto)?;

    let mut out = header;
    out.extend_from_slice(&ciphertext);
    if out.len() > limits.max_sync_bundle_bytes {
        return Err(SyncError::Oversize {
            len: out.len(),
            max: limits.max_sync_bundle_bytes,
        });
    }
    Ok(out)
}

/// Decrypts and validates a sync file.
///
/// Size is checked before parsing, and the AEAD tag is verified before
/// the plaintext is deserialized.
///
/// # Errors
/// Returns [`SyncError::Oversize`] for input over the limit,
/// [`SyncError::InvalidFormat`] for a malformed header,
/// [`SyncError::AuthenticationFailed`] for a wrong passphrase or
/// tampered ciphertext, and [`SyncError::InvalidBundle`] for invalid
/// authenticated content.
pub fn import_bundle(
    passphrase: &SecretString,
    bytes: &[u8],
    limits: &ResourceLimits,
) -> Result<SyncBundle, SyncError> {
    if bytes.len() > limits.max_sync_bundle_bytes {
        return Err(SyncError::Oversize {
            len: bytes.len(),
            max: limits.max_sync_bundle_bytes,
        });
    }
    if bytes.len() < HEADER_LEN + TAG_LEN {
        return Err(invalid("bundle is too short"));
    }
    let magic = bytes
        .get(..MAGIC.len())
        .ok_or_else(|| invalid("missing magic"))?;
    if magic != &MAGIC[..] {
        return Err(invalid("bad magic"));
    }
    let version = read_u32(bytes, 8)?;
    if version != FORMAT_VERSION {
        return Err(invalid("unsupported format version"));
    }
    let m_cost = read_u32(bytes, 12)?;
    let t_cost = read_u32(bytes, 16)?;
    let p_cost = read_u32(bytes, 20)?;
    if (m_cost, t_cost, p_cost) != (M_COST, T_COST, P_COST) {
        return Err(invalid("unsupported key-derivation parameters"));
    }
    let salt = bytes
        .get(24..24 + SALT_LEN)
        .ok_or_else(|| invalid("truncated salt"))?;
    let nonce_bytes = bytes
        .get(24 + SALT_LEN..HEADER_LEN)
        .ok_or_else(|| invalid("truncated nonce"))?;
    let header = bytes
        .get(..HEADER_LEN)
        .ok_or_else(|| invalid("truncated header"))?;
    let ciphertext = bytes
        .get(HEADER_LEN..)
        .ok_or_else(|| invalid("missing ciphertext"))?;
    let nonce: &Nonce = nonce_bytes
        .try_into()
        .map_err(|_| invalid("bad nonce length"))?;

    let mut key = derive_key(passphrase, salt)?;
    let cipher = match ChaCha20Poly1305::new_from_slice(&key) {
        Ok(cipher) => cipher,
        Err(_) => {
            key.zeroize();
            return Err(SyncError::Crypto);
        }
    };
    let decrypted = cipher.decrypt(
        nonce,
        Payload {
            msg: ciphertext,
            aad: header,
        },
    );
    key.zeroize();
    let plaintext = Zeroizing::new(decrypted.map_err(|_| SyncError::AuthenticationFailed)?);
    if plaintext.len() > limits.max_sync_bundle_bytes {
        return Err(SyncError::Oversize {
            len: plaintext.len(),
            max: limits.max_sync_bundle_bytes,
        });
    }
    let bundle: SyncBundle = serde_json::from_slice(&plaintext)
        .map_err(|err| SyncError::InvalidBundle(format!("not a bundle: {err}")))?;
    validate_bundle(&bundle, limits)?;
    Ok(bundle)
}

fn validate_bundle(bundle: &SyncBundle, limits: &ResourceLimits) -> Result<(), SyncError> {
    if bundle.version != SYNC_BUNDLE_VERSION {
        return Err(SyncError::InvalidBundle(format!(
            "unsupported bundle version {}",
            bundle.version
        )));
    }
    if bundle.bookmarks.len() > MAX_BOOKMARKS {
        return Err(SyncError::InvalidBundle("too many bookmarks".to_owned()));
    }
    for bookmark in &bundle.bookmarks {
        if bookmark.url.len() > MAX_BOOKMARK_URL_BYTES
            || bookmark.title.len() > MAX_BOOKMARK_TITLE_BYTES
            || bookmark.tags.len() > MAX_TAGS_PER_BOOKMARK
            || bookmark.tags.iter().any(|tag| tag.len() > MAX_TAG_BYTES)
        {
            return Err(SyncError::InvalidBundle(
                "bookmark field exceeds its limit".to_owned(),
            ));
        }
    }
    if bundle.site_prefs.len() > MAX_SITE_PREFS {
        return Err(SyncError::InvalidBundle("too many site prefs".to_owned()));
    }
    let mut prefs_keys = BTreeSet::new();
    for entry in &bundle.site_prefs {
        if entry.origin.len() > MAX_ORIGIN_KEY_BYTES {
            return Err(SyncError::InvalidBundle("origin key too long".to_owned()));
        }
        parse_origin_key(&entry.origin)?;
        if !prefs_keys.insert((entry.container_id, entry.origin.clone())) {
            return Err(SyncError::InvalidBundle(
                "duplicate site-prefs entry".to_owned(),
            ));
        }
    }
    if bundle.containers.len() > MAX_CONTAINERS {
        return Err(SyncError::InvalidBundle("too many containers".to_owned()));
    }
    let mut container_ids = BTreeSet::new();
    for container in &bundle.containers {
        if !container_ids.insert(container.id) {
            return Err(SyncError::InvalidBundle(
                "duplicate container id".to_owned(),
            ));
        }
        if container.name.is_empty()
            || container.name.chars().count() > MAX_CONTAINER_NAME_CHARS
            || container.name.chars().any(char::is_control)
        {
            return Err(SyncError::InvalidBundle(
                "invalid container name".to_owned(),
            ));
        }
    }
    if bundle.usercss.len() > MAX_ASSETS || bundle.userscripts.len() > MAX_ASSETS {
        return Err(SyncError::InvalidBundle("too many assets".to_owned()));
    }
    let mut css_ids = BTreeSet::new();
    for asset in &bundle.usercss {
        validate_asset(asset, limits.max_usercss_bytes, "UserCSS")?;
        if !css_ids.insert(asset.id.clone()) {
            return Err(SyncError::InvalidBundle("duplicate UserCSS id".to_owned()));
        }
    }
    let mut script_ids = BTreeSet::new();
    for asset in &bundle.userscripts {
        validate_asset(asset, limits.max_userscript_bytes, "userscript")?;
        if !script_ids.insert(asset.id.clone()) {
            return Err(SyncError::InvalidBundle(
                "duplicate userscript id".to_owned(),
            ));
        }
    }
    Ok(())
}

fn validate_asset(asset: &UserAsset, max_source: usize, label: &str) -> Result<(), SyncError> {
    if asset.source.len() > max_source {
        return Err(SyncError::InvalidBundle(format!(
            "{label} source exceeds {max_source} bytes"
        )));
    }
    if asset.id.is_empty()
        || asset.id.len() > MAX_ASSET_ID_BYTES
        || sanitize_component(&asset.id) != asset.id
    {
        return Err(SyncError::InvalidBundle(format!("{label} id is invalid")));
    }
    if asset.name.is_empty()
        || asset.name.chars().count() > MAX_ASSET_NAME_CHARS
        || asset.name.chars().any(char::is_control)
    {
        return Err(SyncError::InvalidBundle(format!("{label} name is invalid")));
    }
    Ok(())
}

fn is_sync_owned_key(key: &str) -> bool {
    key == KEY_BOOKMARKS
        || key == CONTAINER_REGISTRY_KEY
        || key.starts_with(CONTAINER_PREFS_PREFIX)
        || key.starts_with(USER_CSS_PREFIX)
        || key.starts_with(USER_SCRIPT_PREFIX)
}

fn bundle_writes(bundle: &SyncBundle) -> Result<BTreeMap<String, Vec<u8>>, SyncError> {
    let mut writes = BTreeMap::new();

    let bookmarks_payload = serde_json::to_vec(&bundle.bookmarks)
        .map_err(|err| SyncError::InvalidBundle(format!("bookmarks: {err}")))?;
    let bookmarks = serde_json::to_vec(&SchemaEnvelope::new("bookmarks", bookmarks_payload))
        .map_err(|err| SyncError::InvalidBundle(format!("bookmarks envelope: {err}")))?;
    writes.insert(KEY_BOOKMARKS.to_owned(), bookmarks);

    writes.insert(
        CONTAINER_REGISTRY_KEY.to_owned(),
        registry_document(&bundle.containers)?,
    );
    for entry in &bundle.site_prefs {
        let (key, bytes) = site_prefs_document(entry)?;
        writes.insert(key, bytes);
    }
    for asset in &bundle.usercss {
        let (key, bytes) = asset_document(UserAssetKind::Css, asset)?;
        writes.insert(key, bytes);
    }
    for asset in &bundle.userscripts {
        let (key, bytes) = asset_document(UserAssetKind::Script, asset)?;
        writes.insert(key, bytes);
    }
    Ok(writes)
}

/// Applies an authenticated bundle to `backend`, replacing the syncable
/// sections (bookmarks, site prefs, container list, UserCSS, userscripts)
/// as one unit.
///
/// Every affected key is snapshotted first; on any backend error the old
/// values are restored, so a failed apply leaves previous data intact.
/// A process crash in the middle of the write window is the one case
/// rollback cannot cover.
///
/// # Errors
/// Returns [`SyncError::PrivateMode`] for private mode, and never touches
/// `backend` in that case.
pub fn apply_bundle(
    backend: &dyn StorageBackend,
    mode: TabMode,
    bundle: &SyncBundle,
    limits: &ResourceLimits,
) -> Result<(), SyncError> {
    if mode != TabMode::Normal {
        return Err(SyncError::PrivateMode);
    }
    validate_bundle(bundle, limits)?;
    let writes = bundle_writes(bundle)?;

    let mut owned = BTreeSet::new();
    for key in backend.keys()? {
        if is_sync_owned_key(&key) {
            owned.insert(key);
        }
    }
    let mut planned: BTreeSet<String> = owned.clone();
    planned.extend(writes.keys().cloned());

    let mut old: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();
    for key in &planned {
        let value = backend.get(key)?;
        if let Some(bytes) = &value {
            if bytes.len() > limits.max_sync_bundle_bytes {
                return Err(SyncError::Oversize {
                    len: bytes.len(),
                    max: limits.max_sync_bundle_bytes,
                });
            }
        }
        old.insert(key.clone(), value);
    }

    let apply_result: Result<(), StorageError> = (|| {
        for (key, value) in &writes {
            backend.put(key, value)?;
        }
        for key in &owned {
            if !writes.contains_key(key) {
                backend.delete(key)?;
            }
        }
        Ok(())
    })();

    if let Err(cause) = apply_result {
        let mut rollback_failures = Vec::new();
        for key in &planned {
            let outcome = match old.get(key) {
                Some(Some(value)) => backend.put(key, value),
                Some(None) => backend.delete(key),
                None => Ok(()),
            };
            if let Err(err) = outcome {
                rollback_failures.push(format!("{key}: {err}"));
            }
        }
        if rollback_failures.is_empty() {
            return Err(SyncError::Storage(cause));
        }
        return Err(SyncError::ApplyRollback {
            cause: cause.to_string(),
            rollback: rollback_failures.join("; "),
        });
    }
    Ok(())
}

/// Decrypts, validates, and applies a bundle. Authentication happens
/// before any storage access.
pub fn import_and_apply(
    passphrase: &SecretString,
    bytes: &[u8],
    limits: &ResourceLimits,
    backend: &dyn StorageBackend,
    mode: TabMode,
) -> Result<SyncBundle, SyncError> {
    let bundle = import_bundle(passphrase, bytes, limits)?;
    apply_bundle(backend, mode, &bundle, limits)?;
    Ok(bundle)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use browser_core::{ContainerId, Origin, SitePrefs};
    use serde_json::Value;

    use super::*;
    use crate::container_store::StoredSitePrefs;
    use crate::fs_backend::FsStorageBackend;
    use crate::json_store::JsonStore;
    use crate::origin_store::StorageQuota;
    use crate::user_assets::asset_key;
    use crate::InMemoryStorage;

    fn passphrase(text: &str) -> SecretString {
        SecretString::new(text)
    }

    fn origin() -> Option<Origin> {
        Origin::from_url(&browser_core::Url::parse("https://example.com/page").ok()?)
    }

    fn sample_bundle() -> SyncBundle {
        SyncBundle {
            version: SYNC_BUNDLE_VERSION,
            bookmarks: vec![StoredBookmark {
                title: "Example".to_owned(),
                url: "https://example.com/".to_owned(),
                created_at_unix_ms: 7,
                tags: vec!["tag".to_owned()],
            }],
            site_prefs: vec![ContainerSitePrefs {
                container_id: 1,
                origin: "https://example.com:443".to_owned(),
                prefs: StoredSitePrefs::from(&SitePrefs {
                    js_enabled: false,
                    zoom_override: Some(150.0),
                    ..SitePrefs::default()
                }),
            }],
            containers: vec![ContainerRecord {
                id: 1,
                name: "Work".to_owned(),
            }],
            usercss: vec![UserAsset {
                id: "style-a".to_owned(),
                name: "Style A".to_owned(),
                source: "body { color: red; }".to_owned(),
                enabled: true,
            }],
            userscripts: vec![UserAsset {
                id: "script-a".to_owned(),
                name: "Script A".to_owned(),
                source: "console.log(1);".to_owned(),
                enabled: false,
            }],
        }
    }

    fn roundtrip(bundle: &SyncBundle, limits: &ResourceLimits) -> Option<SyncBundle> {
        let bytes = export_bundle(&passphrase("correct horse"), bundle, limits).ok()?;
        import_bundle(&passphrase("correct horse"), &bytes, limits).ok()
    }

    #[test]
    fn bundle_roundtrips_and_has_no_secret_fields() {
        let limits = ResourceLimits::default();
        let bundle = sample_bundle();
        let imported = roundtrip(&bundle, &limits);
        assert_eq!(imported.as_ref(), Some(&bundle));
        let json = match serde_json::to_value(&bundle) {
            Ok(value) => value,
            Err(_) => return,
        };
        let object = match &json {
            Value::Object(object) => object,
            _ => return,
        };
        for field in ["password", "token", "cookie", "secret", "private"] {
            assert!(!object.contains_key(field));
        }
        // Whole plaintext schema contains only the documented sections.
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "bookmarks",
                "containers",
                "site_prefs",
                "usercss",
                "userscripts",
                "version"
            ]
        );
    }

    #[test]
    fn wrong_passphrase_leaves_existing_data_intact() {
        let backend = InMemoryStorage::new();
        assert!(StorageBackend::put(&backend, KEY_BOOKMARKS, b"old").is_ok());
        let limits = ResourceLimits::default();
        let bundle = sample_bundle();
        let Ok(bytes) = export_bundle(&passphrase("right"), &bundle, &limits) else {
            return;
        };
        let result = import_and_apply(
            &passphrase("wrong"),
            &bytes,
            &limits,
            &backend,
            TabMode::Normal,
        );
        assert!(matches!(result, Err(SyncError::AuthenticationFailed)));
        assert_eq!(
            StorageBackend::get(&backend, KEY_BOOKMARKS).ok().flatten(),
            Some(b"old".to_vec())
        );
        assert_eq!(
            StorageBackend::get(&backend, CONTAINER_REGISTRY_KEY)
                .ok()
                .flatten(),
            None
        );
    }

    #[test]
    fn corrupt_and_oversize_bundles_are_rejected() {
        let limits = ResourceLimits::default();
        let bundle = sample_bundle();
        let Ok(mut bytes) = export_bundle(&passphrase("pw"), &bundle, &limits) else {
            return;
        };
        let last = bytes.len().saturating_sub(1);
        if let Some(byte) = bytes.get_mut(last) {
            *byte ^= 0xff;
        }
        assert!(matches!(
            import_bundle(&passphrase("pw"), &bytes, &limits),
            Err(SyncError::AuthenticationFailed)
        ));

        // Tampered key-derivation parameters fail before any KDF work.
        let Ok(mut bytes) = export_bundle(&passphrase("pw"), &bundle, &limits) else {
            return;
        };
        if let Some(byte) = bytes.get_mut(12) {
            *byte = byte.wrapping_add(1);
        }
        assert!(matches!(
            import_bundle(&passphrase("pw"), &bytes, &limits),
            Err(SyncError::InvalidFormat(_))
        ));

        // Oversize is checked before the header is even parsed.
        let tiny = ResourceLimits {
            max_sync_bundle_bytes: 16,
            ..ResourceLimits::default()
        };
        assert!(matches!(
            import_bundle(&passphrase("pw"), &[0u8; 64], &tiny),
            Err(SyncError::Oversize { .. })
        ));
        assert!(matches!(
            export_bundle(&passphrase("pw"), &bundle, &tiny),
            Err(SyncError::Oversize { .. })
        ));
    }

    #[test]
    fn private_data_is_never_exported_or_replaced() {
        let limits = ResourceLimits::default();
        let Some(origin) = origin() else {
            return;
        };
        let private = ContainerStorage::private(StorageQuota::default());
        assert!(private
            .set(ContainerId::DEFAULT, &origin, "secret", "private-canary")
            .is_ok());
        assert!(private
            .set_site_prefs(ContainerId::DEFAULT, &origin, &SitePrefs::default())
            .is_ok());
        let private_backend = Arc::clone(private.backend());

        let Ok(usercss) = tempfile::tempdir() else {
            return;
        };
        let css = UserAssetRegistry::on_disk(usercss.path(), UserAssetKind::Css, &limits);
        let scripts = UserAssetRegistry::on_disk(usercss.path(), UserAssetKind::Script, &limits);
        assert!(matches!(
            SyncBundle::capture(&private, &css, &scripts, Vec::new()),
            Err(SyncError::PrivateMode)
        ));

        let bundle = sample_bundle();
        assert!(matches!(
            apply_bundle(&*private_backend, TabMode::Private, &bundle, &limits),
            Err(SyncError::PrivateMode)
        ));
        assert_eq!(
            private
                .get(ContainerId::DEFAULT, &origin, "secret")
                .ok()
                .flatten()
                .as_deref(),
            Some("private-canary")
        );

        // A normal export never carries the private canary.
        let Ok(normal_dir) = tempfile::tempdir() else {
            return;
        };
        let normal = ContainerStorage::persistent(normal_dir.path(), StorageQuota::default());
        let css = UserAssetRegistry::on_disk(normal_dir.path(), UserAssetKind::Css, &limits);
        let scripts = UserAssetRegistry::on_disk(normal_dir.path(), UserAssetKind::Script, &limits);
        let Ok(normal_bundle) = SyncBundle::capture(&normal, &css, &scripts, Vec::new()) else {
            return;
        };
        let Ok(bytes) = export_bundle(&passphrase("pw"), &normal_bundle, &limits) else {
            return;
        };
        let Ok(imported) = import_bundle(&passphrase("pw"), &bytes, &limits) else {
            return;
        };
        let Ok(json) = serde_json::to_string(&imported) else {
            return;
        };
        assert!(!json.contains("private-canary"));
    }

    #[derive(Default)]
    struct FlakyBackend {
        inner: InMemoryStorage,
        fail_key: Mutex<Option<String>>,
    }

    impl FlakyBackend {
        fn fail_on(&self, key: &str) {
            if let Ok(mut guard) = self.fail_key.lock() {
                *guard = Some(key.to_owned());
            }
        }
    }

    impl StorageBackend for FlakyBackend {
        fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
            StorageBackend::get(&self.inner, key)
        }

        fn put(&self, key: &str, value: &[u8]) -> Result<(), StorageError> {
            let should_fail = match self.fail_key.lock() {
                Ok(mut guard) => {
                    if guard.as_deref() == Some(key) {
                        *guard = None;
                        true
                    } else {
                        false
                    }
                }
                Err(_) => false,
            };
            if should_fail {
                return Err(StorageError::Backend("injected failure".to_owned()));
            }
            StorageBackend::put(&self.inner, key, value)
        }

        fn delete(&self, key: &str) -> Result<(), StorageError> {
            StorageBackend::delete(&self.inner, key)
        }

        fn keys(&self) -> Result<Vec<String>, StorageError> {
            StorageBackend::keys(&self.inner)
        }
    }

    #[test]
    fn failed_apply_rolls_back_previous_data() {
        let limits = ResourceLimits::default();
        let backend = FlakyBackend::default();
        assert!(StorageBackend::put(&backend, KEY_BOOKMARKS, b"old").is_ok());
        let bundle = sample_bundle();
        let failing = asset_key(UserAssetKind::Script, &bundle.userscripts[0].id);
        backend.fail_on(&failing);

        assert!(matches!(
            apply_bundle(&backend, TabMode::Normal, &bundle, &limits),
            Err(SyncError::Storage(_))
        ));
        assert_eq!(
            StorageBackend::get(&backend, KEY_BOOKMARKS).ok().flatten(),
            Some(b"old".to_vec())
        );
        assert_eq!(
            StorageBackend::get(&backend, CONTAINER_REGISTRY_KEY)
                .ok()
                .flatten(),
            None
        );
    }

    #[test]
    fn full_roundtrip_through_stores_and_apply() {
        let limits = ResourceLimits::default();
        let Some(source_dir) = tempfile::tempdir().ok() else {
            return;
        };
        let Some(target_dir) = tempfile::tempdir().ok() else {
            return;
        };
        let Some(origin) = origin() else {
            return;
        };
        let source_backend: Arc<dyn StorageBackend> =
            Arc::new(FsStorageBackend::new(source_dir.path()));
        let containers = ContainerStorage::from_shared(
            Arc::clone(&source_backend),
            TabMode::Normal,
            StorageQuota::default(),
        );
        let css = UserAssetRegistry::from_shared(
            Arc::clone(&source_backend),
            Some(source_dir.path().to_path_buf()),
            UserAssetKind::Css,
            &limits,
        );
        let scripts = UserAssetRegistry::from_shared(
            Arc::clone(&source_backend),
            Some(source_dir.path().to_path_buf()),
            UserAssetKind::Script,
            &limits,
        );

        let prefs = SitePrefs {
            blocker_enabled: false,
            zoom_override: Some(125.0),
            ..SitePrefs::default()
        };
        assert!(containers
            .set_site_prefs(ContainerId::new(3), &origin, &prefs)
            .is_ok());
        assert!(containers
            .upsert_container(ContainerId::new(3), "Work")
            .is_ok());
        assert!(css.save("style-a", "Style A", "body {}").is_ok());
        assert!(scripts.save("script-a", "Script A", "void 0;").is_ok());

        let bookmarks = vec![StoredBookmark {
            title: "Example".to_owned(),
            url: "https://example.com/".to_owned(),
            created_at_unix_ms: 9,
            tags: Vec::new(),
        }];
        let Ok(bundle) = SyncBundle::capture(&containers, &css, &scripts, bookmarks) else {
            return;
        };
        let Ok(bytes) = export_bundle(&passphrase("pw"), &bundle, &limits) else {
            return;
        };
        let Ok(imported) = import_bundle(&passphrase("pw"), &bytes, &limits) else {
            return;
        };
        assert_eq!(imported, bundle);

        let target_backend: Arc<dyn StorageBackend> =
            Arc::new(FsStorageBackend::new(target_dir.path()));
        // Pre-existing syncable data must be replaced, not merged.
        let stale = ContainerStorage::from_shared(
            Arc::clone(&target_backend),
            TabMode::Normal,
            StorageQuota::default(),
        );
        if let Ok(url) = browser_core::Url::parse("https://stale.test/") {
            if let Some(other) = Origin::from_url(&url) {
                assert!(stale
                    .set_site_prefs(ContainerId::new(9), &other, &SitePrefs::default())
                    .is_ok());
            }
        }
        assert!(apply_bundle(&*target_backend, TabMode::Normal, &imported, &limits).is_ok());

        let target_containers = ContainerStorage::from_shared(
            Arc::clone(&target_backend),
            TabMode::Normal,
            StorageQuota::default(),
        );
        assert_eq!(
            target_containers
                .site_prefs(ContainerId::new(3), &origin)
                .ok(),
            Some(prefs)
        );
        let exported = target_containers.export_site_prefs().unwrap_or_default();
        assert_eq!(exported.len(), 1);

        let target_css = UserAssetRegistry::from_shared(
            Arc::clone(&target_backend),
            Some(target_dir.path().to_path_buf()),
            UserAssetKind::Css,
            &limits,
        );
        assert_eq!(
            target_css
                .get("style-a")
                .ok()
                .flatten()
                .map(|asset| asset.name),
            Some("Style A".to_owned())
        );
        let bookmarks = JsonStore::new(FsStorageBackend::new(target_dir.path()))
            .load_bookmarks()
            .ok();
        assert_eq!(bookmarks.map(|list| list.len()), Some(1));
    }
}
