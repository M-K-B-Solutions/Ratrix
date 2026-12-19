//! OS keyring passphrase management and encrypted SQLite session bootstrap (`crates/ratrix`).

use std::{
    ffi::OsString,
    fmt,
    fs::{File, OpenOptions, TryLockError},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

use ratrix_core::{
    CacheSettings, CoreCommand, MediaKeyLookup, MediaKeyProvider, PrivateCacheMode, SecretString,
};
use ratrix_ui::SessionBootstrapInfo;
use zeroize::Zeroizing;

const KEYRING_SERVICE: &str = "dev.ratrix.desktop";
const SESSION_ENVELOPE_FILENAME: &str = "ratrix_session.enc";

/// Trait abstracting OS keyring access so session bootstrap logic is 100% unit-testable.
pub trait SessionSecretStore: Send + Sync {
    fn probe_and_load(&self, account_key: &str) -> KeyringLookup;
    fn save_passphrase(&self, account_key: &str, passphrase: &str) -> Result<(), String>;
    fn delete_passphrase(&self, account_key: &str) -> Result<(), String>;
}

#[derive(Clone, PartialEq, Eq)]
pub enum KeyringLookup {
    Found(Zeroizing<String>),
    EmptyButAvailable,
    /// OS Secret Service / Credential Manager is locked, uninitialized, or refused access
    /// (`keyring::Error::NoStorageAccess`). Saved sessions on disk must NOT be discarded.
    Locked(String),
    Unavailable(String),
}

impl fmt::Debug for KeyringLookup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Found(_) => f.debug_tuple("Found").field(&"[REDACTED]").finish(),
            Self::EmptyButAvailable => f.write_str("EmptyButAvailable"),
            Self::Locked(reason) => f.debug_tuple("Locked").field(reason).finish(),
            Self::Unavailable(reason) => f.debug_tuple("Unavailable").field(reason).finish(),
        }
    }
}

/// Maps a raw `keyring::Error` into our structured [`KeyringLookup`] state.
pub fn classify_keyring_error(err: keyring::Error) -> KeyringLookup {
    match err {
        keyring::Error::NoEntry => KeyringLookup::EmptyButAvailable,
        keyring::Error::NoStorageAccess(inner) => KeyringLookup::Locked(inner.to_string()),
        other => KeyringLookup::Unavailable(other.to_string()),
    }
}

/// Native Linux (`sync-secret-service` + `crypto-rust`) / Windows (`windows-native`) OS keyring store.
pub struct OsKeyringSecretStore;

impl SessionSecretStore for OsKeyringSecretStore {
    fn probe_and_load(&self, account_key: &str) -> KeyringLookup {
        let entry = match keyring::Entry::new(KEYRING_SERVICE, account_key) {
            Ok(e) => e,
            Err(err) => return classify_keyring_error(err),
        };
        match entry.get_password() {
            Ok(secret) => KeyringLookup::Found(Zeroizing::new(secret)),
            Err(err) => classify_keyring_error(err),
        }
    }

    fn save_passphrase(&self, account_key: &str, passphrase: &str) -> Result<(), String> {
        let entry = keyring::Entry::new(KEYRING_SERVICE, account_key)
            .map_err(|e| format!("Failed to open OS keyring entry: {e}"))?;
        entry
            .set_password(passphrase)
            .map_err(|e| format!("Failed to persist passphrase in OS keyring: {e}"))
    }

    fn delete_passphrase(&self, account_key: &str) -> Result<(), String> {
        let entry = keyring::Entry::new(KEYRING_SERVICE, account_key)
            .map_err(|e| format!("Failed to open OS keyring entry: {e}"))?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(format!(
                "Failed to delete passphrase from OS keyring: {err}"
            )),
        }
    }
}

/// Resolves the session store directory, honoring `RATRIX_STORE_DIR` for side-by-side testing.
pub fn resolve_store_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("RATRIX_STORE_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("ratrix")
        .join("session")
}

const INSTANCE_LOCK_FILENAME: &str = ".ratrix-instance.lock";

/// Error returned when acquiring [`StoreInstanceLock`] fails.
#[derive(Debug)]
pub enum InstanceLockError {
    /// Another Ratrix process already holds the lock for this store directory.
    AlreadyRunning,
    /// The lock file could not be created, opened, or locked.
    Io(std::io::Error),
}

