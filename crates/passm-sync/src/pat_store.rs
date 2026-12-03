//! PAT storage abstraction over the platform keyring.

use crate::error::SyncError;
use passm_crypto::secret;
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Mutex;
use zeroize::Zeroizing;

/// Service/user pair identifying the PAT credential in the platform keyring.
const KEYRING_SERVICE: &str = "passm";
const KEYRING_USER: &str = "github-pat";

/// Abstraction over PAT storage so sync logic is testable without a keyring.
pub trait PatStore: Send + Sync {
    /// Returns the stored PAT, or `None` if none is configured.
    fn get(&self) -> Result<Option<String>, SyncError>;
    /// Stores the PAT.
    fn set(&self, pat: &str) -> Result<(), SyncError>;
    /// Removes the stored PAT.
    fn delete(&self) -> Result<(), SyncError>;
}

/// PAT store backed by the platform keyring.
///
/// Desktop (Windows/macOS/Linux): the keyring 4.x `v1` facade
/// (`keyring::Entry`), which registers the platform-native store in
/// `set_credential_store`.
///
/// Android: keyring 4.x's `v1` facade has no Android branch and returns
/// `NoDefaultStore`, so we register `android-native-keyring-store` directly
/// with `keyring_core` and use `keyring_core::Entry`. The store requires the
/// NDK context initialized via `io.crates.keyring.Keyring.initializeNdkContext`
/// in MainActivity.onCreate (wired in T16).
///
/// Windows uses `windows-native-keyring-store` (Credential Manager).
pub struct KeyringPatStore {
    entry: KeyringEntry,
}

/// Entry type: the keyring 4.x `v1` facade is desktop-only (its
/// `set_credential_store` has no Android branch and returns
/// `NoDefaultStore`), so Android registers the native store with
/// keyring-core directly and uses `keyring_core::Entry`.
#[cfg(target_os = "android")]
type KeyringEntry = keyring_core::Entry;
#[cfg(not(target_os = "android"))]
type KeyringEntry = keyring::Entry;

impl KeyringPatStore {
    pub fn new() -> Result<Self, SyncError> {
        #[cfg(target_os = "android")]
        {
            // SAFETY: `Store::new()` requires the NDK context initialized by
            // `Keyring.initializeNdkContext` in MainActivity.onCreate; it is
            // idempotent (vault lookup reuses an existing vault) so re-registering
            // on every call is safe and heals stale state. `set_default_store`
            // swaps an Arc in keyring-core's global RwLock.
            let store = android_native_keyring_store::Store::new()
                .map_err(|e| SyncError::KeyringError(e.to_string()))?;
            keyring_core::set_default_store(store);
        }
        let entry = KeyringEntry::new(KEYRING_SERVICE, KEYRING_USER)
            .map_err(|e| SyncError::KeyringError(e.to_string()))?;
        Ok(Self { entry })
    }
}

impl PatStore for KeyringPatStore {
    fn get(&self) -> Result<Option<String>, SyncError> {
        match self.entry.get_password() {
            Ok(pat) => Ok(Some(pat)),
            Err(keyring_core::Error::NoEntry) => Ok(None),
            Err(e) => Err(SyncError::KeyringError(e.to_string())),
        }
    }

    fn set(&self, pat: &str) -> Result<(), SyncError> {
        self.entry
            .set_password(pat)
            .map_err(|e| SyncError::KeyringError(e.to_string()))
    }

    fn delete(&self) -> Result<(), SyncError> {
        self.entry
            .delete_credential()
            .map_err(|e| SyncError::KeyringError(e.to_string()))
    }
}

/// In-memory PAT store for tests.
#[derive(Default)]
pub struct MockPatStore {
    pat: Mutex<Option<String>>,
}

impl PatStore for MockPatStore {
    fn get(&self) -> Result<Option<String>, SyncError> {
        let guard = self
            .pat
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(guard.clone())
    }

    fn set(&self, pat: &str) -> Result<(), SyncError> {
        let mut guard = self
            .pat
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(pat.to_string());
        Ok(())
    }

    fn delete(&self) -> Result<(), SyncError> {
        let mut guard = self
            .pat
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
        Ok(())
    }
}

/// PAT store backed by an AEAD-encrypted file.
///
/// The file holds only ciphertext keyed by an HKDF-derived subkey of the vault
/// key, so reading it requires the master password. This replaces the plaintext
/// OS-keyring entry: a same-user process can still read the *file*, but it
/// cannot recover the PAT without unlocking the vault.
pub struct FilePatStore {
    path: PathBuf,
    key: Zeroizing<[u8; 32]>,
}

/// AAD binding the sealed PAT blob to its purpose/format.
const PAT_AAD: &[u8] = b"passm-pat-v1";

impl FilePatStore {
    /// Creates a store at `path` whose contents are sealed with `key`.
    pub fn new(path: impl Into<PathBuf>, key: [u8; 32]) -> Self {
        Self {
            path: path.into(),
            key: Zeroizing::new(key),
        }
    }
}

