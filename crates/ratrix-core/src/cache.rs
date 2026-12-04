//! Option 3 Split Local Media Cache (`SPEC.md` §4.2).
//!
//! Strictly separates downloaded `mxc://` media into two security tiers:
//! 1. **Public / Reusable Tier** (MSC2545 emojis, stickers, future MSC4577 soundboard audio):
//!    plain SHA-256-hashed LRU disk cache with atomic writes and user-configurable MB cap.
//! 2. **Private Room Media Tier** (encrypted room photos/attachments):
//!    - `EncryptedAtRest` (default): `StoreCipher` (`matrix-sdk-store-encryption`) XChaCha20-Poly1305
//!      with keyed BLAKE3 filenames, encrypted LRU index, and a 32-byte key stored in the OS keyring.
//!    - `RamOnly`: zero disk writes; bounded `Zeroizing<Vec<u8>>` in-memory LRU wiped immediately
//!      on eviction, logout, or `CoreCommand::Shutdown` (also automatic fallback if OS keyring is absent).

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::Write as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex},
};

use matrix_sdk_store_encryption::StoreCipher;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::{Mutex as AsyncMutex, Notify, Semaphore};
use zeroize::Zeroizing;

/// Default size cap for the Public / Reusable disk LRU cache (`250 MB`).
pub const DEFAULT_PUBLIC_CACHE_MAX_MB: u32 = 250;

/// Quick-select preset caps offered in `Settings → Privacy & Cache`.
pub const PUBLIC_CACHE_PRESETS_MB: [u32; 5] = [50, 100, 250, 500, 1024];

/// Maximum single public asset cached on disk (`32 MB`).
pub const MAX_PUBLIC_SINGLE_ASSET_BYTES: usize = 32 * 1024 * 1024;

/// Default encrypted-at-rest disk LRU cap for private room media (`256 MB`).
pub const DEFAULT_PRIVATE_DISK_MAX_BYTES: u64 = 256 * 1024 * 1024;

/// Default bounded RAM-only LRU cap for private room media (`64 MB`).
pub const DEFAULT_PRIVATE_RAM_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum concurrent upstream public media downloads.
pub const MAX_CONCURRENT_PUBLIC_FETCHES: usize = 8;

const PUBLIC_INDEX_FILENAME: &str = "index.json";
const PRIVATE_CIPHER_KEY_FILENAME: &str = "cipher.key";
const PRIVATE_INDEX_FILENAME: &str = "index.enc";
const PRIVATE_KEY_TABLE_DOMAIN: &str = "ratrix.private_media.v1";

/// Storage mode for Private Room Media (`SPEC.md` §4.2).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PrivateCacheMode {
    /// Encrypted at rest on disk using `StoreCipher` + OS keyring master key.
    #[default]
    EncryptedAtRest,
    /// Zero disk writes; strictly bounded in-memory LRU wiped on logout or exit.
    RamOnly,
}

/// Persisted cache preferences (`<store_dir>/cache_prefs.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheSettings {
    pub private_mode: PrivateCacheMode,
    pub public_max_mb: u32,
}

impl CacheSettings {
    pub const PRIVATE_RAM_ONLY_ON_DESCRIPTION: &'static str =
        "Zero disk writes for private room media; decrypted attachments stay strictly in bounded RAM and are wiped on logout or exit.";
    pub const PRIVATE_RAM_ONLY_OFF_DESCRIPTION: &'static str =
        "Private room media is encrypted at rest with StoreCipher (XChaCha20-Poly1305) using a key stored in your OS keyring.";
    pub const PUBLIC_CACHE_DESCRIPTION: &'static str =
        "Stores reusable public custom emojis, stickers, and soundboard clips in a SHA-256-hashed disk LRU cache up to this limit.";

    #[inline]
    pub const fn public_max_bytes(self) -> u64 {
        (self.public_max_mb as u64).saturating_mul(1024 * 1024)
    }
}

impl Default for CacheSettings {
    fn default() -> Self {
        Self {
            private_mode: PrivateCacheMode::EncryptedAtRest,
            public_max_mb: DEFAULT_PUBLIC_CACHE_MAX_MB,
        }
    }
}

/// Live telemetry snapshot exposed to `ratrix-ui` (`Settings → Privacy & Cache`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheStats {
    pub effective_private_mode: PrivateCacheMode,
    pub keyring_available: bool,
    pub public_bytes_used: u64,
    pub public_item_count: usize,
    pub private_disk_bytes_used: u64,
    pub private_ram_bytes_used: u64,
}

/// Errors surfaced by the Split Local Media Cache.
#[derive(Debug, Error)]
pub enum CacheError {
    #[error("cache I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("cache serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("private cache cipher error: {0}")]
    Cipher(#[from] matrix_sdk_store_encryption::Error),
    #[error("OS keyring error: {0}")]
    Keyring(String),
}

/// Result of probing the OS keyring for the 32-byte private media cache key.
pub enum MediaKeyLookup {
    Found(Zeroizing<[u8; 32]>),
    EmptyButAvailable,
    Unavailable(String),
}

/// Abstraction over OS keyring storage for the private media cache master key.
pub trait MediaKeyProvider: Send + Sync + 'static {
    fn probe_and_load(&self) -> MediaKeyLookup;
    fn save_key(&self, key: &[u8; 32]) -> Result<(), String>;
    fn delete_key(&self) -> Result<(), String>;
}

/// Fallback provider used in headless/test environments without an OS keyring.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnavailableMediaKeyProvider;

impl MediaKeyProvider for UnavailableMediaKeyProvider {
    fn probe_and_load(&self) -> MediaKeyLookup {
        MediaKeyLookup::Unavailable("No OS keyring configured".to_owned())
    }

    fn save_key(&self, _key: &[u8; 32]) -> Result<(), String> {
        Err("No OS keyring configured".to_owned())
    }