impl fmt::Display for InstanceLockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning => {
                f.write_str("another Ratrix instance is already using this store directory")
            }
            Self::Io(err) => write!(f, "failed to acquire store directory instance lock: {err}"),
        }
    }
}

impl std::error::Error for InstanceLockError {}

/// Cross-platform exclusive lock held for the lifetime of a process for one `store_dir`.
///
/// Uses `std::fs::File::try_lock()` (`flock` on Unix, `LockFileEx` on Windows); distinct
/// `store_dir` paths (e.g. via `RATRIX_STORE_DIR`) lock independently.
pub struct StoreInstanceLock {
    _file: File,
}

impl StoreInstanceLock {
    /// Creates `store_dir` if needed and attempts to take the exclusive instance lock.
    pub fn acquire(store_dir: &Path) -> Result<Self, InstanceLockError> {
        std::fs::create_dir_all(store_dir).map_err(InstanceLockError::Io)?;
        let lock_path = store_dir.join(INSTANCE_LOCK_FILENAME);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(InstanceLockError::Io)?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(TryLockError::WouldBlock) => Err(InstanceLockError::AlreadyRunning),
            Err(TryLockError::Error(err)) => Err(InstanceLockError::Io(err)),
        }
    }
}

/// Derives a deterministic per-store-directory OS keyring account key via FNV-1a 64-bit hash.
///
/// Ensures side-by-side instances using `RATRIX_STORE_DIR` never overwrite each other's secrets.
pub fn derive_account_key(store_dir: &Path) -> String {
    format!("store-passphrase-{:016x}", fnv1a_store_hash(store_dir))
}

/// Derives a domain-separated OS keyring account key for the Option 3 private media cache.
///
/// Kept strictly separate from [`derive_account_key`] so wiping the media cache or toggling
/// `RamOnly` never invalidates the SQLite / `vodozemac` session passphrase.
pub fn derive_media_cache_account_key(store_dir: &Path) -> String {
    format!("media-cache-key-{:016x}", fnv1a_store_hash(store_dir))
}

