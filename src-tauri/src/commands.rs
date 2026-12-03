//! Tauri backend commands: unlock/lock/CRUD/search/copy/generate/sync/config.
//!
//! All testable logic lives in pure functions below (no Tauri runtime); the
//! `#[tauri::command]` wrappers at the bottom are thin adapters that read
//! managed state, call a pure function, and persist the vault.

use passm_crypto::envelope;
use passm_sync::PatStore;
use passm_sync::SyncError;
use passm_vault::{Entry, Vault};
use rand::rngs::OsRng;
use rand::RngCore;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Mutex;
use tauri::{AppHandle, Manager};
use tauri_plugin_clipboard_manager::ClipboardExt;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::biometric::BiometricStatus;
use crate::session::{unlock_session, Clock, PendingSync, SessionState, SystemClock};
use crate::AppPaths;

/// Seconds after which a copied secret is cleared from the clipboard.
pub const CLIPBOARD_CLEAR_SECS: u64 = 30;
/// Encrypted sync-PAT file under the app data dir (never plaintext).
pub const PAT_FILE: &str = "pat.enc";
/// Password generator length bounds (clamped, never errors).
pub const PASSWORD_MIN_LEN: u32 = 8;
pub const PASSWORD_MAX_LEN: u32 = 128;

/// Payload for create/update commands (all fields required, empty allowed).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EntryInput {
    pub title: String,
    pub username: String,
    pub password: String,
    pub url: String,
    pub notes: String,
}

/// Persisted sync configuration (`<data_dir>/sync_config.json`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SyncConfig {
    pub remote_url: String,
}

/// Serializable projection of `passm_sync::SyncOutcome` for the frontend.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SyncStatus {
    pub pushed: bool,
    pub pulled: bool,
    pub merged: bool,
    pub backup_created: Option<String>,
}

impl From<&passm_sync::SyncOutcome> for SyncStatus {
    fn from(outcome: &passm_sync::SyncOutcome) -> Self {
        Self {
            pushed: outcome.pushed,
            pulled: outcome.pulled,
            merged: outcome.merged,
            backup_created: outcome
                .backup_created
                .as_ref()
                .map(|p| p.display().to_string()),
        }
    }
}

/// Typed command error; serializes to its Chinese display message so the
/// frontend can surface it directly.
#[derive(Debug)]
pub enum CommandError {
    Locked,
    WrongPassword,
    VaultFileMissing,
    EntryNotFound,
    SyncNotConfigured,
    InvalidInput(String),
    Io(std::io::Error),
    Json(serde_json::Error),
    Envelope(envelope::EnvelopeError),
    Argon2(argon2::Error),
    Sync(SyncError),
    Clipboard(String),
    Internal(String),
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CommandError::Locked => write!(f, "请先解锁"),
            CommandError::WrongPassword => write!(f, "密码错误"),
            CommandError::VaultFileMissing => write!(f, "保险库文件不存在"),
            CommandError::EntryNotFound => write!(f, "条目不存在"),
            CommandError::SyncNotConfigured => write!(f, "同步未配置"),
            CommandError::InvalidInput(msg) => write!(f, "输入无效: {msg}"),
            CommandError::Io(e) => write!(f, "文件读写失败: {e}"),
            CommandError::Json(e) => write!(f, "数据解析失败: {e}"),
            CommandError::Envelope(e) => write!(f, "{}", envelope_message(e)),
            CommandError::Argon2(e) => write!(f, "密钥派生失败: {e}"),
            CommandError::Sync(e) => write!(f, "{}", sync_message(e)),
            CommandError::Clipboard(msg) => write!(f, "剪贴板错误: {msg}"),
            CommandError::Internal(msg) => write!(f, "内部错误: {msg}"),
        }
    }
}

fn envelope_message(e: &envelope::EnvelopeError) -> &'static str {
    match e {
        envelope::EnvelopeError::AuthenticationFailed => "密码错误",
        _ => "保险库文件损坏",
    }
}

fn sync_message(e: &SyncError) -> String {
    match e {
        SyncError::PatMissing => "同步未配置".to_string(),
        _ => format!("同步失败: {e}"),
    }
}

