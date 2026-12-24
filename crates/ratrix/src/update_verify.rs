//! Fail-closed Ed25519 signature verification, SHA-256 streaming validation,
//! trusted release URL checks, and rollback-safe atomic binary swaps.

use std::{
    fmt,
    fs::{self, File},
    io::{self, BufReader, Read},
    path::{Path, PathBuf},
};

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};

/// Compile-time pinned Ed25519 public key (32 raw bytes, standard base64).
///
/// Unset or empty in dev/unsigned builds, causing in-app updates to fail closed.
pub const RELEASE_SIGNING_PUBLIC_KEY_B64: Option<&str> =
    option_env!("RATRIX_RELEASE_PUBLIC_KEY_B64");

/// Header required on the first non-empty line of `SHA256SUMS.txt.sig`.
pub const SIGNATURE_HEADER: &str = "# ratrix-ed25519-v1";

/// Maximum accepted size of `SHA256SUMS.txt` (64 KiB).
pub const MAX_CHECKSUM_FILE_BYTES: usize = 64 * 1024;

/// Maximum accepted size of `SHA256SUMS.txt.sig` (4 KiB).
pub const MAX_SIGNATURE_FILE_BYTES: usize = 4 * 1024;

/// Maximum accepted size of a downloaded release installer or archive (512 MiB).
pub const MAX_UPDATE_ASSET_BYTES: u64 = 512 * 1024 * 1024;

/// Exact HTTPS hosts permitted for GitHub Release downloads and redirects.
pub const TRUSTED_RELEASE_HOSTS: &[&str] = &[
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// Errors returned while validating release metadata, signatures, URLs, or payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateVerifyError {
    SigningKeyNotConfigured,
    InvalidPublicKey(String),
    InvalidSignatureFormat(String),
    InvalidSignature,
    MissingChecksumEntry(String),
    InvalidChecksumFormat(String),
    ChecksumMismatch { expected: String, actual: String },
    AssetTooLarge { actual: u64, max: u64 },
    UrlNotAllowed(String),
    Io(String),
}

impl fmt::Display for UpdateVerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SigningKeyNotConfigured => write!(
                f,
                "In-app signed updates are not enabled in this build yet (release signing key not pinned). Use [RELEASE NOTES] to download manually."
            ),
            Self::InvalidPublicKey(msg) => write!(f, "Invalid release signing key: {msg}"),
            Self::InvalidSignatureFormat(msg) => write!(f, "Invalid release signature format: {msg}"),
            Self::InvalidSignature => write!(f, "Ed25519 signature verification failed"),
            Self::MissingChecksumEntry(name) => {
                write!(f, "No SHA-256 entry found for '{name}' in SHA256SUMS.txt")
            }
            Self::InvalidChecksumFormat(msg) => write!(f, "Invalid SHA-256 checksum entry: {msg}"),
            Self::ChecksumMismatch { expected, actual } => write!(
                f,
                "SHA-256 mismatch (expected {expected}, got {actual})"
            ),
            Self::AssetTooLarge { actual, max } => {
                write!(f, "Update asset exceeds size limit ({actual} > {max} bytes)")
            }
            Self::UrlNotAllowed(url) => write!(f, "Untrusted update download URL rejected: {url}"),
            Self::Io(msg) => write!(f, "Update I/O error: {msg}"),
        }
    }
}

impl std::error::Error for UpdateVerifyError {}

/// Resolves the compile-time pinned Ed25519 verifying key, failing closed if absent or empty.
pub fn configured_verifying_key() -> Result<VerifyingKey, UpdateVerifyError> {
    resolve_verifying_key(RELEASE_SIGNING_PUBLIC_KEY_B64)
}

/// Pure resolver treating `None` or whitespace-only strings as `SigningKeyNotConfigured`.
pub fn resolve_verifying_key(raw: Option<&str>) -> Result<VerifyingKey, UpdateVerifyError> {
    let trimmed = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(UpdateVerifyError::SigningKeyNotConfigured)?;
    parse_verifying_key_b64(trimmed)
}