/// Canonicalizes `store_dir` deterministically even before the directory exists on disk.
///
/// Resolves relative paths, strips trailing slashes and `.`/`..` segments, and canonicalizes
/// the longest existing ancestor so symlinked parents and pre-/post-creation lookups always
/// produce the exact same keyring account hash.
pub fn canonicalize_store_path(store_dir: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(store_dir) {
        return canon;
    }

    let absolute = if store_dir.is_absolute() {
        store_dir.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(store_dir)
    };

    // Lexically normalize `.` / `..` / trailing slashes first.
    let mut normalized = PathBuf::new();
    for comp in absolute.components() {
        match comp {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    normalized.pop();
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }

    // Walk upward until we find the longest existing ancestor and canonicalize it.
    let mut ancestor = normalized.clone();
    let mut missing_tail: Vec<OsString> = Vec::new();
    while !ancestor.as_os_str().is_empty() {
        if let Ok(canon_ancestor) = std::fs::canonicalize(&ancestor) {
            let mut resolved = canon_ancestor;
            for part in missing_tail.into_iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
        let Some(name) = ancestor.file_name().map(OsString::from) else {
            break;
        };
        missing_tail.push(name);
        if !ancestor.pop() {
            break;
        }
    }

    normalized
}

fn fnv1a_store_hash(store_dir: &Path) -> u64 {
    let normalized = canonicalize_store_path(store_dir);
    let raw = normalized.to_string_lossy();
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in raw.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Resolves the Public / Reusable disk LRU cache directory (`RATRIX_CACHE_DIR` override supported).
pub fn resolve_public_cache_dir(store_dir: &Path) -> PathBuf {
    if let Ok(custom) = std::env::var("RATRIX_CACHE_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if std::env::var("RATRIX_STORE_DIR")
        .ok()
        .is_some_and(|s| !s.trim().is_empty())
    {
        return store_dir.join("public_media");
    }
    dirs::cache_dir()
        .unwrap_or_else(|| store_dir.to_path_buf())
        .join("ratrix")
        .join("public_media")
}

/// Resolves the Private encrypted-at-rest room media cache directory scoped to `store_dir`.
pub fn resolve_private_cache_dir(store_dir: &Path) -> PathBuf {
    store_dir.join("private_media")
}

/// OS keyring-backed 32-byte key provider for [`ratrix_core::PrivateMediaCache`].
pub struct KeyringMediaKeyProvider {
    secret_store: Arc<dyn SessionSecretStore>,
    account_key: String,
    startup_probe_hint: Mutex<Option<MediaKeyLookup>>,
}

impl KeyringMediaKeyProvider {
    #[cfg(test)]
    pub fn new(secret_store: Arc<dyn SessionSecretStore>, store_dir: &Path) -> Self {
        Self::new_with_startup_probe(secret_store, store_dir, None)
    }

    /// Constructs a media key provider seeded with a one-shot startup probe result so
    /// startup `SplitMediaCache::open` reuses the single main-thread keyring probe instead
    /// of issuing a duplicate D-Bus round-trip.
    pub fn new_with_startup_probe(
        secret_store: Arc<dyn SessionSecretStore>,
        store_dir: &Path,
        startup_probe_hint: Option<MediaKeyLookup>,
    ) -> Self {
        let canonical = canonicalize_store_path(store_dir);
        Self {
            secret_store,
            account_key: derive_media_cache_account_key(&canonical),
            startup_probe_hint: Mutex::new(startup_probe_hint),
        }
    }
}

impl MediaKeyProvider for KeyringMediaKeyProvider {
    fn probe_and_load(&self) -> MediaKeyLookup {
        if let Some(hint) = self
            .startup_probe_hint
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            return hint;
        }
        match self.secret_store.probe_and_load(&self.account_key) {
            KeyringLookup::Found(hex_str) => match decode_hex_32(&hex_str) {
                Some(key) => MediaKeyLookup::Found(key),
                None => MediaKeyLookup::EmptyButAvailable,
            },
            KeyringLookup::EmptyButAvailable => MediaKeyLookup::EmptyButAvailable,
            KeyringLookup::Locked(reason) | KeyringLookup::Unavailable(reason) => {
                MediaKeyLookup::Unavailable(reason)
            }
        }
    }

    fn save_key(&self, key: &[u8; 32]) -> Result<(), String> {
        let mut hex = Zeroizing::new(String::with_capacity(64));
        for b in key {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        self.secret_store.save_passphrase(&self.account_key, &hex)
    }

    fn delete_key(&self) -> Result<(), String> {
        self.secret_store.delete_passphrase(&self.account_key)
    }
}

fn decode_hex_32(hex_str: &str) -> Option<Zeroizing<[u8; 32]>> {
    let trimmed = hex_str.trim();
    if trimmed.len() != 64 {
        return None;
    }
    let (chunks, rem) = trimmed.as_bytes().as_chunks::<2>();
    if !rem.is_empty() {
        return None;
    }
    let mut out = Zeroizing::new([0_u8; 32]);
    for (idx, chunk) in chunks.iter().enumerate() {
        let s = std::str::from_utf8(chunk).ok()?;
        out[idx] = u8::from_str_radix(s, 16).ok()?;
    }
    Some(out)
}

/// Generates a cryptographically random 256-bit hex passphrase using OS CSPRNG (`getrandom`).
pub fn generate_random_passphrase() -> Result<String, String> {
    let mut bytes = Zeroizing::new([0_u8; 32]);
    getrandom::fill(&mut *bytes).map_err(|e| format!("OS CSPRNG error: {e}"))?;
    let mut hex = String::with_capacity(64);
    for b in bytes.iter() {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

/// Removes `ratrix_session.enc*` and `.sqlite*` files in `store_dir` while preserving
/// preferences (`rtc_prefs.json`, `cache_prefs.json`) and media caches.
pub fn clean_local_session_store_files(store_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(store_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with(SESSION_ENVELOPE_FILENAME) || name.contains(".sqlite") {
            if let Err(err) = std::fs::remove_file(&path) {
                tracing::warn!(
                    ?err,
                    path = %path.display(),
                    "Failed to remove local session/SQLite file during reset"
                );
            }
        }
    }
}

/// Output of probing local session envelope & OS keyring at startup.
pub struct SessionBootstrap {
    pub ui_info: SessionBootstrapInfo,
    pub startup_restore: Option<CoreCommand>,
    startup_keyring_error: Option<String>,
}

impl SessionBootstrap {
    pub fn prepare(store_dir: PathBuf, secret_store: Arc<dyn SessionSecretStore>) -> Self {
        let _ = std::fs::create_dir_all(&store_dir);
        let store_dir = canonicalize_store_path(&store_dir);
        let account_key = derive_account_key(&store_dir);
        let has_saved_session = store_dir.join(SESSION_ENVELOPE_FILENAME).is_file();
        let default_homeserver = std::env::var("RATRIX_SYNAPSE_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "https://matrix.org".to_owned());

        let (keyring_available, cached_secret, startup_keyring_error) = match secret_store
            .probe_and_load(&account_key)
        {
            KeyringLookup::Found(secret) => (true, Some(secret), None),
            KeyringLookup::EmptyButAvailable => (true, None, None),
            KeyringLookup::Locked(reason) => {
                tracing::info!(
                    %reason,
                    has_saved_session,
                    "OS keyring is locked or uninitialized (NoStorageAccess); falling back to manual passphrase without discarding saved session"
                );
                (false, None, Some(reason))
            }
            KeyringLookup::Unavailable(reason) => {
                tracing::info!(
                    %reason,
                    has_saved_session,
                    "OS keyring unavailable; falling back to explicit passphrase prompt"
                );
                (false, None, Some(reason))
            }
        };

        let startup_restore = if has_saved_session {
            cached_secret.map(|store_passphrase| CoreCommand::RestoreSession {
                store_dir: store_dir.clone(),
                store_passphrase: SecretString::new((*store_passphrase).clone()),
            })
        } else {
            None
        };

        // Shared mutex serializes keyring read/write/delete operations for this store_dir so
        // logout deletion can never race an immediate re-login.
        let keyring_op_lock = Arc::new(Mutex::new(()));

        let store_for_resolve = Arc::clone(&secret_store);
        let key_for_resolve = account_key.clone();
        let lock_for_resolve = Arc::clone(&keyring_op_lock);
        let resolve_or_create_passphrase: Arc<dyn Fn() -> Result<String, String> + Send + Sync> =
            Arc::new(move || {
                let _guard = lock_for_resolve.lock().unwrap_or_else(|p| p.into_inner());
                match store_for_resolve.probe_and_load(&key_for_resolve) {
                    KeyringLookup::Found(existing) => Ok((*existing).clone()),
                    KeyringLookup::EmptyButAvailable => {
                        let generated = generate_random_passphrase()?;
                        store_for_resolve.save_passphrase(&key_for_resolve, &generated)?;
                        Ok(generated)
                    }
                    KeyringLookup::Locked(reason) => Err(format!(
                        "OS keyring is locked or inaccessible ({reason}). Enter a local store passphrase below to continue."
                    )),
                    KeyringLookup::Unavailable(reason) => Err(format!(
                        "OS keyring became unavailable ({reason}). Enter a local store passphrase below to continue."
                    )),
                }
            });

        let store_for_clear = Arc::clone(&secret_store);
        let key_for_clear = account_key.clone();
        let lock_for_clear = Arc::clone(&keyring_op_lock);
        let clear_saved_passphrase: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _guard = lock_for_clear.lock().unwrap_or_else(|p| p.into_inner());
            if let Err(err) = store_for_clear.delete_passphrase(&key_for_clear) {
                tracing::debug!(%err, "Non-fatal error clearing OS keyring passphrase on logout");
            }
        });

        let store_dir_for_reset = store_dir.clone();
        let clear_for_reset = Arc::clone(&clear_saved_passphrase);
        let clear_local_session_store: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            clear_for_reset();
            clean_local_session_store_files(&store_dir_for_reset);
        });

        Self {
            ui_info: SessionBootstrapInfo {
                store_dir,
                has_saved_session,
                keyring_available,
                default_homeserver,
                resolve_or_create_passphrase,
                clear_saved_passphrase,
                clear_local_session_store,
            },
            startup_restore,
            startup_keyring_error,
        }
    }

    /// Computes a one-shot startup hint for [`KeyringMediaKeyProvider`] so `SplitMediaCache::open`
    /// reuses the single main-thread keyring probe instead of issuing a second D-Bus call.
    pub fn startup_media_probe_hint(&self, cache_prefs_path: &Path) -> Option<MediaKeyLookup> {
        if let Some(ref reason) = self.startup_keyring_error {
            return Some(MediaKeyLookup::Unavailable(reason.clone()));
        }
        let settings = std::fs::read(cache_prefs_path)
            .ok()
            .and_then(|raw| serde_json::from_slice::<CacheSettings>(&raw).ok())
            .unwrap_or_default();
        if settings.private_mode == PrivateCacheMode::RamOnly {
            // In RamOnly mode, SplitMediaCache only checks keyring availability at startup.
            Some(MediaKeyLookup::EmptyButAvailable)
        } else {
            // EncryptedAtRest requires reading the domain-separated 32-byte media key.
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
    };

    use ratrix_core::CoreCommand;
    use tempfile::TempDir;

    use super::{
        derive_account_key, derive_media_cache_account_key, generate_random_passphrase,
        KeyringLookup, KeyringMediaKeyProvider, SessionBootstrap, SessionSecretStore,
        SESSION_ENVELOPE_FILENAME,
    };
    use ratrix_core::{MediaKeyLookup, MediaKeyProvider};
    use zeroize::Zeroizing;

    #[derive(Default)]
    struct MemorySecretStore {
        entries: Mutex<HashMap<String, String>>,
        unavailable: bool,
    }

    impl SessionSecretStore for MemorySecretStore {
        fn probe_and_load(&self, account_key: &str) -> KeyringLookup {
            if self.unavailable {
                return KeyringLookup::Unavailable("daemon stopped".to_owned());
            }
            match self
                .entries
                .lock()
                .expect("mutex")
                .get(account_key)
                .cloned()
            {
                Some(pw) => KeyringLookup::Found(Zeroizing::new(pw)),
                None => KeyringLookup::EmptyButAvailable,
            }
        }

        fn save_passphrase(&self, account_key: &str, passphrase: &str) -> Result<(), String> {
            if self.unavailable {
                return Err("daemon stopped".to_owned());
            }
            self.entries
                .lock()
                .expect("mutex")
                .insert(account_key.to_owned(), passphrase.to_owned());
            Ok(())
        }

        fn delete_passphrase(&self, account_key: &str) -> Result<(), String> {
            self.entries.lock().expect("mutex").remove(account_key);
            Ok(())
        }
    }

    #[test]
    fn instance_lock_rejects_second_acquire_and_releases_on_drop() {
        let dir = TempDir::new().expect("tempdir");
        let store_dir = dir.path().join("session");

        let first = super::StoreInstanceLock::acquire(&store_dir).expect("first lock");
        assert!(matches!(
            super::StoreInstanceLock::acquire(&store_dir),
            Err(super::InstanceLockError::AlreadyRunning)
        ));

        drop(first);
        let _reacquired =
            super::StoreInstanceLock::acquire(&store_dir).expect("reacquire after drop");

        // Local session reset must never remove or break the instance lock file.
        super::clean_local_session_store_files(&store_dir);
        assert!(store_dir.join(super::INSTANCE_LOCK_FILENAME).is_file());
        assert!(super::StoreInstanceLock::acquire(&store_dir).is_err());
    }

    #[test]
    fn instance_locks_on_distinct_store_dirs_are_independent() {
        let base = TempDir::new().expect("tempdir");
        let dir_a = base.path().join("store-a");
        let dir_b = base.path().join("store-b");

        let _lock_a = super::StoreInstanceLock::acquire(&dir_a).expect("lock a");
        let _lock_b = super::StoreInstanceLock::acquire(&dir_b).expect("lock b");
    }

    #[test]
    fn distinct_store_dirs_derive_distinct_keyring_account_keys() {
        let k1 = derive_account_key(Path::new("/tmp/ratrix-alice"));
        let k2 = derive_account_key(Path::new("/tmp/ratrix-bob"));
        assert_ne!(k1, k2);
        assert!(k1.starts_with("store-passphrase-"));
        assert_eq!(k1, derive_account_key(Path::new("/tmp/ratrix-alice")));
    }

    #[test]
    fn random_passphrase_is_64_hex_chars() {
        let p1 = generate_random_passphrase().expect("csprng");
        let p2 = generate_random_passphrase().expect("csprng");
        assert_eq!(p1.len(), 64);
        assert!(p1.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(p1, p2);
    }

    #[test]
    fn bootstrap_generates_persists_and_auto_restores_per_store_dir() {
        let dir = TempDir::new().expect("tempdir");
        let store = Arc::new(MemorySecretStore::default());

        // 1. Fresh install: no session file, keyring empty -> generates & saves passphrase on login
        let boot1 = SessionBootstrap::prepare(dir.path().to_path_buf(), store.clone());
        assert!(boot1.ui_info.keyring_available);
        assert!(!boot1.ui_info.has_saved_session);
        assert!(boot1.startup_restore.is_none());

        let generated_pw = (boot1.ui_info.resolve_or_create_passphrase)().expect("persist");
        assert_eq!(generated_pw.len(), 64);

        // Simulate saved session envelope on disk
        std::fs::write(dir.path().join(SESSION_ENVELOPE_FILENAME), b"{}").expect("write");

        // 2. Restart: detects saved session + loads persisted passphrase -> CoreCommand::RestoreSession
        let boot2 = SessionBootstrap::prepare(dir.path().to_path_buf(), store.clone());
        assert!(boot2.ui_info.has_saved_session);
        assert!(matches!(
            boot2.startup_restore,
            Some(CoreCommand::RestoreSession { ref store_passphrase, .. }) if store_passphrase.expose() == generated_pw
        ));

        // 3. Explicit logout clears the saved keyring passphrase and regenerates on next login
        (boot2.ui_info.clear_saved_passphrase)();
        let boot3 = SessionBootstrap::prepare(dir.path().to_path_buf(), store);
        assert!(boot3.startup_restore.is_none());
        let regenerated_pw = (boot3.ui_info.resolve_or_create_passphrase)().expect("regenerate");
        assert_ne!(regenerated_pw, generated_pw);
    }

    #[test]
    fn unavailable_keyring_requires_manual_passphrase_without_crashing() {
        let dir = TempDir::new().expect("tempdir");
        std::fs::write(dir.path().join(SESSION_ENVELOPE_FILENAME), b"{}").expect("write");
        let store = Arc::new(MemorySecretStore {
            unavailable: true,
            ..Default::default()
        });

        let boot = SessionBootstrap::prepare(dir.path().to_path_buf(), store);
        assert!(!boot.ui_info.keyring_available);
        assert!(boot.ui_info.has_saved_session);
        assert!(boot.startup_restore.is_none());
    }

    #[test]
    fn media_cache_keyring_key_is_distinct_from_session_passphrase_key() {
        let dir_a = Path::new("/tmp/ratrix-media-alice");
        let dir_b = Path::new("/tmp/ratrix-media-bob");

        let session_a = derive_account_key(dir_a);
        let media_a = derive_media_cache_account_key(dir_a);
        let media_b = derive_media_cache_account_key(dir_b);

        assert_ne!(session_a, media_a);
        assert_ne!(media_a, media_b);
        assert!(media_a.starts_with("media-cache-key-"));

        let store = Arc::new(MemorySecretStore::default());
        let provider = KeyringMediaKeyProvider::new(store, dir_a);
        assert!(matches!(
            provider.probe_and_load(),
            MediaKeyLookup::EmptyButAvailable
        ));
        let key = [0x42_u8; 32];
        provider.save_key(&key).expect("save key");
        match provider.probe_and_load() {
            MediaKeyLookup::Found(loaded) => assert_eq!(*loaded, key),
            _ => panic!("expected saved 32-byte key"),
        }
        provider.delete_key().expect("delete key");
        assert!(matches!(
            provider.probe_and_load(),
            MediaKeyLookup::EmptyButAvailable
        ));
    }

    #[test]
    fn keyring_lookup_found_redacts_secret_in_debug() {
        let lookup = KeyringLookup::Found(Zeroizing::new("super-secret-hex-key-999".to_owned()));
        let dbg = format!("{lookup:?}");
        assert!(!dbg.contains("super-secret-hex-key-999"));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn fnv1a_store_hash_stable_before_and_after_dir_creation_trailing_slash_and_symlink() {
        let base = TempDir::new().expect("tempdir");
        let target_dir = base.path().join("nested").join("session");
        let with_trailing = PathBuf::from(format!("{}/", target_dir.display()));
        let with_dot = base.path().join("nested").join(".").join("session");

        // Before `store_dir` exists on disk:
        let key_before = derive_account_key(&target_dir);
        let key_trailing_before = derive_account_key(&with_trailing);
        let key_dot_before = derive_account_key(&with_dot);
        let media_before = derive_media_cache_account_key(&target_dir);

        assert_eq!(key_before, key_trailing_before);
        assert_eq!(key_before, key_dot_before);

        // Symlinked ancestor before creation (Linux):
        #[cfg(target_os = "linux")]
        let link_session = {
            let link_parent = base.path().join("alias_link");
            std::os::unix::fs::symlink(base.path(), &link_parent).expect("create symlink");
            let linked = link_parent.join("nested").join("session");
            assert_eq!(derive_account_key(&linked), key_before);
            linked
        };

        // Create `store_dir` on disk (as login does) and re-hash:
        std::fs::create_dir_all(&target_dir).expect("create_dir_all");
        assert_eq!(derive_account_key(&target_dir), key_before);
        assert_eq!(derive_account_key(&with_trailing), key_before);
        assert_eq!(derive_account_key(&with_dot), key_before);
        assert_eq!(derive_media_cache_account_key(&target_dir), media_before);

        #[cfg(target_os = "linux")]
        assert_eq!(derive_account_key(&link_session), key_before);
    }

    #[test]
    fn no_storage_access_locked_keyring_preserves_saved_session_and_triggers_manual_unlock() {
        use super::classify_keyring_error;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        // 1. `keyring::Error::NoStorageAccess` maps explicitly to `KeyringLookup::Locked`.
        let locked_lookup = classify_keyring_error(keyring::Error::NoStorageAccess(Box::new(
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "collection locked"),
        )));
        assert!(matches!(locked_lookup, KeyringLookup::Locked(ref msg) if msg.contains("locked")));

        // 2. Startup with a Locked keyring preserves `has_saved_session` and keeps `ratrix_session.enc`.
        struct CountingLockedStore {
            probes: AtomicUsize,
            locked: AtomicBool,
            entries: Mutex<HashMap<String, String>>,
        }
        impl SessionSecretStore for CountingLockedStore {
            fn probe_and_load(&self, account_key: &str) -> KeyringLookup {
                self.probes.fetch_add(1, Ordering::SeqCst);
                if self.locked.load(Ordering::SeqCst) {
                    return KeyringLookup::Locked("Secret Service locked".to_owned());
                }
                match self.entries.lock().unwrap().get(account_key).cloned() {
                    Some(pw) => KeyringLookup::Found(Zeroizing::new(pw)),
                    None => KeyringLookup::EmptyButAvailable,
                }
            }
            fn save_passphrase(&self, account_key: &str, passphrase: &str) -> Result<(), String> {
                if self.locked.load(Ordering::SeqCst) {
                    return Err("locked".to_owned());
                }
                self.entries
                    .lock()
                    .unwrap()
                    .insert(account_key.to_owned(), passphrase.to_owned());
                Ok(())
            }
            fn delete_passphrase(&self, account_key: &str) -> Result<(), String> {
                self.entries.lock().unwrap().remove(account_key);
                Ok(())
            }
        }

        let dir = TempDir::new().expect("tempdir");
        let envelope_path = dir.path().join(SESSION_ENVELOPE_FILENAME);
        let prefs_path = dir.path().join("rtc_prefs.json");
        std::fs::write(&envelope_path, b"encrypted-envelope").expect("write envelope");
        std::fs::write(&prefs_path, b"{\"room_drafts\":{}}").expect("write prefs");

        let store = Arc::new(CountingLockedStore {
            probes: AtomicUsize::new(0),
            locked: AtomicBool::new(true),
            entries: Mutex::new(HashMap::new()),
        });

        let boot = SessionBootstrap::prepare(dir.path().to_path_buf(), store.clone());
        assert!(!boot.ui_info.keyring_available);
        assert!(boot.ui_info.has_saved_session);
        assert!(boot.startup_restore.is_none());
        assert!(
            envelope_path.is_file(),
            "saved session must not be discarded"
        );

        // Media cache startup reuses the single startup probe instead of probing D-Bus again.
        let hint = boot.startup_media_probe_hint(&dir.path().join("cache_prefs.json"));
        let provider =
            KeyringMediaKeyProvider::new_with_startup_probe(store.clone(), dir.path(), hint);
        assert!(matches!(
            provider.probe_and_load(),
            MediaKeyLookup::Unavailable(_)
        ));
        assert_eq!(
            store.probes.load(Ordering::SeqCst),
            1,
            "startup should probe OS keyring only once"
        );

        // Runtime failure during resolve_or_create_passphrase returns an actionable error.
        let err = (boot.ui_info.resolve_or_create_passphrase)()
            .expect_err("locked keyring must error on resolve");
        assert!(err.contains("locked"));

        // Explicit local store reset removes ratrix_session.enc while preserving rtc_prefs.json.
        (boot.ui_info.clear_local_session_store)();
        assert!(!envelope_path.exists());
        assert!(
            prefs_path.is_file(),
            "rtc_prefs.json/drafts must be preserved"
        );
    }
}