    fn delete_key(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Decrypted/retrieved payload from either cache tier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedPublicBlob {
    pub mime_type: String,
    pub data: Arc<[u8]>,
}

/// Decrypted/retrieved private room attachment payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedPrivateAttachment {
    pub room_id: String,
    pub event_id: String,
    pub filename: String,
    pub mime_type: String,
    pub data: Arc<[u8]>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PublicEntryMeta {
    hash_hex: String,
    mime_type: String,
    size_bytes: u64,
    last_access: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PublicIndex {
    clock: u64,
    entries: BTreeMap<String, PublicEntryMeta>,
}

/// Plain hashed LRU disk cache for reusable public Matrix assets (`mxc://` emojis, stickers, audio).
pub struct PublicDiskLruCache {
    dir: PathBuf,
    max_bytes: u64,
    total_bytes: u64,
    index: PublicIndex,
    disk_enabled: bool,
}

impl PublicDiskLruCache {
    /// No-op disabled cache used only if both the configured cache dir and temp dir are unwritable.
    fn new_disabled(max_bytes: u64) -> Self {
        Self {
            dir: PathBuf::new(),
            max_bytes,
            total_bytes: 0,
            index: PublicIndex::default(),
            disk_enabled: false,
        }
    }

    /// Opens (or initializes) a public disk LRU cache at `dir` with `max_bytes` cap.
    pub fn open(dir: PathBuf, max_bytes: u64) -> Result<Self, CacheError> {
        std::fs::create_dir_all(&dir)?;

        let index_path = dir.join(PUBLIC_INDEX_FILENAME);
        let mut index = match std::fs::read(&index_path) {
            Ok(raw) => serde_json::from_slice::<PublicIndex>(&raw).unwrap_or_default(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => PublicIndex::default(),
            Err(err) => return Err(CacheError::Io(err)),
        };

        // Reconcile index entries with on-disk `.blob` files.
        let mut valid_blobs = HashSet::new();
        index.entries.retain(|_, meta| {
            let p = dir.join(format!("{}.blob", meta.hash_hex));
            if p.is_file() {
                valid_blobs.insert(format!("{}.blob", meta.hash_hex));
                true
            } else {
                false
            }
        });

        if let Ok(read_dir) = std::fs::read_dir(&dir) {
            for entry in read_dir.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if name.ends_with(".blob") && !valid_blobs.contains(name) {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }

        let total_bytes: u64 = index.entries.values().map(|e| e.size_bytes).sum();
        let mut cache = Self {
            dir,
            max_bytes,
            total_bytes,
            index,
            disk_enabled: true,
        };
        cache.evict_to_fit()?;
        cache.persist_index()?;
        Ok(cache)
    }

    pub fn hash_key_hex(key: &str) -> String {
        let digest = Sha256::digest(key.as_bytes());
        hex_encode(&digest)
    }

    #[inline]
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    #[inline]
    pub fn item_count(&self) -> usize {
        self.index.entries.len()
    }

    #[inline]
    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    /// Reads an entry from disk, promoting its LRU access timestamp.
    pub fn get(&mut self, key: &str) -> Option<CachedPublicBlob> {
        if !self.disk_enabled {
            return None;
        }
        let meta = self.index.entries.get(key)?.clone();
        let blob_path = self.dir.join(format!("{}.blob", meta.hash_hex));
        let Ok(bytes) = std::fs::read(&blob_path) else {
            if let Some(removed) = self.index.entries.remove(key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.size_bytes);
                let _ = self.persist_index();
            }
            return None;
        };

        self.index.clock = self.index.clock.saturating_add(1);
        let new_clock = self.index.clock;
        if let Some(entry) = self.index.entries.get_mut(key) {
            entry.last_access = new_clock;
        }
        let _ = self.persist_index();

        Some(CachedPublicBlob {
            mime_type: meta.mime_type,
            data: Arc::from(bytes),
        })
    }

    /// Writes `bytes` atomically under `SHA-256(key).blob` and evicts oldest entries above cap.
    pub fn put(&mut self, key: &str, mime_type: &str, bytes: &[u8]) -> Result<(), CacheError> {
        if !self.disk_enabled {
            return Ok(());
        }
        if bytes.len() > MAX_PUBLIC_SINGLE_ASSET_BYTES || (bytes.len() as u64) > self.max_bytes {
            return Ok(());
        }

        let hash_hex = Self::hash_key_hex(key);
        let blob_path = self.dir.join(format!("{hash_hex}.blob"));
        atomic_write_file(&self.dir, &blob_path, bytes, false)?;

        let size_bytes = bytes.len() as u64;
        if let Some(prev) = self.index.entries.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.size_bytes);
        }

        self.index.clock = self.index.clock.saturating_add(1);
        self.index.entries.insert(
            key.to_owned(),
            PublicEntryMeta {
                hash_hex,
                mime_type: mime_type.to_owned(),
                size_bytes,
                last_access: self.index.clock,
            },
        );
        self.total_bytes = self.total_bytes.saturating_add(size_bytes);

        self.evict_to_fit()?;
        self.persist_index()?;
        Ok(())
    }

    /// Updates the maximum byte cap and evicts excess entries immediately.
    pub fn set_max_bytes(&mut self, max_bytes: u64) -> Result<(), CacheError> {
        self.max_bytes = max_bytes;
        if !self.disk_enabled {
            return Ok(());
        }
        self.evict_to_fit()?;
        self.persist_index()?;
        Ok(())
    }

    /// Removes all cached public `.blob` files and resets the index.
    pub fn clear(&mut self) -> Result<(), CacheError> {
        if !self.disk_enabled {
            self.index.entries.clear();
            self.total_bytes = 0;
            return Ok(());
        }
        for meta in self.index.entries.values() {
            let p = self.dir.join(format!("{}.blob", meta.hash_hex));
            let _ = std::fs::remove_file(p);
        }
        self.index.entries.clear();
        self.total_bytes = 0;
        self.persist_index()?;
        Ok(())
    }

    fn evict_to_fit(&mut self) -> Result<(), CacheError> {
        while self.total_bytes > self.max_bytes {
            let Some(victim_key) = self
                .index
                .entries
                .iter()
                .min_by_key(|(k, v)| (v.last_access, *k))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.index.entries.remove(&victim_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.size_bytes);
                let p = self.dir.join(format!("{}.blob", removed.hash_hex));
                let _ = std::fs::remove_file(p);
            }
        }
        Ok(())
    }

    fn persist_index(&self) -> Result<(), CacheError> {
        let bytes = serde_json::to_vec(&self.index)?;
        let index_path = self.dir.join(PUBLIC_INDEX_FILENAME);
        atomic_write_file(&self.dir, &index_path, &bytes, false)?;
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct PrivatePayloadRecord {
    room_id: String,
    event_id: String,
    filename: String,
    mime_type: String,
    data: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PrivateDiskEntryMeta {
    blob_hex: String,
    size_bytes: u64,
    last_access: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PrivateDiskIndex {
    clock: u64,
    entries: BTreeMap<String, PrivateDiskEntryMeta>,
}

struct EncryptedDiskBackend {
    dir: PathBuf,
    cipher: StoreCipher,
    index: PrivateDiskIndex,
    total_bytes: u64,
    max_bytes: u64,
}

impl EncryptedDiskBackend {
    /// Strict open returning errors on wrong-key or corrupt cipher envelope (never auto-purging).
    fn open_strict(
        dir: PathBuf,
        master_key: &[u8; 32],
        max_bytes: u64,
    ) -> Result<Self, CacheError> {
        ensure_private_dir(&dir)?;

        let key_path = dir.join(PRIVATE_CIPHER_KEY_FILENAME);
        let cipher = if key_path.is_file() {
            let exported = std::fs::read(&key_path)?;
            StoreCipher::import_with_key(master_key, &exported)?
        } else {
            let c = StoreCipher::new()?;
            let exported = c.export_with_key(master_key)?;
            atomic_write_file(&dir, &key_path, &exported, true)?;
            c
        };

        let index_path = dir.join(PRIVATE_INDEX_FILENAME);
        let mut index: PrivateDiskIndex = if index_path.is_file() {
            let raw = std::fs::read(&index_path)?;
            cipher.decrypt_value(&raw)?
        } else {
            PrivateDiskIndex::default()
        };

        let mut valid_blobs = HashSet::new();
        index.entries.retain(|_, meta| {
            let p = dir.join(format!("{}.enc", meta.blob_hex));
            if p.is_file() {
                valid_blobs.insert(format!("{}.enc", meta.blob_hex));
                true
            } else {
                false
            }
        });

        if let Ok(read_dir) = std::fs::read_dir(&dir) {
            for entry in read_dir.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if name.ends_with(".enc")
                    && name != PRIVATE_INDEX_FILENAME
                    && !valid_blobs.contains(name)
                {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }

        let total_bytes: u64 = index.entries.values().map(|e| e.size_bytes).sum();
        let mut backend = Self {
            dir,
            cipher,
            index,
            total_bytes,
            max_bytes,
        };
        backend.evict_to_fit()?;
        backend.persist_index()?;
        Ok(backend)
    }

    fn open_or_reset(
        dir: PathBuf,
        master_key: &[u8; 32],
        max_bytes: u64,
    ) -> Result<Self, CacheError> {
        match Self::open_strict(dir.clone(), master_key, max_bytes) {
            Ok(ok) => Ok(ok),
            Err(err) => {
                tracing::warn!(
                    ?err,
                    "Private encrypted media cache unlock failed; purging stale encrypted blobs and re-initializing"
                );
                purge_private_dir(&dir);
                Self::open_strict(dir, master_key, max_bytes)
            }
        }
    }

    fn get(&mut self, cache_key: &str) -> Result<Option<CachedPrivateAttachment>, CacheError> {
        let blob_hex = self.hash_blob_hex(cache_key);
        let Some(meta) = self.index.entries.get(&blob_hex).cloned() else {
            return Ok(None);
        };

        let blob_path = self.dir.join(format!("{}.enc", meta.blob_hex));
        let raw = match std::fs::read(&blob_path) {
            Ok(b) => b,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if let Some(removed) = self.index.entries.remove(&blob_hex) {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.size_bytes);
                    let _ = self.persist_index();
                }
                return Ok(None);
            }
            Err(err) => return Err(CacheError::Io(err)),
        };

        let enc_val: matrix_sdk_store_encryption::EncryptedValue = serde_json::from_slice(&raw)?;
        let plaintext = Zeroizing::new(self.cipher.decrypt_value_data(enc_val)?);
        let record: PrivatePayloadRecord = serde_json::from_slice(&plaintext)?;

        self.index.clock = self.index.clock.saturating_add(1);
        let new_clock = self.index.clock;
        if let Some(entry) = self.index.entries.get_mut(&blob_hex) {
            entry.last_access = new_clock;
        }
        let _ = self.persist_index();

        Ok(Some(CachedPrivateAttachment {
            room_id: record.room_id,
            event_id: record.event_id,
            filename: record.filename,
            mime_type: record.mime_type,
            data: Arc::from(record.data),
        }))
    }

    fn put(
        &mut self,
        cache_key: &str,
        room_id: &str,
        event_id: &str,
        filename: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> Result<(), CacheError> {
        if (bytes.len() as u64) > self.max_bytes {
            return Ok(());
        }

        let blob_hex = self.hash_blob_hex(cache_key);
        let record = PrivatePayloadRecord {
            room_id: room_id.to_owned(),
            event_id: event_id.to_owned(),
            filename: filename.to_owned(),
            mime_type: mime_type.to_owned(),
            data: bytes.to_vec(),
        };
        let plaintext = serde_json::to_vec(&record)?;
        let encrypted = self.cipher.encrypt_value_data(plaintext)?;
        let disk_bytes = serde_json::to_vec(&encrypted)?;

        let blob_path = self.dir.join(format!("{blob_hex}.enc"));
        atomic_write_file(&self.dir, &blob_path, &disk_bytes, true)?;

        let size_bytes = disk_bytes.len() as u64;
        if let Some(prev) = self.index.entries.remove(&blob_hex) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.size_bytes);
        }

        self.index.clock = self.index.clock.saturating_add(1);
        self.index.entries.insert(
            blob_hex.clone(),
            PrivateDiskEntryMeta {
                blob_hex,
                size_bytes,
                last_access: self.index.clock,
            },
        );
        self.total_bytes = self.total_bytes.saturating_add(size_bytes);

        self.evict_to_fit()?;
        self.persist_index()?;
        Ok(())
    }

    fn hash_blob_hex(&self, cache_key: &str) -> String {
        let digest = self
            .cipher
            .hash_key(PRIVATE_KEY_TABLE_DOMAIN, cache_key.as_bytes());
        hex_encode(&digest)
    }

    fn evict_to_fit(&mut self) -> Result<(), CacheError> {
        while self.total_bytes > self.max_bytes {
            let Some(victim_key) = self
                .index
                .entries
                .iter()
                .min_by_key(|(k, v)| (v.last_access, *k))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.index.entries.remove(&victim_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.size_bytes);
                let p = self.dir.join(format!("{}.enc", removed.blob_hex));
                let _ = std::fs::remove_file(p);
            }
        }
        Ok(())
    }

    fn persist_index(&self) -> Result<(), CacheError> {
        let encrypted = self.cipher.encrypt_value(&self.index)?;
        let index_path = self.dir.join(PRIVATE_INDEX_FILENAME);
        atomic_write_file(&self.dir, &index_path, &encrypted, true)?;
        Ok(())
    }
}

struct RamEntry {
    room_id: String,
    event_id: String,
    filename: String,
    mime_type: String,
    data: Zeroizing<Vec<u8>>,
    last_access: u64,
}

struct PrivateRamLru {
    entries: BTreeMap<String, RamEntry>,
    total_bytes: u64,
    max_bytes: u64,
    clock: u64,
}

impl PrivateRamLru {
    fn new(max_bytes: u64) -> Self {
        Self {
            entries: BTreeMap::new(),
            total_bytes: 0,
            max_bytes,
            clock: 0,
        }
    }

    fn get(&mut self, cache_key: &str) -> Option<CachedPrivateAttachment> {
        self.clock = self.clock.saturating_add(1);
        let clock = self.clock;
        let entry = self.entries.get_mut(cache_key)?;
        entry.last_access = clock;
        Some(CachedPrivateAttachment {
            room_id: entry.room_id.clone(),
            event_id: entry.event_id.clone(),
            filename: entry.filename.clone(),
            mime_type: entry.mime_type.clone(),
            data: Arc::from(entry.data.as_slice()),
        })
    }

    fn put(
        &mut self,
        cache_key: &str,
        room_id: &str,
        event_id: &str,
        filename: &str,
        mime_type: &str,
        bytes: &[u8],
    ) {
        if (bytes.len() as u64) > self.max_bytes {
            return;
        }
        if let Some(prev) = self.entries.remove(cache_key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.data.len() as u64);
        }
        self.clock = self.clock.saturating_add(1);
        let size = bytes.len() as u64;
        self.entries.insert(
            cache_key.to_owned(),
            RamEntry {
                room_id: room_id.to_owned(),
                event_id: event_id.to_owned(),
                filename: filename.to_owned(),
                mime_type: mime_type.to_owned(),
                data: Zeroizing::new(bytes.to_vec()),
                last_access: self.clock,
            },
        );
        self.total_bytes = self.total_bytes.saturating_add(size);

        while self.total_bytes > self.max_bytes {
            let Some(victim) = self
                .entries
                .iter()
                .min_by_key(|(k, v)| (v.last_access, *k))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.data.len() as u64);
                // `removed.data` (`Zeroizing<Vec<u8>>`) zeroizes its buffer on drop.
            }
        }
    }

    fn wipe(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }
}

