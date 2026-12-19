//! Dual-sink structured tracing setup (`stdout` + rotating session log file).
//!
//! Resolves the log directory from `$XDG_STATE_HOME/ratrix/logs` (falling back to
//! `$HOME/.local/state/ratrix/logs` on Linux or local app data on Windows) so isolated
//! test runs overriding `XDG_STATE_HOME` never touch the user's real state directory.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter, Layer};

/// Active session log filename inside the resolved log directory.
pub const SESSION_LOG_FILENAME: &str = "ratrix-session.log";

/// Maximum number of session log files retained (1 active + 4 rotated backups).
pub const MAX_LOG_FILES: usize = 5;

/// Maximum bytes written to the active session log file per process session (16 MiB).
pub const MAX_SESSION_LOG_BYTES: u64 = 16 * 1024 * 1024;

/// Single marker line written once when the session log hits [`MAX_SESSION_LOG_BYTES`].
const SESSION_LOG_TRUNCATION_SENTINEL: &[u8] = b"[ratrix: session log truncated at 16 MiB limit]\n";

/// Default `EnvFilter` directive for stdout output when `RUST_LOG` is unset.
pub const DEFAULT_STDOUT_FILTER: &str =
    "ratrix=info,ratrix_core=info,ratrix_rtc=info,ratrix_media=info,ratrix_ui=info";

/// Default `EnvFilter` directive for the session log file when `RUST_LOG` is unset.
pub const DEFAULT_FILE_FILTER: &str =
    "ratrix=debug,ratrix_core=debug,ratrix_rtc=debug,ratrix_media=debug,ratrix_ui=debug";

/// Resolved session log paths passed to the UI for diagnostics export/open actions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLogPaths {
    pub log_dir: PathBuf,
    pub session_log_file: PathBuf,
}

/// Pure, testable log directory resolver honoring `XDG_STATE_HOME` first.
pub fn resolve_log_dir_with(
    xdg_state_home: Option<&str>,
    platform_state_dir: Option<&Path>,
    home_dir: Option<&Path>,
) -> PathBuf {
    if let Some(custom) = xdg_state_home.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(custom).join("ratrix").join("logs");
    }

    if let Some(dir) = platform_state_dir {
        return dir.join("ratrix").join("logs");
    }

    #[cfg(target_os = "linux")]
    {
        if let Some(home) = home_dir {
            return home
                .join(".local")
                .join("state")
                .join("ratrix")
                .join("logs");
        }
        PathBuf::from(".").join("ratrix").join("logs")
    }

    #[cfg(target_os = "windows")]
    {
        if let Some(home) = home_dir {
            return home.join("ratrix").join("logs");
        }
        PathBuf::from(".").join("ratrix").join("logs")
    }
}

/// Resolves the session log directory from runtime environment and OS state paths.
pub fn resolve_log_dir() -> PathBuf {
    let xdg_state_home = std::env::var("XDG_STATE_HOME").ok();
    #[cfg(target_os = "linux")]
    let platform_state_dir = dirs::state_dir();
    #[cfg(target_os = "windows")]
    let platform_state_dir = dirs::data_local_dir();
    let home_dir = dirs::home_dir();

    resolve_log_dir_with(
        xdg_state_home.as_deref(),
        platform_state_dir.as_deref(),
        home_dir.as_deref(),
    )
}

fn rotated_log_path(log_dir: &Path, index: usize) -> PathBuf {
    log_dir.join(format!("ratrix-session.{index}.log"))
}

fn parse_rotated_index(file_name: &str) -> Option<usize> {
    let inner = file_name
        .strip_prefix("ratrix-session.")?
        .strip_suffix(".log")?;
    inner.parse::<usize>().ok()
}

