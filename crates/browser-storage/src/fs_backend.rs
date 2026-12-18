//! Disk-backed [`StorageBackend`] with atomic writes.
//!
//! Write protocol per key:
//! 1. Create `{key}.tmp-{pid}-{counter}` in the destination directory.
//! 2. Write the full payload to the temp file.
//! 3. `sync_all` the temp file, then drop (close) it.
//! 4. `rename` the temp file over the destination.
//!
//! The rename is the atomic commit point, so a crash mid-write can
//! never leave a truncated destination file (at most a stale `.tmp-*`
//! file, which [`FsStorageBackend::keys`] hides). On Windows,
//! `std::fs::rename` also replaces an existing destination, and the
//! temp file is closed before the rename, so the same protocol holds.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{StorageBackend, StorageError};

/// Default per-file size cap in bytes.
pub const DEFAULT_MAX_FILE_BYTES: usize = 16 * 1024 * 1024;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

fn create_private_root(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
    }
}

fn create_private_temp(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Age after which another process's temp file is considered stale.
const STALE_TEMP_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// File-backed key/value store rooted at one directory.
pub struct FsStorageBackend {
    root: PathBuf,
    max_file_bytes: usize,
}

impl FsStorageBackend {
    /// Creates a backend rooted at `root` with [`DEFAULT_MAX_FILE_BYTES`].
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_max_file_bytes(root, DEFAULT_MAX_FILE_BYTES)
    }

    /// Creates a backend with an explicit per-file size cap.
    #[must_use]
    pub fn with_max_file_bytes(root: impl Into<PathBuf>, max_file_bytes: usize) -> Self {
        Self {
            root: root.into(),
            max_file_bytes,
        }
    }

    /// Directory holding the stored files.
    #[must_use]
    pub fn root(&self) -> &PathBuf {
        &self.root
    }

    /// Per-file size cap in bytes.
    #[must_use]
    pub fn max_file_bytes(&self) -> usize {
        self.max_file_bytes
    }

    fn path_for(&self, key: &str) -> PathBuf {
        self.root.join(key)
    }

    fn temp_path_for(&self, key: &str) -> PathBuf {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        self.root
            .join(format!("{key}.tmp-{}-{counter}", std::process::id()))
    }

    /// Removes leftover `*.tmp-*` files from crashed writers and
    /// returns how many were removed.
    ///
    /// Temp files belonging to the current process are never touched
    /// (they may be active writes); other processes' files must be
    /// older than one hour. Committed destination files are never
    /// touched, so this is safe to run at startup.
    ///
    /// # Errors
    /// Returns [`StorageError::Backend`] when the directory cannot be
    /// listed or a stale file cannot be removed.
    pub fn recover_temp_files(&self) -> Result<usize, StorageError> {
        self.recover_temp_files_older_than(STALE_TEMP_AGE)
    }

    fn recover_temp_files_older_than(
        &self,
        min_age: std::time::Duration,
    ) -> Result<usize, StorageError> {
        let entries = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(backend_err("list directory failed", err)),
        };
        let own_pid = std::process::id();
        let mut removed = 0;
        for entry in entries {
            let entry = entry.map_err(|err| backend_err("read directory entry failed", err))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some((_base, suffix)) = name.split_once(".tmp-") else {
                continue;
            };
            let Some(pid) = suffix
                .split('-')
                .next()
                .and_then(|pid| pid.parse::<u32>().ok())
            else {
                continue;
            };
            if pid == own_pid {
                continue;
            }
            match entry.file_type() {
                Ok(file_type) if file_type.is_file() => {}
                _ => continue,
            }
            let modified = match entry.metadata().and_then(|meta| meta.modified()) {
                Ok(modified) => modified,
                Err(_) => continue, // Unknown timestamp: leave it alone.
            };
            let age = match std::time::SystemTime::now().duration_since(modified) {
                Ok(age) => age,
                Err(_) => continue, // Future timestamp (clock skew): leave it.
            };
            if age < min_age {
                continue;
            }
            match std::fs::remove_file(entry.path()) {
                Ok(()) => removed += 1,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(backend_err("remove stale temp file failed", err)),
            }
        }
        Ok(removed)
    }
}