/// Private room media tier supporting `EncryptedAtRest` (`StoreCipher`) and `RamOnly` modes.
pub struct PrivateMediaCache {
    private_dir: PathBuf,
    key_provider: Arc<dyn MediaKeyProvider>,
    requested_mode: PrivateCacheMode,
    effective_mode: PrivateCacheMode,
    keyring_available: bool,
    disk_max_bytes: u64,
    disk: Option<EncryptedDiskBackend>,
    ram: PrivateRamLru,
}

impl PrivateMediaCache {
    pub fn open(
        private_dir: PathBuf,
        requested_mode: PrivateCacheMode,
        key_provider: Arc<dyn MediaKeyProvider>,
    ) -> Self {
        Self::open_with_caps(
            private_dir,
            requested_mode,
            key_provider,
            DEFAULT_PRIVATE_DISK_MAX_BYTES,
            DEFAULT_PRIVATE_RAM_MAX_BYTES,
        )
    }

    pub fn open_with_caps(
        private_dir: PathBuf,
        requested_mode: PrivateCacheMode,
        key_provider: Arc<dyn MediaKeyProvider>,
        disk_max_bytes: u64,
        ram_max_bytes: u64,
    ) -> Self {
        let mut cache = Self {
            private_dir,
            key_provider,
            requested_mode,
            effective_mode: PrivateCacheMode::RamOnly,
            keyring_available: false,
            disk_max_bytes,
            disk: None,
            ram: PrivateRamLru::new(ram_max_bytes),
        };
        cache.reconcile_mode();
        cache
    }

