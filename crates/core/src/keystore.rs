//! OS credential store for provider API keys.
//!
//! Keys leave `config.json` only after the store write has been read back and
//! matches. If the store is missing or refuses a write, callers keep today's
//! behaviour (the key stays in the file). Key values are never logged and never
//! appear in error text produced here.
//!
//! The OS store is opt-in per process ([`enable_os_store`]), called by the
//! desktop and CLI entry points. Libraries and tests never touch it unless they
//! pass an explicit [`SecretStore`] to `AppConfig::load_with` / `save_with`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

/// Service name under which entries appear in the OS credential manager.
pub const SERVICE: &str = "project-locust";

/// Store failure. The message never contains a secret value.
#[derive(Clone, Debug)]
pub struct StoreError(pub String);

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StoreError {}

pub trait SecretStore: Send + Sync {
    /// `Ok(None)` means the account has no entry.
    fn get(&self, account: &str) -> Result<Option<String>, StoreError>;
    fn set(&self, account: &str, secret: &str) -> Result<(), StoreError>;
    /// Deleting a missing entry succeeds.
    fn delete(&self, account: &str) -> Result<(), StoreError>;
}

/// In-memory store for tests, with switches to simulate an unavailable store.
#[derive(Default)]
pub struct MemoryStore {
    entries: Mutex<HashMap<String, String>>,
    pub fail_reads: std::sync::atomic::AtomicBool,
    pub fail_writes: std::sync::atomic::AtomicBool,
    /// Fail only `delete` (reads and writes keep working).
    pub fail_deletes: std::sync::atomic::AtomicBool,
    /// Accept writes but return a different value on read (unconfirmed write).
    pub corrupt_reads: std::sync::atomic::AtomicBool,
}

impl MemoryStore {
    pub fn peek(&self, account: &str) -> Option<String> {
        self.entries.lock().unwrap().get(account).cloned()
    }
    pub fn len(&self) -> usize {
        self.entries.lock().unwrap().len()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl SecretStore for MemoryStore {
    fn get(&self, account: &str) -> Result<Option<String>, StoreError> {
        use std::sync::atomic::Ordering::SeqCst;
        if self.fail_reads.load(SeqCst) {
            return Err(StoreError("store unavailable".into()));
        }
        let value = self.entries.lock().unwrap().get(account).cloned();
        Ok(if self.corrupt_reads.load(SeqCst) {
            value.map(|_| "corrupted".to_owned())
        } else {
            value
        })
    }
    fn set(&self, account: &str, secret: &str) -> Result<(), StoreError> {
        if self.fail_writes.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(StoreError("store unavailable".into()));
        }
        self.entries
            .lock()
            .unwrap()
            .insert(account.to_owned(), secret.to_owned());
        Ok(())
    }
    fn delete(&self, account: &str) -> Result<(), StoreError> {
        use std::sync::atomic::Ordering::SeqCst;
        if self.fail_writes.load(SeqCst) || self.fail_deletes.load(SeqCst) {
            return Err(StoreError("store unavailable".into()));
        }
        self.entries.lock().unwrap().remove(account);
        Ok(())
    }
}

#[cfg(any(windows, target_os = "macos"))]
struct OsStore;

#[cfg(any(windows, target_os = "macos"))]
impl OsStore {
    fn entry(account: &str) -> Result<keyring::Entry, StoreError> {
        keyring::Entry::new(SERVICE, account).map_err(|e| StoreError(e.to_string()))
    }
}

#[cfg(any(windows, target_os = "macos"))]
impl SecretStore for OsStore {
    fn get(&self, account: &str) -> Result<Option<String>, StoreError> {
        match Self::entry(account)?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(StoreError(e.to_string())),
        }
    }
    fn set(&self, account: &str, secret: &str) -> Result<(), StoreError> {
        Self::entry(account)?
            .set_password(secret)
            .map_err(|e| StoreError(e.to_string()))
    }
    fn delete(&self, account: &str) -> Result<(), StoreError> {
        match Self::entry(account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(StoreError(e.to_string())),
        }
    }
}

struct Installed {
    store: Arc<dyn SecretStore>,
    /// Config file this store serves; `None` means the default profile path.
    path: Option<std::path::PathBuf>,
}

static OS_STORE: OnceLock<Installed> = OnceLock::new();

/// Turn on the OS credential store for this process (Windows Credential
/// Manager, macOS Keychain). Returns false where unsupported (Linux keeps the
/// 0600 config file) or when the store cannot be initialized.
pub fn enable_os_store() -> bool {
    #[cfg(any(windows, target_os = "macos"))]
    {
        if let Err(e) = keyring::Entry::store_status() {
            tracing::warn!("OS credential store unavailable ({e}); keys stay in config.json");
            return false;
        }
        let _ = OS_STORE.set(Installed {
            store: Arc::new(OsStore),
            path: None,
        });
        true
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        false
    }
}

/// Install a store for one explicit config path (first install wins). For
/// tests of consumers such as the CLI; production uses [`enable_os_store`].
#[doc(hidden)]
pub fn install_store_for_path(path: std::path::PathBuf, store: Arc<dyn SecretStore>) -> bool {
    OS_STORE
        .set(Installed {
            store,
            path: Some(path),
        })
        .is_ok()
}

/// The process-wide store, only for the default profile. An isolated profile
/// (`LOCUST_DATA_DIR`) or a custom `--config` path stays self-contained.
pub(crate) fn global_store_for(path: &std::path::Path) -> Option<&'static dyn SecretStore> {
    let installed = OS_STORE.get()?;
    match &installed.path {
        Some(served) => (served == path).then_some(installed.store.as_ref()),
        None => {
            if std::env::var_os("LOCUST_DATA_DIR").is_some_and(|p| !p.is_empty()) {
                return None;
            }
            (path == crate::config::AppConfig::default_path()).then_some(installed.store.as_ref())
        }
    }
}