/// Decodes a standard base64-encoded 32-byte raw Ed25519 public key.
pub fn parse_verifying_key_b64(key_b64: &str) -> Result<VerifyingKey, UpdateVerifyError> {
    let bytes = BASE64_STANDARD
        .decode(key_b64.trim())
        .map_err(|e| UpdateVerifyError::InvalidPublicKey(format!("invalid base64: {e}")))?;
    let key_bytes: [u8; 32] = bytes.try_into().map_err(|v: Vec<u8>| {
        UpdateVerifyError::InvalidPublicKey(format!("expected 32 bytes, got {}", v.len()))
    })?;
    VerifyingKey::from_bytes(&key_bytes)
        .map_err(|e| UpdateVerifyError::InvalidPublicKey(e.to_string()))
}

/// Parses a detached `# ratrix-ed25519-v1` signature file into an `ed25519_dalek::Signature`.
pub fn parse_ed25519_signature(sig_text: &str) -> Result<Signature, UpdateVerifyError> {
    let lines: Vec<&str> = sig_text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() != 2 || lines[0] != SIGNATURE_HEADER {
        return Err(UpdateVerifyError::InvalidSignatureFormat(format!(
            "expected '{SIGNATURE_HEADER}' header and one base64 line"
        )));
    }
    let bytes = BASE64_STANDARD
        .decode(lines[1])
        .map_err(|e| UpdateVerifyError::InvalidSignatureFormat(format!("invalid base64: {e}")))?;
    let sig_bytes: [u8; 64] = bytes.try_into().map_err(|v: Vec<u8>| {
        UpdateVerifyError::InvalidSignatureFormat(format!("expected 64 bytes, got {}", v.len()))
    })?;
    Ok(Signature::from_bytes(&sig_bytes))
}

/// Verifies `sums_bytes` against `sig_text` using strict Ed25519 verification.
pub fn verify_checksums_signature(
    sums_bytes: &[u8],
    sig_text: &str,
    key: &VerifyingKey,
) -> Result<(), UpdateVerifyError> {
    let signature = parse_ed25519_signature(sig_text)?;
    key.verify_strict(sums_bytes, &signature)
        .map_err(|_| UpdateVerifyError::InvalidSignature)
}

/// Extracts and validates the expected lowercase SHA-256 hex digest for `asset_name`.
pub fn extract_expected_sha256(
    sums_text: &str,
    asset_name: &str,
) -> Result<String, UpdateVerifyError> {
    for line in sums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let Some(digest_raw) = parts.next() else {
            continue;
        };
        let Some(rest) = parts.next() else {
            continue;
        };
        let name = rest.trim_start().trim_start_matches('*');
        if name == asset_name {
            if digest_raw.len() != 64 || !digest_raw.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(UpdateVerifyError::InvalidChecksumFormat(format!(
                    "expected 64 hex chars for '{asset_name}'"
                )));
            }
            return Ok(digest_raw.to_ascii_lowercase());
        }
    }
    Err(UpdateVerifyError::MissingChecksumEntry(
        asset_name.to_owned(),
    ))
}

/// Enforces `https://` and exact membership in [`TRUSTED_RELEASE_HOSTS`] (no userinfo or ports).
pub fn validate_release_download_url(url: &str) -> Result<(), UpdateVerifyError> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| UpdateVerifyError::UrlNotAllowed(url.to_owned()))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains(':') {
        return Err(UpdateVerifyError::UrlNotAllowed(url.to_owned()));
    }
    let host_lower = authority.to_ascii_lowercase();
    if TRUSTED_RELEASE_HOSTS.contains(&host_lower.as_str()) {
        Ok(())
    } else {
        Err(UpdateVerifyError::UrlNotAllowed(url.to_owned()))
    }
}

/// Encodes raw bytes as lowercase hexadecimal.
pub fn bytes_to_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Computes the lowercase SHA-256 hex digest of a file using 64 KiB streaming reads.
pub fn sha256_file_hex(path: &Path) -> Result<String, UpdateVerifyError> {
    let file = File::open(path).map_err(|e| UpdateVerifyError::Io(e.to_string()))?;
    let mut reader = BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| UpdateVerifyError::Io(e.to_string()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(bytes_to_lower_hex(&hasher.finalize()))
}

/// Verifies a file on disk matches `expected_hex` (case-insensitive) and returns the lowercase digest.
pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<String, UpdateVerifyError> {
    let expected = expected_hex.trim().to_ascii_lowercase();
    let actual = sha256_file_hex(path)?;
    if actual == expected {
        Ok(actual)
    } else {
        Err(UpdateVerifyError::ChecksumMismatch { expected, actual })
    }
}

fn build_same_dir_stage_path(target: &Path) -> PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("ratrix");
    parent.join(format!(".{file_name}.ratrix-stage.{}", std::process::id()))
}