    /// Strict constructor for unit testing wrong-key rejection without auto-resetting blobs.
    #[cfg(test)]
    fn open_encrypted_strict_for_test(
        private_dir: PathBuf,
        key_provider: Arc<dyn MediaKeyProvider>,
        disk_max_bytes: u64,
    ) -> Result<Self, CacheError> {
        let master_key = match key_provider.probe_and_load() {
            MediaKeyLookup::Found(k) => k,
            MediaKeyLookup::EmptyButAvailable => {
                let k = generate_random_key()?;
                key_provider.save_key(&k).map_err(CacheError::Keyring)?;
                k
            }
            MediaKeyLookup::Unavailable(reason) => return Err(CacheError::Keyring(reason)),
        };
        let disk =
            EncryptedDiskBackend::open_strict(private_dir.clone(), &master_key, disk_max_bytes)?;
        Ok(Self {
            private_dir,
            key_provider,
            requested_mode: PrivateCacheMode::EncryptedAtRest,
            effective_mode: PrivateCacheMode::EncryptedAtRest,
            keyring_available: true,
            disk_max_bytes,
            disk: Some(disk),
            ram: PrivateRamLru::new(DEFAULT_PRIVATE_RAM_MAX_BYTES),
        })
    }

    fn reconcile_mode(&mut self) {
        match self.requested_mode {
            PrivateCacheMode::RamOnly => {
                self.keyring_available = !matches!(
                    self.key_provider.probe_and_load(),
                    MediaKeyLookup::Unavailable(_)
                );
                self.effective_mode = PrivateCacheMode::RamOnly;
                self.disk = None;
            }
            PrivateCacheMode::EncryptedAtRest => match self.key_provider.probe_and_load() {
                MediaKeyLookup::Found(master_key) => {
                    self.keyring_available = true;
                    match EncryptedDiskBackend::open_or_reset(
                        self.private_dir.clone(),
                        &master_key,
                        self.disk_max_bytes,
                    ) {
                        Ok(disk) => {
                            self.disk = Some(disk);
                            self.effective_mode = PrivateCacheMode::EncryptedAtRest;
                        }
                        Err(err) => {
                            tracing::warn!(
                                ?err,
                                "Failed to open encrypted private media cache; falling back to RamOnly"
                            );
                            self.disk = None;
                            self.effective_mode = PrivateCacheMode::RamOnly;
                        }
                    }
                }
                MediaKeyLookup::EmptyButAvailable => {
                    self.keyring_available = true;
                    match generate_random_key().and_then(|key| {
                        self.key_provider
                            .save_key(&key)
                            .map_err(CacheError::Keyring)?;
                        EncryptedDiskBackend::open_or_reset(
                            self.private_dir.clone(),
                            &key,
                            self.disk_max_bytes,
                        )
                    }) {
                        Ok(disk) => {
                            self.disk = Some(disk);
                            self.effective_mode = PrivateCacheMode::EncryptedAtRest;
                        }
                        Err(err) => {
                            tracing::warn!(
                                ?err,
                                "Failed to provision private media keyring key; falling back to RamOnly"
                            );
                            self.disk = None;
                            self.effective_mode = PrivateCacheMode::RamOnly;
                        }
                    }
                }
                MediaKeyLookup::Unavailable(reason) => {
                    tracing::info!(
                        %reason,
                        "OS keyring unavailable for private media cache; enforcing RamOnly"
                    );
                    self.keyring_available = false;
                    self.disk = None;
                    self.effective_mode = PrivateCacheMode::RamOnly;
                }
            },
        }
    }