impl PatStore for FilePatStore {
    fn get(&self) -> Result<Option<String>, SyncError> {
        match fs::read(&self.path) {
            Ok(blob) => {
                let plaintext =
                    secret::open(&self.key, PAT_AAD, &blob).map_err(SyncError::Envelope)?;
                String::from_utf8(plaintext)
                    .map(Some)
                    .map_err(|_| SyncError::KeyringError("stored PAT is not valid UTF-8".into()))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(SyncError::Io(e)),
        }
    }

    fn set(&self, pat: &str) -> Result<(), SyncError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(SyncError::Io)?;
        }
        let blob = secret::seal(&self.key, PAT_AAD, pat.as_bytes()).map_err(SyncError::Envelope)?;
        fs::write(&self.path, &blob).map_err(SyncError::Io)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    fn delete(&self) -> Result<(), SyncError> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(SyncError::Io(e)),
        }
    }
}

/// Reads the PAT from the encrypted file, falling back to a one-time migration
/// from `legacy` (the OS keyring): if the file has no PAT and `legacy` does,
/// the PAT is persisted encrypted and the legacy entry is deleted. This is what
/// removes pre-existing plaintext keyring entries on the first unlock.
pub fn load_or_migrate(
    file: &FilePatStore,
    legacy: &dyn PatStore,
) -> Result<Option<String>, SyncError> {
    if let Some(pat) = file.get()? {
        return Ok(Some(pat));
    }
    match legacy.get()? {
        Some(pat) if !pat.is_empty() => {
            file.set(&pat)?;
            let _ = legacy.delete();
            Ok(Some(pat))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_empty_returns_none() {
        let store = MockPatStore::default();
        assert_eq!(store.get().unwrap(), None);
    }

    #[test]
    fn set_then_get_returns_pat() {
        let store = MockPatStore::default();
        store.set("ghp_example123").unwrap();
        assert_eq!(store.get().unwrap(), Some("ghp_example123".to_string()));
    }

    #[test]
    fn delete_clears_pat() {
        let store = MockPatStore::default();
        store.set("ghp_example123").unwrap();
        store.delete().unwrap();
        assert_eq!(store.get().unwrap(), None);
    }

    #[test]
    fn set_overwrites_previous_pat() {
        let store = MockPatStore::default();
        store.set("ghp_first").unwrap();
        store.set("ghp_second").unwrap();
        assert_eq!(store.get().unwrap(), Some("ghp_second".to_string()));
    }

    #[test]
    fn delete_when_empty_is_ok() {
        let store = MockPatStore::default();
        store.delete().unwrap();
        assert_eq!(store.get().unwrap(), None);
    }

    #[test]
    #[ignore = "requires a real desktop keyring backend (CI is headless)"]
    fn keyring_roundtrip_on_real_backend() {
        let store = KeyringPatStore::new().unwrap();
        store.set("ghp_ci_probe").unwrap();
        assert_eq!(store.get().unwrap(), Some("ghp_ci_probe".to_string()));
        store.delete().unwrap();
        assert_eq!(store.get().unwrap(), None);
    }

    fn file_store(dir: &std::path::Path, key: [u8; 32]) -> FilePatStore {
        FilePatStore::new(dir.join("pat.enc"), key)
    }

    #[test]
    fn file_store_missing_file_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(file_store(dir.path(), [1; 32]).get().unwrap(), None);
    }

    #[test]
    fn file_store_roundtrip_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let store = file_store(dir.path(), [1; 32]);
        store.set("github_pat_example").unwrap();
        assert_eq!(store.get().unwrap(), Some("github_pat_example".to_string()));
        assert!(dir.path().join("pat.enc").exists());
        store.delete().unwrap();
        assert_eq!(store.get().unwrap(), None);
    }

    #[test]
    fn file_store_does_not_contain_plaintext_pat() {
        let dir = tempfile::tempdir().unwrap();
        let store = file_store(dir.path(), [1; 32]);
        store.set("github_pat_super_secret").unwrap();
        let raw = fs::read(dir.path().join("pat.enc")).unwrap();
        assert!(!raw
            .windows(b"github_pat_super_secret".len())
            .any(|w| w == b"github_pat_super_secret"));
    }

    #[test]
    fn file_store_wrong_key_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        file_store(dir.path(), [1; 32])
            .set("github_pat_example")
            .unwrap();
        let other = file_store(dir.path(), [2; 32]);
        assert!(other.get().is_err());
    }

    #[test]
    fn load_or_migrate_uses_file_when_present() {
        let dir = tempfile::tempdir().unwrap();
        let file = file_store(dir.path(), [1; 32]);
        file.set("pt_in_file").unwrap();
        let legacy = MockPatStore::default();
        legacy.set("pt_in_keyring").unwrap();
        assert_eq!(
            load_or_migrate(&file, &legacy).unwrap(),
            Some("pt_in_file".to_string())
        );
        assert_eq!(legacy.get().unwrap(), Some("pt_in_keyring".to_string()));
    }

    #[test]
    fn load_or_migrate_moves_legacy_pat_into_encrypted_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = file_store(dir.path(), [1; 32]);
        let legacy = MockPatStore::default();
        legacy.set("github_pat_legacy").unwrap();

        assert_eq!(
            load_or_migrate(&file, &legacy).unwrap(),
            Some("github_pat_legacy".to_string())
        );
        assert_eq!(file.get().unwrap(), Some("github_pat_legacy".to_string()));
        assert_eq!(legacy.get().unwrap(), None, "legacy entry must be deleted");
    }

    #[test]
    fn load_or_migrate_none_when_both_empty() {
        let dir = tempfile::tempdir().unwrap();
        let file = file_store(dir.path(), [1; 32]);
        let legacy = MockPatStore::default();
        assert_eq!(load_or_migrate(&file, &legacy).unwrap(), None);
    }
}