fn copy_file_synced_with_permissions(src: &Path, dst: &Path) -> io::Result<()> {
    let mut reader = File::open(src)?;
    let perms = reader.metadata()?.permissions();
    let mut writer = File::create(dst)?;
    if let Err(err) = io::copy(&mut reader, &mut writer).and_then(|_| writer.sync_all()) {
        drop(writer);
        let _ = fs::remove_file(dst);
        return Err(err);
    }
    drop(writer);
    if let Err(err) = fs::set_permissions(dst, perms) {
        let _ = fs::remove_file(dst);
        return Err(err);
    }
    Ok(())
}

/// Replaces `target` with `staged_new`, keeping `backup_path` to roll back on rename failure.
///
/// Always stages `staged_new` into `target`'s parent directory before modifying `target`,
/// falling back to a synced permission-preserving copy when `staged_new` lives on a different
/// filesystem (`io::ErrorKind::CrossesDevices` / `EXDEV`).
pub fn atomic_swap_with_rollback(
    target: &Path,
    staged_new: &Path,
    backup_path: &Path,
) -> Result<(), String> {
    atomic_swap_with_rollback_with_rename(target, staged_new, backup_path, |src, dst| {
        fs::rename(src, dst)
    })
}

fn atomic_swap_with_rollback_with_rename<F>(
    target: &Path,
    staged_new: &Path,
    backup_path: &Path,
    mut rename_fn: F,
) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    if !staged_new.is_file() {
        return Err(format!(
            "Staged update file does not exist: {}",
            staged_new.display()
        ));
    }

    let same_dir_stage = build_same_dir_stage_path(target);
    if same_dir_stage.exists() {
        let _ = fs::remove_file(&same_dir_stage);
    }

    let copied_cross_device = match rename_fn(staged_new, &same_dir_stage) {
        Ok(()) => false,
        Err(err) if err.kind() == io::ErrorKind::CrossesDevices => {
            copy_file_synced_with_permissions(staged_new, &same_dir_stage).map_err(|e| {
                format!(
                    "Failed copying cross-device update into {}: {e}",
                    same_dir_stage.display()
                )
            })?;
            true
        }
        Err(err) => {
            return Err(format!(
                "Failed staging update beside {}: {err}",
                target.display()
            ));
        }
    };

    let had_target = target.exists();
    if had_target {
        if backup_path.exists() {
            let _ = fs::remove_file(backup_path);
        }
        if let Err(err) = rename_fn(target, backup_path) {
            if !copied_cross_device {
                let _ = fs::rename(&same_dir_stage, staged_new);
            } else {
                let _ = fs::remove_file(&same_dir_stage);
            }
            return Err(format!("Failed backing up {}: {err}", target.display()));
        }
    }

    if let Err(err) = rename_fn(&same_dir_stage, target) {
        if had_target && backup_path.exists() {
            let _ = fs::rename(backup_path, target);
        }
        if !copied_cross_device {
            let _ = fs::rename(&same_dir_stage, staged_new);
        } else {
            let _ = fs::remove_file(&same_dir_stage);
        }
        return Err(format!(
            "Failed moving update into {}: {err}",
            target.display()
        ));
    }

    if had_target {
        let _ = fs::remove_file(backup_path);
    }
    if copied_cross_device {
        let _ = fs::remove_file(staged_new);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn hex_to_bytes(hex: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(hex.len() / 2);
        let bytes = hex.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let hi = (bytes[i] as char).to_digit(16).expect("hex hi") as u8;
            let lo = (bytes[i + 1] as char).to_digit(16).expect("hex lo") as u8;
            out.push((hi << 4) | lo);
            i += 2;
        }
        out
    }

    #[test]
    fn resolve_verifying_key_fails_closed_when_unset_or_empty() {
        assert_eq!(
            resolve_verifying_key(None),
            Err(UpdateVerifyError::SigningKeyNotConfigured)
        );
        assert_eq!(
            resolve_verifying_key(Some("")),
            Err(UpdateVerifyError::SigningKeyNotConfigured)
        );
        assert_eq!(
            resolve_verifying_key(Some("   \n\t  ")),
            Err(UpdateVerifyError::SigningKeyNotConfigured)
        );
        assert!(matches!(
            resolve_verifying_key(Some("not-base64!!!")),
            Err(UpdateVerifyError::InvalidPublicKey(_))
        ));
    }

    #[test]
    fn ed25519_verify_strict_accepts_rfc8032_vectors_and_rejects_tampering() {
        // RFC 8032 Section 7.1 TEST 1 (empty message)
        let pk1_bytes =
            hex_to_bytes("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a");
        let sig1_bytes = hex_to_bytes(
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155\
             5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        );
        let pk1_b64 = BASE64_STANDARD.encode(&pk1_bytes);
        let sig1_text = format!(
            "{SIGNATURE_HEADER}\n{}\n",
            BASE64_STANDARD.encode(&sig1_bytes)
        );
        let key1 = parse_verifying_key_b64(&pk1_b64).expect("valid pk1");
        assert!(verify_checksums_signature(b"", &sig1_text, &key1).is_ok());

        // RFC 8032 Section 7.1 TEST 2 (single byte 0x72)
        let pk2_bytes =
            hex_to_bytes("3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c");
        let sig2_bytes = hex_to_bytes(
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da\
             085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        );
        let key2 = parse_verifying_key_b64(&BASE64_STANDARD.encode(&pk2_bytes)).expect("valid pk2");
        let sig2_text = format!(
            "{SIGNATURE_HEADER}\n{}\n",
            BASE64_STANDARD.encode(&sig2_bytes)
        );
        assert!(verify_checksums_signature(b"\x72", &sig2_text, &key2).is_ok());

        // Tampered payload fails closed.
        assert_eq!(
            verify_checksums_signature(b"\x73", &sig2_text, &key2),
            Err(UpdateVerifyError::InvalidSignature)
        );
        // Wrong public key fails closed.
        assert_eq!(
            verify_checksums_signature(b"\x72", &sig2_text, &key1),
            Err(UpdateVerifyError::InvalidSignature)
        );
        // Tampered signature byte fails closed.
        let mut bad_sig = sig2_bytes.clone();
        bad_sig[0] ^= 0x01;
        let bad_sig_text = format!("{SIGNATURE_HEADER}\n{}\n", BASE64_STANDARD.encode(&bad_sig));
        assert_eq!(
            verify_checksums_signature(b"\x72", &bad_sig_text, &key2),
            Err(UpdateVerifyError::InvalidSignature)
        );
        // Missing header fails format validation.
        assert!(matches!(
            verify_checksums_signature(b"\x72", &BASE64_STANDARD.encode(&sig2_bytes), &key2),
            Err(UpdateVerifyError::InvalidSignatureFormat(_))
        ));
    }

    #[test]
    fn extract_expected_sha256_handles_standard_binary_missing_and_invalid_entries() {
        let digest = "A".repeat(64);
        let sums = format!(
            "{}  ratrix-v0.4.7-x86_64-linux.tar.gz\n\
             {digest} *ratrix-v0.4.7-x86_64-windows-setup.exe\n\
             not-a-hex  bad.bin\n",
            "b".repeat(64)
        );
        assert_eq!(
            extract_expected_sha256(&sums, "ratrix-v0.4.7-x86_64-windows-setup.exe"),
            Ok("a".repeat(64))
        );
        assert_eq!(
            extract_expected_sha256(&sums, "ratrix-v0.4.7-x86_64-linux.tar.gz"),
            Ok("b".repeat(64))
        );
        assert!(matches!(
            extract_expected_sha256(&sums, "missing.exe"),
            Err(UpdateVerifyError::MissingChecksumEntry(_))
        ));
        assert!(matches!(
            extract_expected_sha256(&sums, "bad.bin"),
            Err(UpdateVerifyError::InvalidChecksumFormat(_))
        ));
    }

    #[test]
    fn validate_release_download_url_allows_only_trusted_https_github_hosts() {
        for ok in [
            "https://github.com/M-K-B-Solutions/Ratrix/releases/download/v0.4.7/SHA256SUMS.txt",
            "https://api.github.com/repos/M-K-B-Solutions/Ratrix/releases/latest",
            "https://objects.githubusercontent.com/github-production-release-asset/123?sig=abc",
            "https://release-assets.githubusercontent.com/github-production-release-asset/456",
        ] {
            assert_eq!(validate_release_download_url(ok), Ok(()), "{ok}");
        }
        for bad in [
            "http://github.com/M-K-B-Solutions/Ratrix/releases/download/v0.4.7/a",
            "https://evil.example/github.com/a",
            "https://github.com@evil.example/a",
            "https://github.com:8443/a",
            "file:///etc/passwd",
        ] {
            assert!(
                matches!(
                    validate_release_download_url(bad),
                    Err(UpdateVerifyError::UrlNotAllowed(_))
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn verify_file_sha256_matches_and_detects_tampering() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("payload.bin");
        fs::write(&path, b"ratrix").expect("write");
        // SHA-256("ratrix")
        let actual = sha256_file_hex(&path).expect("sha256");
        assert_eq!(
            verify_file_sha256(&path, &actual.to_ascii_uppercase()),
            Ok(actual.clone())
        );
        fs::write(&path, b"ratriX").expect("tamper");
        assert!(matches!(
            verify_file_sha256(&path, &actual),
            Err(UpdateVerifyError::ChecksumMismatch { .. })
        ));
    }

    #[test]
    fn atomic_swap_with_rollback_swaps_cleanly_and_restores_on_failure() {
        let dir = TempDir::new().expect("tempdir");
        let target = dir.path().join("Ratrix.AppImage");
        let staged = dir.path().join("Ratrix.new");
        let backup = dir.path().join("Ratrix.bak");

        fs::write(&target, b"old-binary").expect("write old");
        fs::write(&staged, b"new-binary").expect("write new");
        atomic_swap_with_rollback(&target, &staged, &backup).expect("swap ok");
        assert_eq!(fs::read(&target).expect("read target"), b"new-binary");
        assert!(!backup.exists(), "backup should be removed on success");
        assert!(!staged.exists(), "staged file should be moved");

        // Failure case: staged file missing -> original target must remain intact.
        let missing = dir.path().join("does-not-exist");
        assert!(atomic_swap_with_rollback(&target, &missing, &backup).is_err());
        assert_eq!(fs::read(&target).expect("restored target"), b"new-binary");
        assert!(!backup.exists(), "backup should be restored back to target");
    }

    #[test]
    fn atomic_swap_with_rollback_falls_back_to_same_dir_copy_on_cross_device() {
        let stage_dir = TempDir::new().expect("stage tempdir");
        let target_dir = TempDir::new().expect("target tempdir");
        let target = target_dir.path().join("Ratrix.AppImage");
        let staged = stage_dir.path().join("Ratrix.new");
        let backup = target_dir.path().join("Ratrix.bak");

        fs::write(&target, b"old-appimage").expect("write old");
        fs::write(&staged, b"new-appimage").expect("write new");
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&staged).expect("meta").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&staged, perms).expect("chmod");
        }

        let stage_path_copy = staged.clone();
        atomic_swap_with_rollback_with_rename(&target, &staged, &backup, |src, dst| {
            if src == stage_path_copy {
                Err(io::Error::from(io::ErrorKind::CrossesDevices))
            } else {
                fs::rename(src, dst)
            }
        })
        .expect("cross-device swap should succeed via same-dir copy");

        assert_eq!(fs::read(&target).expect("read target"), b"new-appimage");
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o755, "executable mode must be preserved across copy");
        }
        assert!(!staged.exists(), "staged source should be cleaned up");
        assert!(!backup.exists(), "backup should be cleaned up");
        assert!(!build_same_dir_stage_path(&target).exists());
    }

    #[test]
    fn atomic_swap_with_rollback_restores_backup_when_final_rename_fails() {
        let dir = TempDir::new().expect("tempdir");
        let target = dir.path().join("Ratrix.AppImage");
        let staged = dir.path().join("Ratrix.new");
        let backup = dir.path().join("Ratrix.bak");

        fs::write(&target, b"old-binary").expect("write old");
        fs::write(&staged, b"new-binary").expect("write new");

        let target_copy = target.clone();
        let res = atomic_swap_with_rollback_with_rename(&target, &staged, &backup, |src, dst| {
            if dst == target_copy {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            } else {
                fs::rename(src, dst)
            }
        });
        assert!(res.is_err());
        assert_eq!(fs::read(&target).expect("restored target"), b"old-binary");
        assert!(staged.exists(), "staged file should be restored on failure");
        assert!(!backup.exists(), "backup should be restored to target");
    }
}