    #[inline]
    pub fn effective_mode(&self) -> PrivateCacheMode {
        self.effective_mode
    }

    #[inline]
    pub fn keyring_available(&self) -> bool {
        self.keyring_available
    }

    #[inline]
    pub fn disk_bytes_used(&self) -> u64 {
        self.disk.as_ref().map(|d| d.total_bytes).unwrap_or(0)
    }

    #[inline]
    pub fn ram_bytes_used(&self) -> u64 {
        self.ram.total_bytes
    }

    #[inline]
    pub fn ram_entry_count(&self) -> usize {
        self.ram.entries.len()
    }

    fn cache_key(room_id: &str, event_id: &str) -> String {
        format!("{room_id}\0{event_id}")
    }

    /// Retrieves a private room attachment from RAM or encrypted disk storage.
    pub fn get(&mut self, room_id: &str, event_id: &str) -> Option<CachedPrivateAttachment> {
        let key = Self::cache_key(room_id, event_id);
        match self.effective_mode {
            PrivateCacheMode::RamOnly => self.ram.get(&key),
            PrivateCacheMode::EncryptedAtRest => {
                if let Some(hit) = self.ram.get(&key) {
                    return Some(hit);
                }
                let disk = self.disk.as_mut()?;
                match disk.get(&key) {
                    Ok(Some(hit)) => Some(hit),
                    Ok(None) => None,
                    Err(err) => {
                        tracing::warn!(?err, "Failed to decrypt cached private room attachment");
                        None
                    }
                }
            }
        }
    }

    /// Stores a private room attachment according to the active tier policy.
    pub fn put(
        &mut self,
        room_id: &str,
        event_id: &str,
        filename: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> Result<(), CacheError> {
        let key = Self::cache_key(room_id, event_id);
        match self.effective_mode {
            PrivateCacheMode::RamOnly => {
                self.ram
                    .put(&key, room_id, event_id, filename, mime_type, bytes);
                Ok(())
            }
            PrivateCacheMode::EncryptedAtRest => {
                if let Some(ref mut disk) = self.disk {
                    disk.put(&key, room_id, event_id, filename, mime_type, bytes)
                } else {
                    self.ram
                        .put(&key, room_id, event_id, filename, mime_type, bytes);
                    Ok(())
                }
            }
        }
    }

    /// Switches between `EncryptedAtRest` and `RamOnly`, scrubbing disk blobs & key on switch to RAM.
    pub fn set_mode(&mut self, mode: PrivateCacheMode) {
        self.requested_mode = mode;
        if mode == PrivateCacheMode::RamOnly {
            self.ram.wipe();
            self.disk = None;
            purge_private_dir(&self.private_dir);
            if let Err(err) = self.key_provider.delete_key() {
                tracing::debug!(%err, "Non-fatal error clearing media keyring key on RamOnly switch");
            }
        }
        self.reconcile_mode();
    }

    /// Wipes both RAM LRU and encrypted disk blobs (keeping keyring key if `EncryptedAtRest`).
    pub fn wipe_cached_blobs(&mut self) {
        self.ram.wipe();
        if self.effective_mode == PrivateCacheMode::EncryptedAtRest {
            self.disk = None;
            purge_private_dir(&self.private_dir);
            self.reconcile_mode();
        }
    }

    /// Full logout wipe: zeroizes RAM, drops `StoreCipher`, deletes `private_dir`, and deletes keyring key.
    pub fn wipe_all_and_delete_key(&mut self) {
        self.ram.wipe();
        self.disk = None;
        purge_private_dir(&self.private_dir);
        if let Err(err) = self.key_provider.delete_key() {
            tracing::debug!(%err, "Non-fatal error deleting media keyring key on logout");
        }
    }

    /// Zeroizes only in-memory `RamOnly` entries without touching encrypted disk storage or keyring.
    pub fn wipe_ram_only(&mut self) {
        self.ram.wipe();
    }

    /// Clean shutdown hook: zeroizes all RAM allocations and drops in-memory `StoreCipher` keys.
    pub fn shutdown_wipe_ram(&mut self) {
        self.ram.wipe();
        self.disk = None;
    }
}

#[inline]
fn lock_unpoisoned<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Thread-safe coordinator owning both the Public Disk LRU and Private Media tiers.
pub struct SplitMediaCache {
    public: StdMutex<PublicDiskLruCache>,
    private: StdMutex<PrivateMediaCache>,
    settings: StdMutex<CacheSettings>,
    prefs_path: Option<PathBuf>,
    in_flight_public: AsyncMutex<HashMap<String, Arc<Notify>>>,
    public_fetch_semaphore: Arc<Semaphore>,
}

impl SplitMediaCache {
    pub fn open(
        public_dir: PathBuf,
        private_dir: PathBuf,
        prefs_path: Option<PathBuf>,
        key_provider: Arc<dyn MediaKeyProvider>,
    ) -> Arc<Self> {
        let settings = prefs_path
            .as_deref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|raw| serde_json::from_slice::<CacheSettings>(&raw).ok())
            .unwrap_or_default();

        let public = PublicDiskLruCache::open(public_dir, settings.public_max_bytes())
            .unwrap_or_else(|err| {
                tracing::warn!(
                    ?err,
                    "Failed opening public disk cache; trying fallback tempdir"
                );
                let fallback = std::env::temp_dir().join("ratrix-public-media-fallback");
                PublicDiskLruCache::open(fallback, settings.public_max_bytes()).unwrap_or_else(
                    |fallback_err| {
                        tracing::warn!(
                            ?fallback_err,
                            "Fallback public disk cache unavailable; disabling public disk caching"
                        );
                        PublicDiskLruCache::new_disabled(settings.public_max_bytes())
                    },
                )
            });

        let private = PrivateMediaCache::open(private_dir, settings.private_mode, key_provider);