impl serde::Serialize for CommandError {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl From<envelope::EnvelopeError> for CommandError {
    fn from(e: envelope::EnvelopeError) -> Self {
        CommandError::Envelope(e)
    }
}

impl From<argon2::Error> for CommandError {
    fn from(e: argon2::Error) -> Self {
        CommandError::Argon2(e)
    }
}

impl From<serde_json::Error> for CommandError {
    fn from(e: serde_json::Error) -> Self {
        CommandError::Json(e)
    }
}

impl From<std::io::Error> for CommandError {
    fn from(e: std::io::Error) -> Self {
        CommandError::Io(e)
    }
}

impl From<SyncError> for CommandError {
    fn from(e: SyncError) -> Self {
        CommandError::Sync(e)
    }
}

/// Password generator charset: A-Z, a-z, 0-9, and common symbols.
pub const PASSWORD_CHARSET: &str =
    "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789!@#$%^&*()-_=+[]{};:,.<>?";

// ---------------------------------------------------------------------------
// Pure functions (no Tauri runtime — unit-tested above)
// ---------------------------------------------------------------------------

/// Derives the vault key from `password` + the blob's header salt/params,
/// decrypts the vault, and returns the plaintext vault + key. Wrong password
/// surfaces as `CommandError::WrongPassword` ("密码错误").
pub fn unlock_vault(password: &str, blob: &[u8]) -> Result<(Vault, [u8; 32]), CommandError> {
    let header = envelope::parse_header(blob)?;
    let master = Zeroizing::new(passm_crypto::derive_master_key(
        password.as_bytes(),
        &header.salt,
        &header.params,
    )?);
    let vault_key = passm_crypto::derive_vault_key(&master)
        .map_err(|e| CommandError::Internal(format!("HKDF expand failed: {e}")))?;
    let vault = decrypt_vault_with_key(&vault_key, blob)?;
    Ok((vault, vault_key))
}

/// Decrypts a vault blob with an already-derived vault key (no password
/// derivation). Used to reload the session vault after a sync rewrote the
/// on-disk blob, so the in-memory `list()` view matches the synced file.
pub fn decrypt_vault_with_key(vault_key: &[u8; 32], blob: &[u8]) -> Result<Vault, CommandError> {
    let plaintext = envelope::decrypt(vault_key, blob).map_err(|e| match e {
        envelope::EnvelopeError::AuthenticationFailed => CommandError::WrongPassword,
        other => CommandError::Envelope(other),
    })?;
    Ok(serde_json::from_slice(&plaintext)?)
}

/// Reloads the decrypted vault from the on-disk blob into the session state.
/// The sync engine rewrites `repo/vault.enc` on pull/merge, so the in-memory
/// vault must be refreshed for subsequent `list` calls to reflect the sync.
pub fn reload_session_vault(app: &AppHandle, vault_key: &[u8; 32]) -> Result<(), CommandError> {
    let paths = app.state::<AppPaths>();
    let blob_path = paths.data_dir.join("repo").join(passm_sync::VAULT_FILE);
    let blob = fs::read(&blob_path).map_err(|e| match e.kind() {
        ErrorKind::NotFound => CommandError::VaultFileMissing,
        _ => CommandError::Io(e),
    })?;
    let vault = decrypt_vault_with_key(vault_key, &blob)?;
    let state = app.state::<Mutex<SessionState>>();
    let mut guard = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.vault = Some(vault);
    Ok(())
}

/// Pure: derive keys from a fresh random salt + default KDF params and encrypt
/// an empty vault. Returns the PASSM1 blob and the vault key (the async
/// wrapper unlocks the session with the key). First-use only — callers must
/// check that `vault.enc` does not already exist.
pub fn create_vault_blob(password: &str) -> Result<(Vec<u8>, [u8; 32]), CommandError> {
    let mut salt = [0u8; 32];
    OsRng.fill_bytes(&mut salt);
    let params = passm_crypto::KdfParams::default();
    let master = Zeroizing::new(passm_crypto::derive_master_key(
        password.as_bytes(),
        &salt,
        &params,
    )?);
    let vault_key = passm_crypto::derive_vault_key(&master)
        .map_err(|e| CommandError::Internal(format!("HKDF expand failed: {e}")))?;
    let vault = Vault::empty();
    let blob = envelope::encrypt(
        &vault_key,
        &params,
        salt,
        &vault.canonical_json().map_err(CommandError::Json)?,
    )?;
    Ok((blob, vault_key))
}

/// Adds a new entry (version 1) to the vault and returns it.
pub fn create_entry(vault: &mut Vault, input: &EntryInput, device_id: &str) -> Entry {
    let entry = Entry::new(
        input.title.clone(),
        input.username.clone(),
        input.password.clone(),
        input.url.clone(),
        input.notes.clone(),
        device_id.to_string(),
    );
    vault.entries.push(entry.clone());
    entry
}

/// Updates a live entry's fields, records the editing device, and bumps it.
pub fn update_entry(
    vault: &mut Vault,
    id: Uuid,
    input: &EntryInput,
    device_id: &str,
) -> Result<Entry, CommandError> {
    let entry = vault
        .entries
        .iter_mut()
        .find(|e| e.id == id && !e.deleted)
        .ok_or(CommandError::EntryNotFound)?;
    entry.title = input.title.clone();
    entry.username = input.username.clone();
    entry.password = input.password.clone();
    entry.url = input.url.clone();
    entry.notes = input.notes.clone();
    entry.device_id = device_id.to_string();
    entry.bump();
    Ok(entry.clone())
}

/// Tombstones a live entry (sync-safe delete) and bumps it.
pub fn delete_entry(vault: &mut Vault, id: Uuid, device_id: &str) -> Result<Entry, CommandError> {
    let entry = vault
        .entries
        .iter_mut()
        .find(|e| e.id == id && !e.deleted)
        .ok_or(CommandError::EntryNotFound)?;
    entry.mark_deleted();
    entry.device_id = device_id.to_string();
    entry.bump();
    Ok(entry.clone())
}

/// Live entries sorted by id (deterministic; tombstones are sync artifacts).
pub fn list_entries(vault: &Vault) -> Vec<Entry> {
    let mut entries: Vec<Entry> = vault
        .entries
        .iter()
        .filter(|e| !e.deleted)
        .cloned()
        .collect();
    entries.sort_by_key(|e| e.id);
    entries
}

/// A live entry by id; `None` for missing or tombstoned entries.
pub fn get_entry(vault: &Vault, id: Uuid) -> Option<Entry> {
    vault
        .entries
        .iter()
        .find(|e| e.id == id && !e.deleted)
        .cloned()
}

/// Case-insensitive multi-term search over title/username/url. Every
/// whitespace-separated term must match at least one field (AND semantics).
pub fn search_entries(vault: &Vault, q: &str) -> Vec<Entry> {
    let terms: Vec<String> = q.split_whitespace().map(|t| t.to_lowercase()).collect();
    let mut results: Vec<Entry> = vault
        .entries
        .iter()
        .filter(|e| !e.deleted)
        .filter(|e| {
            terms.iter().all(|term| {
                e.title.to_lowercase().contains(term)
                    || e.username.to_lowercase().contains(term)
                    || e.url.to_lowercase().contains(term)
            })
        })
        .cloned()
        .collect();
    results.sort_by_key(|e| e.id);
    results
}

/// Cryptographically random password from `PASSWORD_CHARSET`, length clamped
/// to `PASSWORD_MIN_LEN..=PASSWORD_MAX_LEN`. Rejection sampling avoids modulo
/// bias.
pub fn generate_password_pure(length: u32) -> String {
    let len = length.clamp(PASSWORD_MIN_LEN, PASSWORD_MAX_LEN) as usize;
    let charset = PASSWORD_CHARSET.as_bytes();
    let range = 256 - (256 % charset.len());
    let mut rng = OsRng;
    let mut out = String::with_capacity(len);
    while out.len() < len {
        let mut byte = [0u8; 1];
        rng.fill_bytes(&mut byte);
        if (byte[0] as usize) < range {
            out.push(charset[byte[0] as usize % charset.len()] as char);
        }
    }
    out
}

/// True when the clipboard still holds the copied secret (clear it); false
/// when the user has copied something else since (leave it alone).
pub fn should_clear_clipboard(original: &str, current: &str) -> bool {
    original == current
}

/// Re-encrypts the vault reusing the ORIGINAL header salt + params from the
/// current blob (T6 invariant: the vault key is derived from password +
/// header salt, so a fresh salt would change the key). Only the nonce is
/// fresh.
pub fn reencrypt_vault(
    vault_key: &[u8; 32],
    current_blob: &[u8],
    vault: &Vault,
) -> Result<Vec<u8>, CommandError> {
    let header = envelope::parse_header(current_blob)?;
    envelope::encrypt(
        vault_key,
        &header.params,
        header.salt,
        &vault.canonical_json().map_err(CommandError::Json)?,
    )
    .map_err(CommandError::Envelope)
}

/// Reads the persisted sync config, if any.
pub fn load_sync_config(data_dir: &Path) -> Result<Option<SyncConfig>, CommandError> {
    match fs::read(data_dir.join("sync_config.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(CommandError::Json),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(CommandError::Io(e)),
    }
}

/// Persists the sync config as JSON at `<data_dir>/sync_config.json`.
pub fn save_sync_config(data_dir: &Path, config: &SyncConfig) -> Result<(), CommandError> {
    fs::create_dir_all(data_dir)?;
    let bytes = serde_json::to_vec(config)?;
    fs::write(data_dir.join("sync_config.json"), bytes)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Internal helpers (Tauri runtime)
// ---------------------------------------------------------------------------

/// Builds a file-backed PAT store bound to a vault-key-derived subkey.
fn file_pat_store(
    data_dir: &Path,
    vault_key: &[u8; 32],
) -> Result<passm_sync::FilePatStore, CommandError> {
    let key = passm_crypto::derive_pat_key(vault_key)
        .map_err(|e| CommandError::Internal(format!("PAT key derivation failed: {e}")))?;
    Ok(passm_sync::FilePatStore::new(data_dir.join(PAT_FILE), key))
}

/// Seals `pat` to `pat.enc` under a subkey of `vault_key`.
fn persist_pat(data_dir: &Path, vault_key: &[u8; 32], pat: &str) -> Result<(), CommandError> {
    file_pat_store(data_dir, vault_key)?
        .set(pat)
        .map_err(CommandError::Sync)
}

/// Loads the encrypted PAT, migrating a legacy plaintext keyring entry on the
/// first unlock after upgrade (the keyring entry is deleted once migrated).
fn resolve_pat(data_dir: &Path, vault_key: &[u8; 32]) -> Option<String> {
    let file = file_pat_store(data_dir, vault_key).ok()?;
    if let Ok(Some(pat)) = file.get() {
        return Some(pat);
    }
    let legacy = passm_sync::KeyringPatStore::new().ok()?;
    passm_sync::load_or_migrate(&file, &legacy).ok().flatten()
}

/// Resolves the PAT for a freshly unlocked session. A pending onboarding PAT is
/// sealed now (and its remote URL is returned so the caller can write
/// `sync_config.json`); otherwise the encrypted file / legacy keyring is used.
fn take_or_load_pat(
    data_dir: &Path,
    vault_key: &[u8; 32],
    pending: Option<PendingSync>,
) -> (Option<String>, Option<String>) {
    match pending {
        Some(pending) => {
            let persisted = persist_pat(data_dir, vault_key, pending.pat.as_str()).is_ok();
            let pat = pending.pat.to_string();
            let remote = persisted.then_some(pending.remote_url);
            (Some(pat), remote)
        }
        None => (resolve_pat(data_dir, vault_key), None),
    }
}

/// Best-effort scrub of tombstones left by older builds, re-encrypting and
/// committing the vault when any plaintext secret was removed.
fn scrub_legacy_tombstones(app: &AppHandle) {
    let state = app.state::<Mutex<SessionState>>();
    let changed = {
        let mut guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .vault
            .as_mut()
            .map(|vault| vault.scrub_tombstones())
            .unwrap_or(false)
    };
    if changed {
        let guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = persist_vault(app, &guard, "scrub: tombstones");
    }
}

/// Restores the in-memory repo handle from disk when a repo already exists
/// (offline-safe: `ensure_clone` only opens + repairs origin when `.git`
/// exists, no network). Needed because `passm_sync`'s repo handle is
/// process-lifetime state that is empty after an app restart.
fn ensure_repo_ready(data_dir: &Path) -> Result<(), CommandError> {
    let config = load_sync_config(data_dir)?.ok_or(CommandError::SyncNotConfigured)?;
    let repo_dir = data_dir.join("repo");
    if !repo_dir.join(".git").exists() {
        return Err(CommandError::SyncNotConfigured);
    }
    // The clone already exists, so this only repairs the origin URL and
    // registers the repo handle; no credentials are used.
    passm_sync::ensure_clone(&config.remote_url, &repo_dir, "")?;
    Ok(())
}

/// Re-encrypts the in-memory vault (reusing the current blob's header
/// salt+params), writes `vault.enc`, and commits it. When sync is not
/// configured the local save still succeeds and the commit is skipped.
fn persist_vault(app: &AppHandle, state: &SessionState, msg: &str) -> Result<(), CommandError> {
    let vault = state.vault.as_ref().ok_or(CommandError::Locked)?;
    let vault_key = state.vault_key.as_ref().ok_or(CommandError::Locked)?;
    let paths = app.state::<AppPaths>();
    let blob_path = paths.data_dir.join("repo").join(passm_sync::VAULT_FILE);
    let current_blob = fs::read(&blob_path).map_err(|e| match e.kind() {
        ErrorKind::NotFound => CommandError::VaultFileMissing,
        _ => CommandError::Io(e),
    })?;
    let new_blob = reencrypt_vault(vault_key, &current_blob, vault)?;
    fs::write(&blob_path, &new_blob)?;
    match passm_sync::commit_vault_file(passm_sync::VAULT_FILE, msg) {
        Ok(_) => Ok(()),
        Err(SyncError::RepoNotInitialized) => {
            if ensure_repo_ready(&paths.data_dir).is_ok() {
                passm_sync::commit_vault_file(passm_sync::VAULT_FILE, msg)?;
            }
            Ok(())
        }
        Err(e) => Err(CommandError::Sync(e)),
    }
}

/// Runs a sync pass with the session's key + device id and the in-memory PAT.
/// The blocking git work runs on the blocking thread pool.
async fn sync_now_inner(app: &AppHandle) -> Result<SyncStatus, CommandError> {
    let state = app.state::<Mutex<SessionState>>();
    let (vault_key, device_id, pat) = {
        let guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = guard.vault_key.as_ref().ok_or(CommandError::Locked)?;
        let pat = guard.pat.as_ref().ok_or(CommandError::SyncNotConfigured)?;
        (
            key.clone(),
            guard.device_id.clone(),
            Zeroizing::new(pat.to_string()),
        )
    };
    let reload_key = vault_key.clone();
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        passm_sync::sync(&pat, &vault_key, &device_id)
    })
    .await
    .map_err(|e| CommandError::Internal(e.to_string()))??;
    reload_session_vault(app, &reload_key)?;
    Ok(SyncStatus::from(&outcome))
}

// ---------------------------------------------------------------------------
// Tauri commands (thin wrappers)
// ---------------------------------------------------------------------------

/// Unlock: derive the vault key from the password + header salt/params,
/// decrypt `vault.enc`, load the session, then sync best-effort (unlock
/// succeeds even offline).
#[tauri::command]
pub(crate) async fn unlock(app: AppHandle, password: String) -> Result<(), CommandError> {
    let password = Zeroizing::new(password);
    let paths = app.state::<AppPaths>();
    let blob_path = paths.data_dir.join("repo").join(passm_sync::VAULT_FILE);
    let blob = fs::read(&blob_path).map_err(|e| match e.kind() {
        ErrorKind::NotFound => CommandError::VaultFileMissing,
        _ => CommandError::Io(e),
    })?;
    let (_vault, vault_key) = unlock_vault(&password, &blob)?;
    finish_unlock(&app, vault_key).await
}

/// Completes an unlock from an already-derived vault key: decrypt the vault,
/// restore the sync PAT, register the session, then sync and scrub best-effort.
/// Shared by password unlock and biometric unlock (the key never comes from JS).
async fn finish_unlock(app: &AppHandle, vault_key: [u8; 32]) -> Result<(), CommandError> {
    let paths = app.state::<AppPaths>();
    let blob_path = paths.data_dir.join("repo").join(passm_sync::VAULT_FILE);
    let blob = fs::read(&blob_path).map_err(|e| match e.kind() {
        ErrorKind::NotFound => CommandError::VaultFileMissing,
        _ => CommandError::Io(e),
    })?;
    let vault = decrypt_vault_with_key(&vault_key, &blob)?;
    let device_id =
        passm_sync::device_id::load_or_create(&paths.data_dir).map_err(CommandError::Sync)?;
    let state = app.state::<Mutex<SessionState>>();
    let pending = {
        let mut guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.pending_sync.take()
    };
    let (pat, pending_remote) = take_or_load_pat(&paths.data_dir, &vault_key, pending);
    {
        let mut guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.device_id = device_id;
        unlock_session(&mut guard, vault_key, vault, SystemClock.now_unix());
        if let Some(pat) = pat {
            guard.pat = Some(Zeroizing::new(pat));
        }
    }
    if let Some(remote_url) = pending_remote {
        let _ = save_sync_config(&paths.data_dir, &SyncConfig { remote_url });
    }
    let _ = ensure_repo_ready(&paths.data_dir);
    let _ = sync_now_inner(app).await;
    scrub_legacy_tombstones(app);
    Ok(())
}

/// True when a vault blob already exists in the sync repo (first-use check).
#[tauri::command]
pub(crate) async fn has_vault(app: AppHandle) -> Result<bool, CommandError> {
    let paths = app.state::<AppPaths>();
    Ok(paths
        .data_dir
        .join("repo")
        .join(passm_sync::VAULT_FILE)
        .exists())
}

/// Create the vault on first use: fresh salt + default KDF params, encrypt an
/// empty vault, write it into the repo, commit, unlock the session, and sync
/// best-effort (offline-safe). Refuses to overwrite an existing vault.
#[tauri::command]
pub(crate) async fn create_vault(app: AppHandle, password: String) -> Result<(), CommandError> {
    let password = Zeroizing::new(password);
    let paths = app.state::<AppPaths>();
    let blob_path = paths.data_dir.join("repo").join(passm_sync::VAULT_FILE);
    if blob_path.exists() {
        return Err(CommandError::InvalidInput("保险库已存在".into()));
    }
    let (blob, vault_key) = create_vault_blob(&password)?;
    let repo_dir = paths.data_dir.join("repo");
    fs::create_dir_all(&repo_dir)?;
    fs::write(&blob_path, &blob)?;
    let _ = passm_sync::commit_vault_file(passm_sync::VAULT_FILE, "create: initial vault");
    let device_id =
        passm_sync::device_id::load_or_create(&paths.data_dir).map_err(CommandError::Sync)?;
    let state = app.state::<Mutex<SessionState>>();
    let pending = {
        let mut guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.pending_sync.take()
    };
    let (pat, pending_remote) = take_or_load_pat(&paths.data_dir, &vault_key, pending);
    {
        let mut guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.device_id = device_id;
        unlock_session(
            &mut guard,
            vault_key,
            Vault::empty(),
            SystemClock.now_unix(),
        );
        if let Some(pat) = pat {
            guard.pat = Some(Zeroizing::new(pat));
        }
    }
    if let Some(remote_url) = pending_remote {
        let _ = save_sync_config(&paths.data_dir, &SyncConfig { remote_url });
    }
    let _ = ensure_repo_ready(&paths.data_dir);
    let _ = sync_now_inner(&app).await;
    Ok(())
}

/// List live entries (sorted by id).
#[tauri::command]
pub(crate) async fn list(app: AppHandle) -> Result<Vec<Entry>, CommandError> {
    let state = app.state::<Mutex<SessionState>>();
    let guard = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let vault = guard.vault.as_ref().ok_or(CommandError::Locked)?;
    Ok(list_entries(vault))
}

/// Get one live entry by id.
#[tauri::command]
pub(crate) async fn get(app: AppHandle, id: String) -> Result<Entry, CommandError> {
    let state = app.state::<Mutex<SessionState>>();
    let guard = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let vault = guard.vault.as_ref().ok_or(CommandError::Locked)?;
    let id = parse_entry_id(&id)?;
    get_entry(vault, id).ok_or(CommandError::EntryNotFound)
}

/// Create an entry, persist the vault, and commit.
#[tauri::command]
pub(crate) async fn create(app: AppHandle, input: EntryInput) -> Result<Entry, CommandError> {
    let state = app.state::<Mutex<SessionState>>();
    let mut guard = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let device_id = guard.device_id.clone();
    let entry = {
        let vault = guard.vault.as_mut().ok_or(CommandError::Locked)?;
        create_entry(vault, &input, &device_id)
    };
    let msg = format!("create: {}", entry.title);
    persist_vault(&app, &guard, &msg)?;
    Ok(entry)
}

/// Update an entry, persist the vault, and commit.
#[tauri::command]
pub(crate) async fn update(
    app: AppHandle,
    id: String,
    input: EntryInput,
) -> Result<Entry, CommandError> {
    let state = app.state::<Mutex<SessionState>>();
    let mut guard = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let device_id = guard.device_id.clone();
    let id = parse_entry_id(&id)?;
    let entry = {
        let vault = guard.vault.as_mut().ok_or(CommandError::Locked)?;
        update_entry(vault, id, &input, &device_id)?
    };
    let msg = format!("update: {}", entry.title);
    persist_vault(&app, &guard, &msg)?;
    Ok(entry)
}

/// Delete (tombstone) an entry, persist the vault, and commit.
#[tauri::command]
pub(crate) async fn delete(app: AppHandle, id: String) -> Result<Entry, CommandError> {
    let state = app.state::<Mutex<SessionState>>();
    let mut guard = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let device_id = guard.device_id.clone();
    let id = parse_entry_id(&id)?;
    let entry = {
        let vault = guard.vault.as_mut().ok_or(CommandError::Locked)?;
        delete_entry(vault, id, &device_id)?
    };
    let msg = "delete".to_string();
    persist_vault(&app, &guard, &msg)?;
    Ok(entry)
}

/// Case-insensitive multi-term search over title/username/url.
#[tauri::command]
pub(crate) async fn search(app: AppHandle, q: String) -> Result<Vec<Entry>, CommandError> {
    let state = app.state::<Mutex<SessionState>>();
    let guard = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let vault = guard.vault.as_ref().ok_or(CommandError::Locked)?;
    Ok(search_entries(vault, &q))
}

/// Copy a field (password/username/url) to the clipboard and schedule a 30s
/// auto-clear that only fires if the clipboard still holds the same value.
#[tauri::command]
pub(crate) async fn copy(app: AppHandle, field: String, id: String) -> Result<(), CommandError> {
    let state = app.state::<Mutex<SessionState>>();
    let value = {
        let guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let vault = guard.vault.as_ref().ok_or(CommandError::Locked)?;
        let id = parse_entry_id(&id)?;
        let entry = get_entry(vault, id).ok_or(CommandError::EntryNotFound)?;
        match field.as_str() {
            "password" => entry.password,
            "username" => entry.username,
            "url" => entry.url,
            _ => return Err(CommandError::InvalidInput("无效的字段".into())),
        }
    };
    app.clipboard()
        .write_text(value.clone())
        .map_err(|e| CommandError::Clipboard(e.to_string()))?;
    let app_handle = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(CLIPBOARD_CLEAR_SECS));
        let clipboard = app_handle.clipboard();
        if let Ok(current) = clipboard.read_text() {
            if should_clear_clipboard(&value, &current) {
                let _ = clipboard.clear();
            }
        }
    });
    Ok(())
}