/// Rotates existing `ratrix-session*.log` files (capping at `max_files`) and opens a fresh
/// truncated `ratrix-session.log` file.
pub fn rotate_and_open_session_log(
    log_dir: &Path,
    max_files: usize,
) -> std::io::Result<(SessionLogPaths, File)> {
    fs::create_dir_all(log_dir)?;

    let max_backups = max_files.saturating_sub(1);
    let active_path = log_dir.join(SESSION_LOG_FILENAME);

    if max_backups == 0 {
        if let Ok(entries) = fs::read_dir(log_dir) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if parse_rotated_index(name).is_some() {
                        let _ = fs::remove_file(entry.path());
                    }
                }
            }
        }
    } else {
        let oldest = rotated_log_path(log_dir, max_backups);
        if oldest.exists() {
            let _ = fs::remove_file(&oldest);
        }

        for idx in (1..max_backups).rev() {
            let src = rotated_log_path(log_dir, idx);
            if src.exists() {
                let dst = rotated_log_path(log_dir, idx + 1);
                fs::rename(&src, &dst)?;
            }
        }

        if active_path.exists() {
            let first_backup = rotated_log_path(log_dir, 1);
            fs::rename(&active_path, &first_backup)?;
        }

        if let Ok(entries) = fs::read_dir(log_dir) {
            for entry in entries.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    if let Some(idx) = parse_rotated_index(name) {
                        if idx == 0 || idx > max_backups {
                            let _ = fs::remove_file(entry.path());
                        }
                    }
                }
            }
        }
    }

    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&active_path)?;

    Ok((
        SessionLogPaths {
            log_dir: log_dir.to_path_buf(),
            session_log_file: active_path,
        },
        file,
    ))
}

/// Size-capped writer for the session log file.
///
/// Once `max_bytes` have been accepted it writes a single truncation sentinel line and silently
/// discards all subsequent writes for the rest of the session.
pub struct BoundedLogWriter<W: Write> {
    inner: W,
    written: u64,
    max_bytes: u64,
    sentinel_written: bool,
}

impl<W: Write> BoundedLogWriter<W> {
    pub fn new(inner: W) -> Self {
        Self::with_cap(inner, MAX_SESSION_LOG_BYTES)
    }

    pub fn with_cap(inner: W, max_bytes: u64) -> Self {
        Self {
            inner,
            written: 0,
            max_bytes,
            sentinel_written: false,
        }
    }

    pub fn into_inner(self) -> W {
        self.inner
    }

    fn write_sentinel_once(&mut self) {
        if self.sentinel_written {
            return;
        }
        self.sentinel_written = true;
        let _ = self.inner.write_all(SESSION_LOG_TRUNCATION_SENTINEL);
        let _ = self.inner.flush();
    }
}

