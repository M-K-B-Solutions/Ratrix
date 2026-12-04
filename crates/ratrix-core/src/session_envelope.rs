//! Versioned, `StoreCipher`-encrypted session persistence (`ratrix_session.enc`).
//!
//! Zero `matrix-sdk` imports live here so session envelope encoding, v1->v2
//! migration, atomic disk replacement, and post-logout guards are unit-tested
//! without a live homeserver.

use std::{
    fmt,
    io::Write as _,
    path::{Path, PathBuf},
};

use matrix_sdk_store_encryption::StoreCipher;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

pub const SESSION_ENVELOPE_FILENAME: &str = "ratrix_session.enc";
pub const SESSION_ENVELOPE_VERSION: u32 = 2;

/// User/device metadata persisted inside `ratrix_session.enc`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedSessionMeta {
    pub user_id: String,
    pub device_id: String,
}

/// Access and optional refresh token pair persisted inside `ratrix_session.enc`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedSessionTokens {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
}

impl fmt::Debug for PersistedSessionTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PersistedSessionTokens")
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl Drop for PersistedSessionTokens {
    fn drop(&mut self) {
        self.access_token.zeroize();
        if let Some(ref mut rt) = self.refresh_token {
            rt.zeroize();
        }
    }
}

/// Authenticated session payload supporting both legacy Matrix password auth and OAuth 2.0 / MAS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "auth_kind", rename_all = "snake_case")]
pub enum PersistedAuthSession {
    Matrix {
        #[serde(flatten)]
        meta: PersistedSessionMeta,
        #[serde(flatten)]
        tokens: PersistedSessionTokens,
    },
    OAuth {
        client_id: String,
        #[serde(flatten)]
        meta: PersistedSessionMeta,
        #[serde(flatten)]
        tokens: PersistedSessionTokens,
    },
}

impl PersistedAuthSession {
    pub fn meta(&self) -> &PersistedSessionMeta {
        match self {
            Self::Matrix { meta, .. } | Self::OAuth { meta, .. } => meta,
        }
    }

    pub fn tokens(&self) -> &PersistedSessionTokens {
        match self {
            Self::Matrix { tokens, .. } | Self::OAuth { tokens, .. } => tokens,
        }
    }
}

/// Versioned encrypted session payload (`v2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEnvelopeV2 {
    pub version: u32,
    pub homeserver_url: String,
    pub auth: PersistedAuthSession,
}