/// Generate a cryptographically random password (length clamped 8..=128).
#[tauri::command]
pub(crate) async fn generate_password(length: u32) -> Result<String, CommandError> {
    Ok(generate_password_pure(length))
}

/// Sync the vault with the remote (requires unlocked session + configured PAT).
#[tauri::command]
pub(crate) async fn sync_now(app: AppHandle) -> Result<SyncStatus, CommandError> {
    sync_now_inner(&app).await
}

/// Current sync config (remote URL), or `None` if sync is not configured.
#[tauri::command]
pub(crate) async fn get_sync_config(app: AppHandle) -> Result<Option<SyncConfig>, CommandError> {
    let paths = app.state::<AppPaths>();
    load_sync_config(&paths.data_dir)
}

/// Configure sync: clone/repair the repo and persist the remote URL. The PAT is
/// sealed with a vault-key-derived subkey (`pat.enc`) when a vault is already
/// unlocked; otherwise it is held in memory until the vault is created/unlocked
/// and only then sealed. The PAT is never written in clear or into the repo.
#[tauri::command]
pub(crate) async fn set_sync_config(
    app: AppHandle,
    remote_url: String,
    pat: String,
) -> Result<(), CommandError> {
    let paths = app.state::<AppPaths>();
    let repo_dir = paths.data_dir.join("repo");
    let pat = Zeroizing::new(pat);
    // Android has no system CA store; inject the bundled cert into libgit2's
    // in-memory SSL store before any network operation (no file I/O).
    passm_sync::ensure_cert_store()?;
    passm_sync::ensure_clone(&remote_url, &repo_dir, &pat)?;

    let state = app.state::<Mutex<SessionState>>();
    let mut guard = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let pat_key = guard
        .vault_key
        .as_ref()
        .map(|key| passm_crypto::derive_pat_key(key));
    match pat_key {
        Some(Ok(key)) => {
            passm_sync::FilePatStore::new(paths.data_dir.join(PAT_FILE), key)
                .set(pat.as_str())
                .map_err(CommandError::Sync)?;
            guard.pat = Some(Zeroizing::new(pat.as_str().to_string()));
            guard.pending_sync = None;
            drop(guard);
            save_sync_config(&paths.data_dir, &SyncConfig { remote_url })?;
        }
        Some(Err(e)) => {
            return Err(CommandError::Internal(format!(
                "PAT key derivation failed: {e}"
            )))
        }
        None => {
            guard.pending_sync = Some(PendingSync {
                remote_url,
                pat: Zeroizing::new(pat.as_str().to_string()),
            });
        }
    }
    Ok(())
}

