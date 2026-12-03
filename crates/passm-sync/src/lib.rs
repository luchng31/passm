//! passm-sync: git-backed sync (git2), PAT storage (encrypted file; one-time
//! keyring migration), device identity.

pub mod android_proxy;
pub mod device_id;
pub mod error;
pub mod git_repo;
pub mod pat_store;
pub mod sync_engine;
pub(crate) mod system_proxy;

pub use device_id::{load, load_or_create};
pub use error::SyncError;
pub use git_repo::{
    checkout_vault_file, commit_vault_file, current_branch, current_head, ensure_cert_store,
    ensure_clone, fetch, is_fast_forward, push, read_vault_from_ref, remote_head, repo_dir,
    write_vault_file,
};
pub use pat_store::{load_or_migrate, FilePatStore, KeyringPatStore, MockPatStore, PatStore};
pub use sync_engine::{backup_vault, sync, SyncOutcome, VAULT_FILE};