impl<W: Write> Write for BoundedLogWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.sentinel_written {
            return Ok(buf.len());
        }
        let remaining = self.max_bytes.saturating_sub(self.written);
        if (buf.len() as u64) <= remaining {
            let written = self.inner.write(buf)?;
            self.written += written as u64;
            if self.written >= self.max_bytes {
                self.write_sentinel_once();
            }
            Ok(written)
        } else {
            let allowed = remaining as usize;
            if allowed > 0 {
                self.inner.write_all(&buf[..allowed])?;
                self.written += allowed as u64;
            }
            self.write_sentinel_once();
            Ok(buf.len())
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Initializes dual-layer tracing (`stdout` at `INFO` + non-ANSI session file at `DEBUG`),
/// honoring `RUST_LOG` overrides for both layers. Never panics if the log file cannot be opened.
pub fn init_tracing() -> Option<SessionLogPaths> {
    let stdout_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_STDOUT_FILTER));
    let file_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILE_FILTER));

    let stdout_layer = tracing_subscriber::fmt::layer()
        .with_target(true)
        .with_filter(stdout_filter);

    let log_dir = resolve_log_dir();
    match rotate_and_open_session_log(&log_dir, MAX_LOG_FILES) {
        Ok((paths, file)) => {
            let file_layer = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_target(true)
                .with_writer(Mutex::new(BoundedLogWriter::new(file)))
                .with_filter(file_filter);

            let _ = tracing_subscriber::registry()
                .with(stdout_layer)
                .with(file_layer)
                .try_init();

            tracing::info!(
                log_file = %paths.session_log_file.display(),
                "Initialized dual tracing sink (stdout + session log file)"
            );
            Some(paths)
        }
        Err(err) => {
            eprintln!(
                "ratrix: warning: failed to open session log file in {}: {err}",
                log_dir.display()
            );
            let _ = tracing_subscriber::registry().with(stdout_layer).try_init();
            tracing::warn!(
                log_dir = %log_dir.display(),
                error = %err,
                "Failed to initialize session log file; continuing with stdout logging only"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn resolve_log_dir_respects_xdg_state_home_override() {
        let overridden = resolve_log_dir_with(
            Some("  /tmp/ratrix-test-state  "),
            Some(Path::new("/home/user/.local/state")),
            Some(Path::new("/home/user")),
        );
        assert_eq!(
            overridden,
            PathBuf::from("/tmp/ratrix-test-state/ratrix/logs")
        );

        let fallback_platform = resolve_log_dir_with(
            Some("   "),
            Some(Path::new("/var/tmp/state")),
            Some(Path::new("/home/user")),
        );
        assert_eq!(
            fallback_platform,
            PathBuf::from("/var/tmp/state/ratrix/logs")
        );

        let fallback_home = resolve_log_dir_with(None, None, Some(Path::new("/home/user")));
        #[cfg(target_os = "linux")]
        assert_eq!(
            fallback_home,
            PathBuf::from("/home/user/.local/state/ratrix/logs")
        );
        #[cfg(target_os = "windows")]
        assert_eq!(fallback_home, PathBuf::from("/home/user/ratrix/logs"));
    }

    #[test]
    fn bounded_log_writer_caps_size_and_writes_sentinel_once() {
        let mut writer = BoundedLogWriter::with_cap(Vec::new(), 16);
        writer.write_all(b"0123456789").expect("first write");
        writer.write_all(b"abcdefghij").expect("write past cap");
        writer.write_all(b"discarded").expect("post-cap write");
        writer.flush().expect("flush");

        let bytes = writer.into_inner();
        assert_eq!(bytes.len(), 16 + SESSION_LOG_TRUNCATION_SENTINEL.len());
        assert!(bytes.starts_with(b"0123456789abcdef"));
        assert!(bytes.ends_with(SESSION_LOG_TRUNCATION_SENTINEL));
        assert_eq!(
            bytes
                .windows(SESSION_LOG_TRUNCATION_SENTINEL.len())
                .filter(|window| *window == SESSION_LOG_TRUNCATION_SENTINEL)
                .count(),
            1
        );
    }

    #[test]
    fn rotate_and_open_session_log_shifts_and_caps_at_five_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log_dir = dir.path().join("logs");

        for run in 1..=7 {
            let (paths, mut file) =
                rotate_and_open_session_log(&log_dir, MAX_LOG_FILES).expect("rotate log");
            writeln!(file, "run-{run}").expect("write log line");
            assert_eq!(paths.session_log_file, log_dir.join(SESSION_LOG_FILENAME));
        }

        assert_eq!(
            fs::read_to_string(log_dir.join(SESSION_LOG_FILENAME)).expect("active"),
            "run-7\n"
        );
        assert_eq!(
            fs::read_to_string(log_dir.join("ratrix-session.1.log")).expect("backup 1"),
            "run-6\n"
        );
        assert_eq!(
            fs::read_to_string(log_dir.join("ratrix-session.2.log")).expect("backup 2"),
            "run-5\n"
        );
        assert_eq!(
            fs::read_to_string(log_dir.join("ratrix-session.3.log")).expect("backup 3"),
            "run-4\n"
        );
        assert_eq!(
            fs::read_to_string(log_dir.join("ratrix-session.4.log")).expect("backup 4"),
            "run-3\n"
        );
        assert!(!log_dir.join("ratrix-session.5.log").exists());
    }
}