/// Reports whether biometric unlock is available and enabled (no secrets).
#[tauri::command]
pub(crate) async fn biometric_status(app: AppHandle) -> Result<BiometricStatus, CommandError> {
    #[cfg(target_os = "android")]
    {
        let handle = crate::biometric::handle(&app).map_err(CommandError::Internal)?;
        handle
            .run_mobile_plugin_async("status", ())
            .await
            .map_err(map_biometric_error)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Ok(BiometricStatus {
            available: false,
            enabled: false,
            reason: Some("仅 Android 支持生物识别".into()),
        })
    }
}

/// Enables biometric unlock for the unlocked session. The Keystore key is
/// user-auth-bound, so enabling still requires a biometric prompt in Kotlin.
#[tauri::command]
pub(crate) async fn enable_biometric(app: AppHandle) -> Result<BiometricStatus, CommandError> {
    #[cfg(target_os = "android")]
    {
        let state = app.state::<Mutex<SessionState>>();
        let vault_key = {
            let guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard
                .vault_key
                .as_ref()
                .ok_or(CommandError::Locked)?
                .clone()
        };
        let handle = crate::biometric::handle(&app).map_err(CommandError::Internal)?;
        let payload = serde_json::json!({ "key": vault_key.to_vec() });
        handle
            .run_mobile_plugin_async("enable", payload)
            .await
            .map_err(map_biometric_error)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Err(CommandError::InvalidInput("仅 Android 支持生物识别".into()))
    }
}