impl SessionEnvelopeV2 {
    pub fn new(homeserver_url: String, auth: PersistedAuthSession) -> Self {
        Self {
            version: SESSION_ENVELOPE_VERSION,
            homeserver_url,
            auth,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct LegacyV1Payload {
    homeserver_url: String,
    session: LegacyV1MatrixSession,
}

#[derive(Serialize, Deserialize)]
struct LegacyV1MatrixSession {
    user_id: String,
    device_id: String,
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
}

impl Drop for LegacyV1MatrixSession {
    fn drop(&mut self) {
        self.access_token.zeroize();
        if let Some(ref mut rt) = self.refresh_token {
            rt.zeroize();
        }
    }
}

#[derive(Serialize, Deserialize)]
struct EncryptedSessionDiskFile {
    exported_cipher: Vec<u8>,
    ciphertext: Vec<u8>,
}

/// Encrypts a [`SessionEnvelopeV2`] into serialized [`EncryptedSessionDiskFile`] bytes.
pub fn encode_encrypted_session_bytes(
    passphrase: &str,
    envelope: &SessionEnvelopeV2,
) -> Result<Vec<u8>, String> {
    let cipher = StoreCipher::new().map_err(|e| e.to_string())?;
    let exported_cipher = cipher.export(passphrase).map_err(|e| e.to_string())?;
    let ciphertext = cipher.encrypt_value(envelope).map_err(|e| e.to_string())?;

    serde_json::to_vec(&EncryptedSessionDiskFile {
        exported_cipher,
        ciphertext,
    })
    .map_err(|e| e.to_string())
}

/// Decrypts either a v2 [`SessionEnvelopeV2`] or a legacy v1 `MatrixSession` envelope.
pub fn decode_encrypted_session_bytes(
    raw: &[u8],
    passphrase: &str,
) -> Result<SessionEnvelopeV2, String> {
    let disk: EncryptedSessionDiskFile = serde_json::from_slice(raw).map_err(|e| e.to_string())?;
    let cipher = StoreCipher::import(passphrase, &disk.exported_cipher)
        .map_err(|e| format!("store passphrase unlock failed: {e}"))?;
    let val: serde_json::Value = cipher
        .decrypt_value(&disk.ciphertext)
        .map_err(|e| format!("session envelope decryption failed: {e}"))?;

    if val.get("version").and_then(|v| v.as_u64()) == Some(u64::from(SESSION_ENVELOPE_VERSION)) {
        return serde_json::from_value::<SessionEnvelopeV2>(val)
            .map_err(|e| format!("invalid v2 session envelope: {e}"));
    }

    let legacy: LegacyV1Payload =
        serde_json::from_value(val).map_err(|e| format!("invalid legacy session envelope: {e}"))?;
    Ok(SessionEnvelopeV2 {
        version: SESSION_ENVELOPE_VERSION,
        homeserver_url: legacy.homeserver_url,
        auth: PersistedAuthSession::Matrix {
            meta: PersistedSessionMeta {
                user_id: legacy.session.user_id.clone(),
                device_id: legacy.session.device_id.clone(),
            },
            tokens: PersistedSessionTokens {
                access_token: legacy.session.access_token.clone(),
                refresh_token: legacy.session.refresh_token.clone(),
            },
        },
    })
}

/// Atomically writes and fsyncs `ratrix_session.enc` via a sequence-numbered temp file.
pub fn write_encrypted_session_atomic(
    store_dir: &Path,
    passphrase: &str,
    envelope: &SessionEnvelopeV2,
    seq: u64,
) -> Result<(), String> {
    std::fs::create_dir_all(store_dir).map_err(|e| format!("failed to create store dir: {e}"))?;

    let disk_bytes = encode_encrypted_session_bytes(passphrase, envelope)?;
    let pid = std::process::id();
    let final_path = store_dir.join(SESSION_ENVELOPE_FILENAME);
    let tmp_path = store_dir.join(format!("{SESSION_ENVELOPE_FILENAME}.tmp.{pid}.{seq}"));

    let write_res = (|| -> Result<(), String> {
        let mut open_opts = std::fs::OpenOptions::new();
        open_opts.create(true).truncate(true).write(true);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            open_opts.mode(0o600);
        }
        let mut file = open_opts
            .open(&tmp_path)
            .map_err(|e| format!("failed opening session tmp file: {e}"))?;
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("failed setting session tmp file permissions: {e}"))?;
        }
        file.write_all(&disk_bytes)
            .map_err(|e| format!("failed writing session tmp file: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("failed fsyncing session tmp file: {e}"))?;
        drop(file);

        std::fs::rename(&tmp_path, &final_path)
            .map_err(|e| format!("failed renaming session file: {e}"))?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_res
}

/// Reads and decrypts `ratrix_session.enc` from `store_dir`.
pub fn read_encrypted_session_file(
    store_dir: &Path,
    passphrase: &str,
) -> Result<SessionEnvelopeV2, String> {
    let path = store_dir.join(SESSION_ENVELOPE_FILENAME);
    let raw =
        std::fs::read(&path).map_err(|e| format!("failed reading `{}`: {e}", path.display()))?;
    decode_encrypted_session_bytes(&raw, passphrase)
}

/// Serialized guard protecting atomic session re-encryption against concurrent token refreshes
/// and preventing post-logout session resurrection.
pub struct SessionPersistenceGuard {
    store_dir: PathBuf,
    passphrase: Zeroizing<String>,
    homeserver_url: String,
    write_seq: u64,
    logged_out: bool,
}

impl SessionPersistenceGuard {
    pub fn new(store_dir: PathBuf, passphrase: String, homeserver_url: String) -> Self {
        Self {
            store_dir,
            passphrase: Zeroizing::new(passphrase),
            homeserver_url,
            write_seq: 0,
            logged_out: false,
        }
    }

    #[inline]
    pub fn homeserver_url(&self) -> &str {
        &self.homeserver_url
    }

    #[inline]
    pub fn set_homeserver_url(&mut self, homeserver_url: String) {
        self.homeserver_url = homeserver_url;
    }

    #[inline]
    pub fn is_logged_out(&self) -> bool {
        self.logged_out
    }

    /// Marks the session as logged out so late refresh callbacks become strict no-ops.
    pub fn mark_logged_out(&mut self) {
        self.logged_out = true;
    }

    /// Atomically persists `envelope` unless `mark_logged_out` has already been called.
    pub fn save(&mut self, envelope: &SessionEnvelopeV2) -> Result<(), String> {
        if self.logged_out {
            return Ok(());
        }
        self.write_seq = self.write_seq.saturating_add(1);
        write_encrypted_session_atomic(&self.store_dir, &self.passphrase, envelope, self.write_seq)
    }

    /// Reloads the authoritative tokens from `ratrix_session.enc` without panicking if logged out
    /// or if session files were already removed.
    pub fn reload_tokens(&self) -> Result<Option<PersistedSessionTokens>, String> {
        if self.logged_out {
            return Ok(None);
        }
        let path = self.store_dir.join(SESSION_ENVELOPE_FILENAME);
        if !path.is_file() {
            return Ok(None);
        }
        let env = read_encrypted_session_file(&self.store_dir, &self.passphrase)?;
        Ok(Some(env.auth.tokens().clone()))
    }
}

impl fmt::Debug for SessionPersistenceGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionPersistenceGuard")
            .field("store_dir", &self.store_dir)
            .field("homeserver_url", &self.homeserver_url)
            .field("write_seq", &self.write_seq)
            .field("logged_out", &self.logged_out)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use matrix_sdk_store_encryption::StoreCipher;
    use tempfile::TempDir;

    use super::{
        decode_encrypted_session_bytes, encode_encrypted_session_bytes,
        read_encrypted_session_file, write_encrypted_session_atomic, EncryptedSessionDiskFile,
        LegacyV1MatrixSession, LegacyV1Payload, PersistedAuthSession, PersistedSessionMeta,
        PersistedSessionTokens, SessionEnvelopeV2, SessionPersistenceGuard,
        SESSION_ENVELOPE_FILENAME,
    };

    #[test]
    fn decodes_legacy_v1_matrix_session_envelope() {
        let legacy = LegacyV1Payload {
            homeserver_url: "http://localhost:8008".to_owned(),
            session: LegacyV1MatrixSession {
                user_id: "@alice:localhost:8008".to_owned(),
                device_id: "DEV1".to_owned(),
                access_token: "syt_access_1".to_owned(),
                refresh_token: Some("syr_refresh_1".to_owned()),
            },
        };
        let cipher = StoreCipher::new().expect("cipher");
        let exported_cipher = cipher.export("pw123").expect("export");
        let ciphertext = cipher.encrypt_value(&legacy).expect("encrypt");
        let bytes = serde_json::to_vec(&EncryptedSessionDiskFile {
            exported_cipher,
            ciphertext,
        })
        .expect("serialize");

        let decoded = decode_encrypted_session_bytes(&bytes, "pw123").expect("decode v1");
        assert_eq!(decoded.version, 2);
        assert_eq!(decoded.homeserver_url, "http://localhost:8008");
        match decoded.auth {
            PersistedAuthSession::Matrix { meta, tokens } => {
                assert_eq!(meta.user_id, "@alice:localhost:8008");
                assert_eq!(meta.device_id, "DEV1");
                assert_eq!(tokens.access_token, "syt_access_1");
                assert_eq!(tokens.refresh_token.as_deref(), Some("syr_refresh_1"));
            }
            PersistedAuthSession::OAuth { .. } => panic!("expected Matrix auth variant"),
        }
    }

    #[test]
    fn v2_oauth_and_matrix_round_trip_and_wrong_passphrase_fails() {
        let oauth_env = SessionEnvelopeV2::new(
            "https://matrix-client.matrix.org".to_owned(),
            PersistedAuthSession::OAuth {
                client_id: "client_123".to_owned(),
                meta: PersistedSessionMeta {
                    user_id: "@alice:matrix.org".to_owned(),
                    device_id: "OAUTHDEV".to_owned(),
                },
                tokens: PersistedSessionTokens {
                    access_token: "mat_access_1".to_owned(),
                    refresh_token: Some("mat_refresh_1".to_owned()),
                },
            },
        );
        let bytes = encode_encrypted_session_bytes("strong-pass", &oauth_env).expect("encode");
        assert!(decode_encrypted_session_bytes(&bytes, "wrong-pass").is_err());

        let decoded = decode_encrypted_session_bytes(&bytes, "strong-pass").expect("decode");
        assert_eq!(decoded, oauth_env);
        assert!(format!("{:?}", decoded.auth.tokens()).contains("[REDACTED]"));
        assert!(!format!("{:?}", decoded.auth.tokens()).contains("mat_access_1"));
    }

    #[test]
    fn persistence_guard_rotates_atomically_and_prevents_post_logout_resurrection() {
        let dir = TempDir::new().expect("tempdir");
        let mut guard = SessionPersistenceGuard::new(
            dir.path().to_path_buf(),
            "secret".to_owned(),
            "https://matrix.org".to_owned(),
        );

        let initial = SessionEnvelopeV2::new(
            "https://matrix.org".to_owned(),
            PersistedAuthSession::OAuth {
                client_id: "cid".to_owned(),
                meta: PersistedSessionMeta {
                    user_id: "@a:matrix.org".to_owned(),
                    device_id: "D1".to_owned(),
                },
                tokens: PersistedSessionTokens {
                    access_token: "acc-1".to_owned(),
                    refresh_token: Some("ref-1".to_owned()),
                },
            },
        );
        guard.save(&initial).expect("save initial");

        let rotated = SessionEnvelopeV2::new(
            "https://matrix.org".to_owned(),
            PersistedAuthSession::OAuth {
                client_id: "cid".to_owned(),
                meta: PersistedSessionMeta {
                    user_id: "@a:matrix.org".to_owned(),
                    device_id: "D1".to_owned(),
                },
                tokens: PersistedSessionTokens {
                    access_token: "acc-2".to_owned(),
                    refresh_token: Some("ref-2".to_owned()),
                },
            },
        );
        guard.save(&rotated).expect("save rotated");

        let loaded = read_encrypted_session_file(dir.path(), "secret").expect("read rotated");
        assert_eq!(loaded.auth.tokens().access_token, "acc-2");
        assert_eq!(loaded.auth.tokens().refresh_token.as_deref(), Some("ref-2"));
        assert_eq!(
            guard.reload_tokens().expect("reload").unwrap().access_token,
            "acc-2"
        );

        // Mark logged out and delete file -> save becomes no-op, reload returns Ok(None) cleanly
        guard.mark_logged_out();
        std::fs::remove_file(dir.path().join(SESSION_ENVELOPE_FILENAME)).expect("remove");
        guard
            .save(&initial)
            .expect("post-logout save must be no-op");
        assert!(!dir.path().join(SESSION_ENVELOPE_FILENAME).exists());
        assert_eq!(guard.reload_tokens().expect("post-logout reload"), None);

        // Even when not logged out, missing file returns Ok(None) cleanly without panicking
        let fresh_guard = SessionPersistenceGuard::new(
            dir.path().to_path_buf(),
            "secret".to_owned(),
            "https://matrix.org".to_owned(),
        );
        assert_eq!(
            fresh_guard.reload_tokens().expect("missing file reload"),
            None
        );

        // Direct atomic write helper sanity check
        write_encrypted_session_atomic(dir.path(), "secret", &initial, 9).expect("atomic");
        assert!(dir.path().join(SESSION_ENVELOPE_FILENAME).is_file());
    }

    #[test]
    fn persist_and_restore_use_identical_session_envelope_path() {
        let dir = TempDir::new().expect("tempdir");
        let store_dir = dir.path().join("sdk_store");
        let expected_path = store_dir.join(SESSION_ENVELOPE_FILENAME);
        assert_eq!(
            expected_path.file_name().and_then(|n| n.to_str()),
            Some("ratrix_session.enc")
        );

        let mut guard = SessionPersistenceGuard::new(
            store_dir.clone(),
            "pass-123".to_owned(),
            "http://localhost:8008".to_owned(),
        );
        let matrix_env = SessionEnvelopeV2::new(
            "http://localhost:8008".to_owned(),
            PersistedAuthSession::Matrix {
                meta: PersistedSessionMeta {
                    user_id: "@alice:localhost:8008".to_owned(),
                    device_id: "DEV1".to_owned(),
                },
                tokens: PersistedSessionTokens {
                    access_token: "acc-m".to_owned(),
                    refresh_token: Some("ref-m".to_owned()),
                },
            },
        );
        guard.save(&matrix_env).expect("save matrix envelope");
        assert!(
            expected_path.is_file(),
            "login persistence must write exact path {}",
            expected_path.display()
        );
        let restored_matrix = read_encrypted_session_file(&store_dir, "pass-123")
            .expect("restore must read exact written path");
        assert_eq!(restored_matrix, matrix_env);

        let oauth_env = SessionEnvelopeV2::new(
            "https://matrix.org".to_owned(),
            PersistedAuthSession::OAuth {
                client_id: "cid-1".to_owned(),
                meta: PersistedSessionMeta {
                    user_id: "@alice:matrix.org".to_owned(),
                    device_id: "OAUTH1".to_owned(),
                },
                tokens: PersistedSessionTokens {
                    access_token: "acc-o".to_owned(),
                    refresh_token: Some("ref-o".to_owned()),
                },
            },
        );
        guard.save(&oauth_env).expect("save oauth envelope");
        assert!(expected_path.is_file());
        let restored_oauth = read_encrypted_session_file(&store_dir, "pass-123")
            .expect("restore must read exact written OAuth path");
        assert_eq!(restored_oauth, oauth_env);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn atomic_session_write_enforces_0600_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new().expect("tempdir");
        let env = SessionEnvelopeV2::new(
            "https://matrix.org".to_owned(),
            PersistedAuthSession::Matrix {
                meta: PersistedSessionMeta {
                    user_id: "@alice:matrix.org".to_owned(),
                    device_id: "DEV1".to_owned(),
                },
                tokens: PersistedSessionTokens {
                    access_token: "acc-perm".to_owned(),
                    refresh_token: None,
                },
            },
        );

        write_encrypted_session_atomic(dir.path(), "secret", &env, 1).expect("atomic write");
        let final_path = dir.path().join(SESSION_ENVELOPE_FILENAME);
        let mode = std::fs::metadata(&final_path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "fresh session envelope must be mode 0600");

        // Even if a stale temp file exists with overly broad permissions, rewriting tightens it to 0600.
        let pid = std::process::id();
        let stale_tmp = dir
            .path()
            .join(format!("{SESSION_ENVELOPE_FILENAME}.tmp.{pid}.2"));
        std::fs::write(&stale_tmp, b"stale").expect("write stale tmp");
        std::fs::set_permissions(&stale_tmp, std::fs::Permissions::from_mode(0o644))
            .expect("set 0644 on stale tmp");

        write_encrypted_session_atomic(dir.path(), "secret", &env, 2)
            .expect("atomic write over stale tmp");
        let mode_after = std::fs::metadata(&final_path)
            .expect("metadata after")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode_after, 0o600,
            "session envelope written over stale temp file must be mode 0600"
        );
    }
}
