//! OS keyring passphrase management and encrypted SQLite session bootstrap (`crates/ratrix`).

use std::{
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

use ratrix_core::{CoreCommand, MediaKeyLookup, MediaKeyProvider, SecretString};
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
    Unavailable(String),
}

impl fmt::Debug for KeyringLookup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Found(_) => f.debug_tuple("Found").field(&"[REDACTED]").finish(),
            Self::EmptyButAvailable => f.write_str("EmptyButAvailable"),
            Self::Unavailable(reason) => f.debug_tuple("Unavailable").field(reason).finish(),
        }
    }
}

/// Native Linux (`sync-secret-service` + `crypto-rust`) / Windows (`windows-native`) OS keyring store.
pub struct OsKeyringSecretStore;

impl SessionSecretStore for OsKeyringSecretStore {
    fn probe_and_load(&self, account_key: &str) -> KeyringLookup {
        let entry = match keyring::Entry::new(KEYRING_SERVICE, account_key) {
            Ok(e) => e,
            Err(err) => return KeyringLookup::Unavailable(err.to_string()),
        };
        match entry.get_password() {
            Ok(secret) => KeyringLookup::Found(Zeroizing::new(secret)),
            Err(keyring::Error::NoEntry) => KeyringLookup::EmptyButAvailable,
            Err(err) => KeyringLookup::Unavailable(err.to_string()),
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

fn fnv1a_store_hash(store_dir: &Path) -> u64 {
    let normalized = std::fs::canonicalize(store_dir).unwrap_or_else(|_| store_dir.to_path_buf());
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
}

impl KeyringMediaKeyProvider {
    pub fn new(secret_store: Arc<dyn SessionSecretStore>, store_dir: &Path) -> Self {
        Self {
            secret_store,
            account_key: derive_media_cache_account_key(store_dir),
        }
    }
}

impl MediaKeyProvider for KeyringMediaKeyProvider {
    fn probe_and_load(&self) -> MediaKeyLookup {
        match self.secret_store.probe_and_load(&self.account_key) {
            KeyringLookup::Found(hex_str) => match decode_hex_32(&hex_str) {
                Some(key) => MediaKeyLookup::Found(key),
                None => MediaKeyLookup::EmptyButAvailable,
            },
            KeyringLookup::EmptyButAvailable => MediaKeyLookup::EmptyButAvailable,
            KeyringLookup::Unavailable(reason) => MediaKeyLookup::Unavailable(reason),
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

/// Output of probing local session envelope & OS keyring at startup.
pub struct SessionBootstrap {
    pub ui_info: SessionBootstrapInfo,
    pub startup_restore: Option<CoreCommand>,
}

impl SessionBootstrap {
    pub fn prepare(store_dir: PathBuf, secret_store: Arc<dyn SessionSecretStore>) -> Self {
        let account_key = derive_account_key(&store_dir);
        let has_saved_session = store_dir.join(SESSION_ENVELOPE_FILENAME).is_file();
        let default_homeserver = std::env::var("RATRIX_SYNAPSE_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "https://matrix.org".to_owned());

        let (keyring_available, cached_secret) = match secret_store.probe_and_load(&account_key) {
            KeyringLookup::Found(secret) => (true, Some(secret)),
            KeyringLookup::EmptyButAvailable => (true, None),
            KeyringLookup::Unavailable(reason) => {
                tracing::info!(%reason, "OS keyring unavailable; falling back to explicit passphrase prompt");
                (false, None)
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

        let store_for_closure = Arc::clone(&secret_store);
        let key_for_closure = account_key.clone();
        let resolve_or_create_passphrase: Arc<dyn Fn() -> Result<String, String> + Send + Sync> =
            Arc::new(
                move || match store_for_closure.probe_and_load(&key_for_closure) {
                    KeyringLookup::Found(existing) => Ok((*existing).clone()),
                    KeyringLookup::EmptyButAvailable => {
                        let generated = generate_random_passphrase()?;
                        store_for_closure.save_passphrase(&key_for_closure, &generated)?;
                        Ok(generated)
                    }
                    KeyringLookup::Unavailable(reason) => Err(format!(
                        "OS keyring became unavailable ({reason}); enter a manual passphrase."
                    )),
                },
            );

        let clear_saved_passphrase: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Err(err) = secret_store.delete_passphrase(&account_key) {
                tracing::debug!(%err, "Non-fatal error clearing OS keyring passphrase on logout");
            }
        });

        Self {
            ui_info: SessionBootstrapInfo {
                store_dir,
                has_saved_session,
                keyring_available,
                default_homeserver,
                resolve_or_create_passphrase,
                clear_saved_passphrase,
            },
            startup_restore,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        path::Path,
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
}