fn validate_key(key: &str) -> Result<(), StorageError> {
    let invalid = || StorageError::Backend(format!("invalid storage key: {key}"));
    if key.is_empty()
        || key == "."
        || key == ".."
        || key.starts_with('.')
        || key.contains('/')
        || key.contains('\\')
        || key.contains('\0')
        || key.contains("..")
    {
        return Err(invalid());
    }
    Ok(())
}

fn backend_err(context: &str, err: std::io::Error) -> StorageError {
    StorageError::Backend(format!("{context}: {err}"))
}

impl StorageBackend for FsStorageBackend {
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StorageError> {
        validate_key(key)?;
        let path = self.path_for(key);
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(backend_err("metadata failed", err)),
        };
        if metadata.len() > self.max_file_bytes as u64 {
            return Err(StorageError::Backend(format!(
                "stored file for key {key} exceeds max_file_bytes"
            )));
        }
        let bytes = std::fs::read(&path).map_err(|err| backend_err("read failed", err))?;
        // Re-check after read: the file may have grown since metadata.
        if bytes.len() > self.max_file_bytes {
            return Err(StorageError::Backend(format!(
                "stored file for key {key} exceeds max_file_bytes"
            )));
        }
        Ok(Some(bytes))
    }

    fn put(&self, key: &str, value: &[u8]) -> Result<(), StorageError> {
        validate_key(key)?;
        if value.len() > self.max_file_bytes {
            return Err(StorageError::Backend(format!(
                "stored file for key {key} exceeds max_file_bytes"
            )));
        }
        create_private_root(&self.root)
            .map_err(|err| backend_err("create root directory failed", err))?;

        let mut temp_path = self.temp_path_for(key);
        let mut file = None;
        for _attempt in 0..8 {
            match create_private_temp(&temp_path) {
                Ok(opened) => {
                    file = Some(opened);
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    temp_path = self.temp_path_for(key);
                }
                Err(err) => return Err(backend_err("create temp file failed", err)),
            }
        }
        let Some(mut file) = file else {
            return Err(StorageError::Backend(
                "could not allocate a unique temp file".to_owned(),
            ));
        };

        use std::io::Write;
        if let Err(err) = file.write_all(value) {
            drop(file);
            if std::fs::remove_file(&temp_path).is_err() {
                // Best-effort temp cleanup only.
            }
            return Err(backend_err("write temp file failed", err));
        }
        if let Err(err) = file.sync_all() {
            drop(file);
            if std::fs::remove_file(&temp_path).is_err() {
                // Best-effort temp cleanup only.
            }
            return Err(backend_err("sync temp file failed", err));
        }
        drop(file);

        // Atomic commit point: rename over the destination. On POSIX
        // rename atomically replaces it; Windows std rename replaces
        // the destination too.
        let dest = self.path_for(key);
        if let Err(err) = std::fs::rename(&temp_path, &dest) {
            if std::fs::remove_file(&temp_path).is_err() {
                // Best-effort temp cleanup only.
            }
            return Err(backend_err("rename temp file failed", err));
        }
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<(), StorageError> {
        validate_key(key)?;
        match std::fs::remove_file(self.path_for(key)) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(backend_err("delete failed", err)),
        }
    }

    fn keys(&self) -> Result<Vec<String>, StorageError> {
        let entries = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Vec::new());
            }
            Err(err) => return Err(backend_err("list directory failed", err)),
        };
        let mut keys = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|err| backend_err("read directory entry failed", err))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.contains(".tmp-") {
                continue;
            }
            if validate_key(&name).is_ok() {
                keys.push(name);
            }
        }
        keys.sort();
        Ok(keys)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn dir_names(root: &Path) -> Vec<String> {
        match std::fs::read_dir(root) {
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
    fn put_get_overwrite_and_no_temp_leftovers() {
        let Some(dir) = tempfile::tempdir().ok() else {
            return;
        };
        let backend = FsStorageBackend::new(dir.path());
        assert!(backend.put("preferences", b"v1").is_ok());
        assert_eq!(
            backend.get("preferences").ok().flatten(),
            Some(b"v1".to_vec())
        );
        assert!(backend.put("preferences", b"v2-longer").is_ok());
        assert_eq!(
            backend.get("preferences").ok().flatten(),
            Some(b"v2-longer".to_vec())
        );
        assert_eq!(dir_names(dir.path()), vec!["preferences".to_owned()]);
        assert_eq!(backend.keys().ok(), Some(vec!["preferences".to_owned()]));
    }

    #[test]
    fn oversize_file_rejected_before_read() {
        let Some(dir) = tempfile::tempdir().ok() else {
            return;
        };
        let backend = FsStorageBackend::with_max_file_bytes(dir.path(), 8);
        let dest = dir.path().join("history");
        assert!(std::fs::write(&dest, vec![0u8; 16]).is_ok());
        let message = match backend.get("history") {
            Err(err) => err.to_string(),
            Ok(_) => String::new(),
        };
        assert!(message.contains("max_file_bytes"));
        assert!(matches!(
            backend.get("history"),
            Err(StorageError::Backend(_))
        ));
        // Oversize writes are rejected up front, never committed.
        assert!(matches!(
            backend.put("history", &[0u8; 16]),
            Err(StorageError::Backend(_))
        ));
    }

    #[test]
    fn invalid_keys_rejected_and_missing_delete_ok() {
        let Some(dir) = tempfile::tempdir().ok() else {
            return;
        };
        let backend = FsStorageBackend::new(dir.path());
        for key in ["../evil", "a/b", "", ".hidden"] {
            assert!(backend.put(key, b"x").is_err());
            assert!(backend.get(key).is_err());
            assert!(backend.delete(key).is_err());
        }
        assert_eq!(backend.get("missing").ok().flatten(), None);
        assert!(backend.delete("missing").is_ok());
    }

    #[test]
    fn keys_excludes_temp_files() {
        let Some(dir) = tempfile::tempdir().ok() else {
            return;
        };
        let backend = FsStorageBackend::new(dir.path());
        assert!(backend.put("preferences", b"{}").is_ok());
        assert!(backend.put("bookmarks", b"[]").is_ok());
        let fake_tmp = dir.path().join("bookmarks.tmp-1234-9");
        assert!(std::fs::write(&fake_tmp, b"partial").is_ok());
        assert_eq!(
            backend.keys().ok(),
            Some(vec!["bookmarks".to_owned(), "preferences".to_owned()])
        );
    }

    #[test]
    fn recover_temp_files_removes_only_stale_foreign_temp_files() {
        let Some(dir) = tempfile::tempdir().ok() else {
            return;
        };
        let backend = FsStorageBackend::new(dir.path());
        assert!(backend.put("preferences", b"v").is_ok());
        let stale = dir.path().join("bookmarks.tmp-999999-1");
        assert!(std::fs::write(&stale, b"partial").is_ok());
        let own = dir
            .path()
            .join(format!("history.tmp-{}-1", std::process::id()));
        assert!(std::fs::write(&own, b"active").is_ok());
        let malformed = dir.path().join("session.tmp-garbage");
        assert!(std::fs::write(&malformed, b"?").is_ok());

        assert_eq!(
            backend
                .recover_temp_files_older_than(std::time::Duration::ZERO)
                .ok(),
            Some(1)
        );
        assert!(!stale.exists());
        assert!(own.exists());
        assert!(malformed.exists());
        // Committed data untouched.
        assert_eq!(
            backend.get("preferences").ok().flatten(),
            Some(b"v".to_vec())
        );
        // The age-gated public entry point leaves the fresh own file.
        assert_eq!(backend.recover_temp_files().ok(), Some(0));
    }
}