        Arc::new(Self {
            public: StdMutex::new(public),
            private: StdMutex::new(private),
            settings: StdMutex::new(settings),
            prefs_path,
            in_flight_public: AsyncMutex::new(HashMap::new()),
            public_fetch_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_PUBLIC_FETCHES)),
        })
    }

    /// Ephemeral RAM-only + temp public cache for unit tests and offline mocks.
    pub fn new_ephemeral_ram_only() -> Arc<Self> {
        let base = std::env::temp_dir().join(format!("ratrix-ephemeral-{}", std::process::id()));
        let settings = CacheSettings {
            private_mode: PrivateCacheMode::RamOnly,
            public_max_mb: DEFAULT_PUBLIC_CACHE_MAX_MB,
        };
        let public = PublicDiskLruCache::open(base.join("public"), settings.public_max_bytes())
            .unwrap_or_else(|err| {
                tracing::warn!(
                    ?err,
                    "Failed opening ephemeral public cache; using disabled fallback"
                );
                PublicDiskLruCache::new_disabled(settings.public_max_bytes())
            });
        let private = PrivateMediaCache::open(
            base.join("private"),
            PrivateCacheMode::RamOnly,
            Arc::new(UnavailableMediaKeyProvider),
        );
        Arc::new(Self {
            public: StdMutex::new(public),
            private: StdMutex::new(private),
            settings: StdMutex::new(settings),
            prefs_path: None,
            in_flight_public: AsyncMutex::new(HashMap::new()),
            public_fetch_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_PUBLIC_FETCHES)),
        })
    }

    pub fn settings(&self) -> CacheSettings {
        *lock_unpoisoned(&self.settings)
    }

    pub fn stats(&self) -> CacheStats {
        let pub_guard = lock_unpoisoned(&self.public);
        let priv_guard = lock_unpoisoned(&self.private);
        CacheStats {
            effective_private_mode: priv_guard.effective_mode(),
            keyring_available: priv_guard.keyring_available(),
            public_bytes_used: pub_guard.total_bytes(),
            public_item_count: pub_guard.item_count(),
            private_disk_bytes_used: priv_guard.disk_bytes_used(),
            private_ram_bytes_used: priv_guard.ram_bytes_used(),
        }
    }

    pub fn get_public(&self, mxc_uri: &str) -> Option<CachedPublicBlob> {
        lock_unpoisoned(&self.public).get(mxc_uri)
    }

    pub fn put_public(&self, mxc_uri: &str, mime_type: &str, bytes: &[u8]) -> CacheStats {
        let mut pub_guard = lock_unpoisoned(&self.public);
        if let Err(err) = pub_guard.put(mxc_uri, mime_type, bytes) {
            tracing::warn!(?err, %mxc_uri, "Failed writing public media to disk LRU");
        }
        drop(pub_guard);
        self.stats()
    }

    pub fn clear_public(&self) -> CacheStats {
        let mut pub_guard = lock_unpoisoned(&self.public);
        if let Err(err) = pub_guard.clear() {
            tracing::warn!(?err, "Failed clearing public media disk cache");
        }
        drop(pub_guard);
        self.stats()
    }

    pub fn set_public_max_mb(&self, max_mb: u32) -> CacheStats {
        let clamped_mb = max_mb.max(10);
        {
            let mut settings = lock_unpoisoned(&self.settings);
            settings.public_max_mb = clamped_mb;
            self.persist_settings_locked(&settings);
        }
        let max_bytes = (clamped_mb as u64).saturating_mul(1024 * 1024);
        {
            let mut pub_guard = lock_unpoisoned(&self.public);
            if let Err(err) = pub_guard.set_max_bytes(max_bytes) {
                tracing::warn!(?err, "Failed resizing public LRU cap");
            }
        }
        self.stats()
    }

    pub fn get_private(&self, room_id: &str, event_id: &str) -> Option<CachedPrivateAttachment> {
        lock_unpoisoned(&self.private).get(room_id, event_id)
    }

    pub fn put_private(
        &self,
        room_id: &str,
        event_id: &str,
        filename: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> CacheStats {
        {
            let mut priv_guard = lock_unpoisoned(&self.private);
            if let Err(err) = priv_guard.put(room_id, event_id, filename, mime_type, bytes) {
                tracing::warn!(?err, %room_id, %event_id, "Failed storing private media");
            }
        }
        self.stats()
    }

    pub fn set_private_mode(&self, mode: PrivateCacheMode) -> CacheStats {
        {
            let mut priv_guard = lock_unpoisoned(&self.private);
            priv_guard.set_mode(mode);
        }
        {
            let mut settings = lock_unpoisoned(&self.settings);
            settings.private_mode = mode;
            self.persist_settings_locked(&settings);
        }
        self.stats()
    }

    pub fn wipe_private_blobs(&self) -> CacheStats {
        {
            let mut priv_guard = lock_unpoisoned(&self.private);
            priv_guard.wipe_cached_blobs();
        }
        self.stats()
    }

    pub fn wipe_private_ram_only(&self) -> CacheStats {
        {
            let mut priv_guard = lock_unpoisoned(&self.private);
            priv_guard.wipe_ram_only();
        }
        self.stats()
    }

    pub fn wipe_private_and_delete_key(&self) -> CacheStats {
        {
            let mut priv_guard = lock_unpoisoned(&self.private);
            priv_guard.wipe_all_and_delete_key();
        }
        self.stats()
    }

    pub fn shutdown_wipe_ram(&self) {
        lock_unpoisoned(&self.private).shutdown_wipe_ram();
    }

    /// Coalesces concurrent fetches for the same `mxc_uri` and routes through `PublicDiskLruCache`.
    pub async fn get_or_fetch_public<F, Fut, E>(
        &self,
        mxc_uri: &str,
        fetcher: F,
    ) -> Result<(CachedPublicBlob, CacheStats), E>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<(String, Vec<u8>), E>>,
    {
        loop {
            if let Some(hit) = self.get_public(mxc_uri) {
                return Ok((hit, self.stats()));
            }

            let wait_notify = {
                let mut map = self.in_flight_public.lock().await;
                if let Some(existing) = map.get(mxc_uri) {
                    Some(Arc::clone(existing))
                } else {
                    map.insert(mxc_uri.to_owned(), Arc::new(Notify::new()));
                    None
                }
            };

            if let Some(notify) = wait_notify {
                notify.notified().await;
                // Loop back to read from PublicDiskLruCache (or retry if leader failed).
                if let Some(hit) = self.get_public(mxc_uri) {
                    return Ok((hit, self.stats()));
                }
                continue;
            }

            let _permit = self.public_fetch_semaphore.acquire().await.ok();

            let fetch_res = fetcher().await;
            let result = match fetch_res {
                Ok((mime_type, bytes)) => {
                    let stats = self.put_public(mxc_uri, &mime_type, &bytes);
                    Ok((
                        CachedPublicBlob {
                            mime_type,
                            data: Arc::from(bytes),
                        },
                        stats,
                    ))
                }
                Err(err) => Err(err),
            };

            let notify = {
                let mut map = self.in_flight_public.lock().await;
                map.remove(mxc_uri)
            };
            if let Some(n) = notify {
                n.notify_waiters();
            }

            return result;
        }
    }

    fn persist_settings_locked(&self, settings: &CacheSettings) {
        let Some(ref path) = self.prefs_path else {
            return;
        };
        let Some(dir) = path.parent() else {
            return;
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(settings) {
            let _ = atomic_write_file(dir, path, &bytes, false);
        }
    }
}

fn generate_random_key() -> Result<Zeroizing<[u8; 32]>, CacheError> {
    let mut key = Zeroizing::new([0_u8; 32]);
    getrandom::fill(key.as_mut())
        .map_err(|e| CacheError::Keyring(format!("OS CSPRNG error: {e}")))?;
    Ok(key)
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn purge_private_dir(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            let _ = std::fs::remove_file(path);
        }
    }
    let _ = std::fs::remove_dir(dir);
}