/// Disables biometric unlock after re-verifying the master password.
#[tauri::command]
pub(crate) async fn disable_biometric(
    app: AppHandle,
    password: String,
) -> Result<BiometricStatus, CommandError> {
    let password = Zeroizing::new(password);
    let paths = app.state::<AppPaths>();
    let blob_path = paths.data_dir.join("repo").join(passm_sync::VAULT_FILE);
    let blob = fs::read(&blob_path).map_err(|e| match e.kind() {
        ErrorKind::NotFound => CommandError::VaultFileMissing,
        _ => CommandError::Io(e),
    })?;
    let (_vault, _key) = unlock_vault(&password, &blob)?;
    #[cfg(target_os = "android")]
    {
        let handle = crate::biometric::handle(&app).map_err(CommandError::Internal)?;
        handle
            .run_mobile_plugin_async("disable", ())
            .await
            .map_err(map_biometric_error)
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Err(CommandError::InvalidInput("仅 Android 支持生物识别".into()))
    }
}

/// Unlocks the session from the Keystore-wrapped vault key after biometric or
/// device-credential authentication. The key stays in native memory.
#[tauri::command]
pub(crate) async fn unlock_biometric(app: AppHandle) -> Result<(), CommandError> {
    #[cfg(target_os = "android")]
    {
        #[derive(serde::Deserialize)]
        struct UnlockKey {
            key: Vec<u8>,
        }
        let handle = crate::biometric::handle(&app).map_err(CommandError::Internal)?;
        let unlocked: UnlockKey = handle
            .run_mobile_plugin_async("unlock", ())
            .await
            .map_err(map_biometric_error)?;
        if unlocked.key.len() != 32 {
            return Err(CommandError::Internal("invalid vault key length".into()));
        }
        let mut vault_key = [0u8; 32];
        vault_key.copy_from_slice(&unlocked.key);
        finish_unlock(&app, vault_key).await
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Err(CommandError::InvalidInput("仅 Android 支持生物识别".into()))
    }
}