fn atomic_write_file(
    dir: &Path,
    final_path: &Path,
    bytes: &[u8],
    restrict_linux_0600: bool,
) -> std::io::Result<()> {
    if restrict_linux_0600 {
        ensure_private_dir(dir)?;
    } else {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.flush()?;
    #[cfg(target_os = "linux")]
    if restrict_linux_0600 {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600));
    }
    tmp.persist(final_path).map_err(|e| e.error)?;
    Ok(())
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tempfile::TempDir;
    use zeroize::Zeroizing;

    use super::{
        MediaKeyLookup, MediaKeyProvider, PrivateCacheMode, PrivateMediaCache, PublicDiskLruCache,
        SplitMediaCache, UnavailableMediaKeyProvider,
    };

    #[derive(Default)]
    struct MemoryKeyProvider {
        key: Mutex<Option<Zeroizing<[u8; 32]>>>,
        unavailable: bool,
    }

    impl MediaKeyProvider for MemoryKeyProvider {
        fn probe_and_load(&self) -> MediaKeyLookup {
            if self.unavailable {
                return MediaKeyLookup::Unavailable("keyring stopped".to_owned());
            }
            match self.key.lock().expect("mutex").as_ref() {
                Some(k) => MediaKeyLookup::Found(Zeroizing::new(**k)),
                None => MediaKeyLookup::EmptyButAvailable,
            }
        }

        fn save_key(&self, key: &[u8; 32]) -> Result<(), String> {
            if self.unavailable {
                return Err("keyring stopped".to_owned());
            }
            *self.key.lock().expect("mutex") = Some(Zeroizing::new(*key));
            Ok(())
        }

        fn delete_key(&self) -> Result<(), String> {
            *self.key.lock().expect("mutex") = None;
            Ok(())
        }
    }

    #[test]
    fn public_lru_atomic_write_and_eviction_order() {
        let dir = TempDir::new().expect("tempdir");
        let mut lru = PublicDiskLruCache::open(dir.path().to_path_buf(), 12).expect("open");

        lru.put("mxc://hs/a", "image/png", b"12345").expect("put a");
        lru.put("mxc://hs/b", "image/png", b"67890").expect("put b");
        assert_eq!(lru.total_bytes(), 10);

        // Touch 'a' so 'b' becomes the least recently used entry.
        let hit_a = lru.get("mxc://hs/a").expect("hit a");
        assert_eq!(hit_a.data.as_ref(), b"12345");

        // Inserting 'c' (5 bytes) exceeds 12 -> evicts 'b', keeps 'a' and 'c'.
        lru.put("mxc://hs/c", "image/webp", b"abcde")
            .expect("put c");
        assert_eq!(lru.total_bytes(), 10);
        assert!(lru.get("mxc://hs/b").is_none());
        assert!(lru.get("mxc://hs/a").is_some());
        assert!(lru.get("mxc://hs/c").is_some());

        // Reopen from disk verifies atomic index persistence + SHA-256 hashed filenames.
        drop(lru);
        let mut reopened = PublicDiskLruCache::open(dir.path().to_path_buf(), 12).expect("reopen");
        assert_eq!(reopened.item_count(), 2);
        assert_eq!(reopened.get("mxc://hs/c").unwrap().data.as_ref(), b"abcde");

        // Lowering max_bytes evicts immediately.
        reopened.set_max_bytes(5).expect("shrink");
        assert_eq!(reopened.item_count(), 1);
        assert!(reopened.get("mxc://hs/c").is_some());
    }

    #[test]
    fn private_encrypted_at_rest_roundtrip_and_zero_plaintext_on_disk() {
        let dir = TempDir::new().expect("tempdir");
        let private_dir = dir.path().join("private_media");
        let kp = Arc::new(MemoryKeyProvider::default());

        let secret_payload = b"TOP_SECRET_PRIVATE_PHOTO_BYTES_XYZ";
        {
            let mut cache = PrivateMediaCache::open(
                private_dir.clone(),
                PrivateCacheMode::EncryptedAtRest,
                Arc::clone(&kp) as Arc<dyn MediaKeyProvider>,
            );
            assert_eq!(cache.effective_mode(), PrivateCacheMode::EncryptedAtRest);
            assert!(cache.keyring_available());

            cache
                .put(
                    "!secret_room:hs",
                    "$ev_secret_99",
                    "classified_blueprint.png",
                    "image/png",
                    secret_payload,
                )
                .expect("put encrypted");
        }

        // Verify zero plaintext bytes or metadata strings appear in any file on disk.
        let mut saw_enc_blob = false;
        for entry in std::fs::read_dir(&private_dir).expect("read_dir") {
            let path = entry.expect("entry").path();
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            assert!(!name.contains("secret_room"));
            assert!(!name.contains("classified_blueprint"));
            if name.ends_with(".enc") && name != "index.enc" {
                saw_enc_blob = true;
            }
            let raw = std::fs::read(&path).expect("read disk file");
            assert!(
                !raw.windows(secret_payload.len())
                    .any(|w| w == secret_payload),
                "Plaintext payload leaked to disk in {}",
                path.display()
            );
            assert!(
                !raw.windows(b"classified_blueprint".len())
                    .any(|w| w == b"classified_blueprint"),
                "Plaintext filename leaked to disk in {}",
                path.display()
            );
        }
        assert!(saw_enc_blob);

        // Reopen with the same keyring provider and verify decryption round-trip.
        let mut reopened = PrivateMediaCache::open(
            private_dir,
            PrivateCacheMode::EncryptedAtRest,
            kp as Arc<dyn MediaKeyProvider>,
        );
        let restored = reopened
            .get("!secret_room:hs", "$ev_secret_99")
            .expect("decrypt from disk");
        assert_eq!(restored.filename, "classified_blueprint.png");
        assert_eq!(restored.data.as_ref(), secret_payload);
    }

    #[test]
    fn private_encrypted_at_rest_rejects_wrong_key_and_tampered_ciphertext() {
        let dir = TempDir::new().expect("tempdir");
        let private_dir = dir.path().join("private_media");
        let kp1 = Arc::new(MemoryKeyProvider::default());

        {
            let mut cache = PrivateMediaCache::open_encrypted_strict_for_test(
                private_dir.clone(),
                Arc::clone(&kp1) as Arc<dyn MediaKeyProvider>,
                1024 * 1024,
            )
            .expect("open strict");
            cache
                .put("!r:hs", "$e1", "photo.jpg", "image/jpeg", b"hello-e2ee")
                .expect("put");
        }

        // Wrong 32-byte key must fail `import_with_key` immediately.
        let kp_wrong = Arc::new(MemoryKeyProvider {
            key: Mutex::new(Some(Zeroizing::new([0xAA_u8; 32]))),
            unavailable: false,
        });
        assert!(PrivateMediaCache::open_encrypted_strict_for_test(
            private_dir.clone(),
            kp_wrong as Arc<dyn MediaKeyProvider>,
            1024 * 1024,
        )
        .is_err());

        // Tampering with an encrypted `.enc` blob fails AEAD authentication on `get`.
        for entry in std::fs::read_dir(&private_dir).expect("read_dir") {
            let path = entry.expect("entry").path();
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            if name.ends_with(".enc") && name != "index.enc" {
                let mut raw = std::fs::read(&path).expect("read");
                let mid = raw.len() / 2;
                raw[mid] ^= 0x55;
                std::fs::write(&path, raw).expect("tamper");
            }
        }
        let mut reopened = PrivateMediaCache::open_encrypted_strict_for_test(
            private_dir,
            kp1 as Arc<dyn MediaKeyProvider>,
            1024 * 1024,
        )
        .expect("reopen strict with right key");
        assert!(reopened.get("!r:hs", "$e1").is_none());
    }

    #[test]
    fn private_ram_only_writes_zero_files_and_wipes_on_eviction_logout_and_shutdown() {
        let dir = TempDir::new().expect("tempdir");
        let private_dir = dir.path().join("private_media_ram");
        let kp = Arc::new(MemoryKeyProvider::default());

        let mut cache = PrivateMediaCache::open_with_caps(
            private_dir.clone(),
            PrivateCacheMode::RamOnly,
            Arc::clone(&kp) as Arc<dyn MediaKeyProvider>,
            1024 * 1024,
            10,
        );
        assert_eq!(cache.effective_mode(), PrivateCacheMode::RamOnly);

        cache
            .put("!r:hs", "$1", "a.bin", "application/octet-stream", b"12345")
            .expect("put 1");
        cache
            .put("!r:hs", "$2", "b.bin", "application/octet-stream", b"67890")
            .expect("put 2");
        assert_eq!(cache.ram_bytes_used(), 10);
        assert!(!private_dir.exists(), "RamOnly must never touch disk");

        // Evict $1 when inserting $3 (5 bytes) over 10-byte RAM cap.
        cache
            .put("!r:hs", "$3", "c.bin", "application/octet-stream", b"abcde")
            .expect("put 3");
        assert_eq!(cache.ram_bytes_used(), 10);
        assert!(cache.get("!r:hs", "$1").is_none());
        assert!(cache.get("!r:hs", "$2").is_some());
        assert!(cache.get("!r:hs", "$3").is_some());

        // Shutdown wipes RAM immediately.
        cache.shutdown_wipe_ram();
        assert_eq!(cache.ram_bytes_used(), 0);
        assert_eq!(cache.ram_entry_count(), 0);
        assert!(cache.get("!r:hs", "$2").is_none());
        assert!(!private_dir.exists());

        // Logout also wipes RAM & keyring key.
        cache
            .put("!r:hs", "$4", "d.bin", "application/octet-stream", b"12345")
            .expect("put 4");
        cache.wipe_all_and_delete_key();
        assert_eq!(cache.ram_bytes_used(), 0);
        assert!(matches!(
            kp.probe_and_load(),
            MediaKeyLookup::EmptyButAvailable
        ));
    }

    #[test]
    fn unavailable_keyring_forces_ram_only_without_disk_writes() {
        let dir = TempDir::new().expect("tempdir");
        let private_dir = dir.path().join("private_no_keyring");

        let mut cache = PrivateMediaCache::open(
            private_dir.clone(),
            PrivateCacheMode::EncryptedAtRest,
            Arc::new(UnavailableMediaKeyProvider),
        );
        assert_eq!(cache.effective_mode(), PrivateCacheMode::RamOnly);
        assert!(!cache.keyring_available());

        cache
            .put("!r:hs", "$e1", "img.png", "image/png", b"ram-only-fallback")
            .expect("put fallback");
        assert_eq!(
            cache.get("!r:hs", "$e1").unwrap().data.as_ref(),
            b"ram-only-fallback"
        );
        assert!(!private_dir.exists());
    }

    #[test]
    fn mode_switch_encrypted_to_ram_only_purges_disk_and_keyring_key() {
        let dir = TempDir::new().expect("tempdir");
        let public_dir = dir.path().join("public");
        let private_dir = dir.path().join("private");
        let prefs_path = dir.path().join("cache_prefs.json");
        let kp = Arc::new(MemoryKeyProvider::default());

        let split = SplitMediaCache::open(
            public_dir,
            private_dir.clone(),
            Some(prefs_path.clone()),
            Arc::clone(&kp) as Arc<dyn MediaKeyProvider>,
        );
        let stats1 = split.put_private("!r:hs", "$e1", "pic.png", "image/png", b"secret-bytes");
        assert_eq!(
            stats1.effective_private_mode,
            PrivateCacheMode::EncryptedAtRest
        );
        assert!(stats1.private_disk_bytes_used > 0);
        assert!(private_dir.exists());

        // Switch to RamOnly -> purges disk directory and deletes OS keyring key, persists prefs.
        let stats2 = split.set_private_mode(PrivateCacheMode::RamOnly);
        assert_eq!(stats2.effective_private_mode, PrivateCacheMode::RamOnly);
        assert_eq!(stats2.private_disk_bytes_used, 0);
        assert!(!private_dir.exists());
        assert!(matches!(
            kp.probe_and_load(),
            MediaKeyLookup::EmptyButAvailable
        ));

        // Reopening from cache_prefs.json preserves RamOnly mode.
        let reopened = SplitMediaCache::open(
            dir.path().join("public"),
            private_dir,
            Some(prefs_path),
            kp as Arc<dyn MediaKeyProvider>,
        );
        assert_eq!(reopened.settings().private_mode, PrivateCacheMode::RamOnly);
        assert_eq!(
            reopened.stats().effective_private_mode,
            PrivateCacheMode::RamOnly
        );
    }
}