#[cfg(target_os = "android")]
fn map_biometric_error(err: tauri::plugin::mobile::PluginInvokeError) -> CommandError {
    let msg = err.to_string();
    if msg.contains("key_invalidated") {
        CommandError::InvalidInput("生物识别密钥已失效，请用主密码解锁后重新开启".into())
    } else if msg.contains("not_enabled") {
        CommandError::InvalidInput("未开启生物识别".into())
    } else if msg.contains("unsupported") {
        CommandError::InvalidInput("当前系统不支持生物识别解锁".into())
    } else if msg.contains("biometric_error:13") {
        CommandError::InvalidInput("已取消生物识别".into())
    } else {
        CommandError::Internal(format!("生物识别失败: {msg}"))
    }
}

fn parse_entry_id(id: &str) -> Result<Uuid, CommandError> {
    Uuid::parse_str(id).map_err(|_| CommandError::InvalidInput("无效的条目 ID".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use passm_crypto::envelope;
    use passm_crypto::KdfParams;
    use passm_vault::Vault;
    use tempfile::tempdir;

    fn input(title: &str, username: &str) -> EntryInput {
        EntryInput {
            title: title.to_string(),
            username: username.to_string(),
            password: "pw".to_string(),
            url: "https://example.com".to_string(),
            notes: "notes".to_string(),
        }
    }

    fn vault_with(entries: Vec<Entry>) -> Vault {
        Vault { entries }
    }

    // ---- CRUD ----

    #[test]
    fn create_entry_adds_version_1_entry() {
        let mut vault = Vault::empty();
        let entry = create_entry(&mut vault, &input("GitHub", "alice"), "dev-1");
        assert_eq!(entry.version, 1);
        assert!(!entry.deleted);
        assert_eq!(entry.device_id, "dev-1");
        assert_eq!(entry.title, "GitHub");
        assert_eq!(vault.entries.len(), 1);
    }

    #[test]
    fn update_entry_bumps_version_and_updates_fields() {
        let mut vault = Vault::empty();
        let created = create_entry(&mut vault, &input("GitHub", "alice"), "dev-1");
        let updated =
            update_entry(&mut vault, created.id, &input("GitLab", "bob"), "dev-2").unwrap();
        assert_eq!(updated.version, 2);
        assert_eq!(updated.title, "GitLab");
        assert_eq!(updated.username, "bob");
        assert_eq!(updated.device_id, "dev-2");
        assert_eq!(vault.entries.len(), 1);
    }

    #[test]
    fn update_entry_missing_id_errors() {
        let mut vault = Vault::empty();
        let err = update_entry(&mut vault, Uuid::new_v4(), &input("x", "y"), "dev-1").unwrap_err();
        assert_eq!(err.to_string(), "条目不存在");
    }

    #[test]
    fn delete_entry_marks_tombstone_and_bumps() {
        let mut vault = Vault::empty();
        let created = create_entry(&mut vault, &input("GitHub", "alice"), "dev-1");
        let deleted = delete_entry(&mut vault, created.id, "dev-2").unwrap();
        assert!(deleted.deleted);
        assert_eq!(deleted.version, 2);
        assert_eq!(deleted.device_id, "dev-2");
    }

    #[test]
    fn delete_entry_missing_id_errors() {
        let mut vault = Vault::empty();
        let err = delete_entry(&mut vault, Uuid::new_v4(), "dev-1").unwrap_err();
        assert_eq!(err.to_string(), "条目不存在");
    }

    #[test]
    fn list_entries_excludes_deleted_and_sorts_by_id() {
        let mut vault = Vault::empty();
        let a = create_entry(&mut vault, &input("A", "a"), "dev-1");
        let b = create_entry(&mut vault, &input("B", "b"), "dev-1");
        delete_entry(&mut vault, a.id, "dev-1").unwrap();
        let listed = list_entries(&vault);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, b.id);
    }

    #[test]
    fn get_entry_returns_entry_and_none_for_deleted_or_missing() {
        let mut vault = Vault::empty();
        let created = create_entry(&mut vault, &input("GitHub", "alice"), "dev-1");
        assert_eq!(get_entry(&vault, created.id).unwrap().title, "GitHub");
        assert!(get_entry(&vault, Uuid::new_v4()).is_none());
        delete_entry(&mut vault, created.id, "dev-1").unwrap();
        assert!(get_entry(&vault, created.id).is_none());
    }

    // ---- Search ----

    #[test]
    fn search_is_case_insensitive() {
        let mut vault = Vault::empty();
        create_entry(
            &mut vault,
            &EntryInput {
                title: "GitHub Login".into(),
                username: "alice@example.com".into(),
                password: "pw".into(),
                url: "https://github.com".into(),
                notes: "".into(),
            },
            "dev-1",
        );
        assert_eq!(search_entries(&vault, "github").len(), 1);
        assert_eq!(search_entries(&vault, "GITHUB").len(), 1);
        assert_eq!(search_entries(&vault, "ALICE").len(), 1);
        assert_eq!(search_entries(&vault, "example.com").len(), 1);
    }

    #[test]
    fn search_multi_term_requires_all_terms() {
        let mut vault = Vault::empty();
        create_entry(
            &mut vault,
            &input("GitHub Login", "alice@example.com"),
            "dev-1",
        );
        create_entry(
            &mut vault,
            &input("GitLab Login", "bob@example.com"),
            "dev-1",
        );
        assert_eq!(search_entries(&vault, "github alice").len(), 1);
        assert_eq!(search_entries(&vault, "github bob").len(), 0);
        assert_eq!(search_entries(&vault, "login").len(), 2);
    }

    #[test]
    fn search_excludes_deleted_entries() {
        let mut vault = Vault::empty();
        let created = create_entry(&mut vault, &input("GitHub", "alice"), "dev-1");
        delete_entry(&mut vault, created.id, "dev-1").unwrap();
        assert!(search_entries(&vault, "github").is_empty());
    }

    #[test]
    fn search_empty_query_returns_all_live_entries() {
        let mut vault = Vault::empty();
        create_entry(&mut vault, &input("A", "a"), "dev-1");
        create_entry(&mut vault, &input("B", "b"), "dev-1");
        assert_eq!(search_entries(&vault, "").len(), 2);
        assert_eq!(search_entries(&vault, "   ").len(), 2);
    }

    // ---- generate_password ----

    #[test]
    fn generate_password_respects_length() {
        assert_eq!(generate_password_pure(16).len(), 16);
        assert_eq!(generate_password_pure(8).len(), 8);
        assert_eq!(generate_password_pure(128).len(), 128);
    }

    #[test]
    fn generate_password_clamps_length() {
        assert_eq!(generate_password_pure(4).len(), 8);
        assert_eq!(generate_password_pure(0).len(), 8);
        assert_eq!(generate_password_pure(200).len(), 128);
    }

    #[test]
    fn generate_password_uses_only_charset() {
        let charset: Vec<char> = PASSWORD_CHARSET.chars().collect();
        for _ in 0..20 {
            let pw = generate_password_pure(32);
            assert!(pw.chars().all(|c| charset.contains(&c)));
        }
    }

    #[test]
    fn generate_password_different_outputs() {
        let a = generate_password_pure(32);
        let b = generate_password_pure(32);
        assert_ne!(a, b);
    }

    // ---- unlock (via envelope fixture) ----

    fn fixture_blob(password: &str, vault: &Vault) -> Vec<u8> {
        let params = KdfParams {
            mem_kib: 1024,
            iterations: 1,
            parallelism: 1,
        };
        let salt = [0x42; 32];
        let master = passm_crypto::derive_master_key(password.as_bytes(), &salt, &params).unwrap();
        let key = passm_crypto::derive_vault_key(&master).unwrap();
        envelope::encrypt(&key, &params, salt, &vault.canonical_json().unwrap()).unwrap()
    }

    #[test]
    fn unlock_vault_correct_password_succeeds() {
        let vault = vault_with(vec![Entry::new(
            "GitHub".into(),
            "alice".into(),
            "pw".into(),
            "https://github.com".into(),
            "".into(),
            "dev-1".into(),
        )]);
        let blob = fixture_blob("correct password", &vault);
        let (decrypted, key) = unlock_vault("correct password", &blob).unwrap();
        assert_eq!(
            decrypted.canonical_json().unwrap(),
            vault.canonical_json().unwrap()
        );
        assert_eq!(key.len(), 32);
    }

    #[test]
    fn unlock_vault_wrong_password_errors_with_chinese_message() {
        let blob = fixture_blob("correct password", &Vault::empty());
        let err = unlock_vault("wrong password", &blob).unwrap_err();
        assert_eq!(err.to_string(), "密码错误");
    }

    #[test]
    fn unlock_vault_corrupt_blob_errors() {
        let err = unlock_vault("any", b"not an envelope").unwrap_err();
        assert_eq!(err.to_string(), "保险库文件损坏");
    }

    // ---- re-encrypt salt invariant (T6) ----

    #[test]
    fn reencrypt_reuses_header_salt_and_params() {
        let params = KdfParams {
            mem_kib: 1024,
            iterations: 1,
            parallelism: 1,
        };
        let salt = [0x42; 32];
        let key = [0x11; 32];
        let vault = vault_with(vec![Entry::new(
            "GitHub".into(),
            "alice".into(),
            "pw".into(),
            "https://github.com".into(),
            "".into(),
            "dev-1".into(),
        )]);
        let blob =
            envelope::encrypt(&key, &params, salt, &vault.canonical_json().unwrap()).unwrap();
        let new_blob = reencrypt_vault(&key, &blob, &vault).unwrap();
        let header = envelope::parse_header(&new_blob).unwrap();
        assert_eq!(header.params, params);
        assert_eq!(header.salt, salt);
        assert_eq!(
            envelope::decrypt(&key, &new_blob).unwrap(),
            vault.canonical_json().unwrap()
        );
    }

    #[test]
    fn crud_mutation_survives_reencrypt_roundtrip() {
        let key = [0x11; 32];
        let params = KdfParams {
            mem_kib: 1024,
            iterations: 1,
            parallelism: 1,
        };
        let salt = [0x42; 32];
        let mut vault = Vault::empty();
        let blob =
            envelope::encrypt(&key, &params, salt, &vault.canonical_json().unwrap()).unwrap();
        create_entry(&mut vault, &input("GitHub", "alice"), "dev-1");
        let new_blob = reencrypt_vault(&key, &blob, &vault).unwrap();
        let plaintext = envelope::decrypt(&key, &new_blob).unwrap();
        let decrypted: Vault = serde_json::from_slice(&plaintext).unwrap();
        assert_eq!(
            decrypted.canonical_json().unwrap(),
            vault.canonical_json().unwrap()
        );
        assert_eq!(list_entries(&decrypted).len(), 1);
    }

    // ---- copy timer decision ----

    #[test]
    fn should_clear_clipboard_true_when_value_unchanged() {
        assert!(should_clear_clipboard("secret", "secret"));
    }

    #[test]
    fn should_clear_clipboard_false_when_value_changed() {
        assert!(!should_clear_clipboard("secret", "something else"));
        assert!(!should_clear_clipboard("secret", ""));
    }

    // ---- sync config store ----

    #[test]
    fn save_then_load_sync_config_roundtrip() {
        let dir = tempdir().unwrap();
        let config = SyncConfig {
            remote_url: "https://github.com/acme/passm.git".into(),
        };
        save_sync_config(dir.path(), &config).unwrap();
        assert_eq!(load_sync_config(dir.path()).unwrap(), Some(config));
    }

    #[test]
    fn load_missing_sync_config_returns_none() {
        let dir = tempdir().unwrap();
        assert_eq!(load_sync_config(dir.path()).unwrap(), None);
    }

    // ---- first-use vault creation ----

    #[test]
    fn create_vault_blob_unlocks_with_same_password() {
        let (blob, _key) = create_vault_blob("hunter2").unwrap();
        assert!(blob.starts_with(b"PASSM1"));
        let (vault, _key2) = unlock_vault("hunter2", &blob).unwrap();
        assert!(vault.entries.is_empty());
    }

    #[test]
    fn create_vault_blob_rejects_wrong_password() {
        let (blob, _key) = create_vault_blob("right").unwrap();
        assert!(matches!(
            unlock_vault("wrong", &blob),
            Err(CommandError::WrongPassword)
        ));
    }

    #[test]
    fn create_vault_blob_uses_fresh_salt_each_call() {
        let (blob_a, _) = create_vault_blob("pw").unwrap();
        let (blob_b, _) = create_vault_blob("pw").unwrap();
        assert_ne!(
            blob_a, blob_b,
            "same password must still randomize salt+nonce"
        );
    }

    // ---- Chinese error messages ----

    #[test]
    fn chinese_error_messages() {
        assert_eq!(CommandError::Locked.to_string(), "请先解锁");
        assert_eq!(CommandError::WrongPassword.to_string(), "密码错误");
        assert_eq!(CommandError::SyncNotConfigured.to_string(), "同步未配置");
        assert_eq!(CommandError::EntryNotFound.to_string(), "条目不存在");
        assert_eq!(
            CommandError::VaultFileMissing.to_string(),
            "保险库文件不存在"
        );
        assert_eq!(
            CommandError::Sync(SyncError::PatMissing).to_string(),
            "同步未配置"
        );
    }
}
