//! Cross-platform live external theme loader & watcher for `colors.toml`.
//!
//! Reads `$RATRIX_THEME_FILE` (when set and non-empty) or `<config_dir>/ratrix/colors.toml`,
//! supporting Material 3 `[colors]` palettes from tools such as Noctalia, Matugen, Luciole,
//! and Wallust as well as direct Ratrix token overrides.
//!
//! Safety & resource invariants:
//! - Rejects non-regular files (directories, FIFOs, devices) without blocking startup
//!   (`O_NONBLOCK` + `is_file()` checks on Linux; `is_file()` before and after open on Windows)
//!   and reverts to the locked monochrome palette when the file is absent or non-regular.
//! - Rejects files larger than `64 KiB` instead of silently truncating them.
//! - Runs all metadata & file I/O inside `spawn_blocking` so Tokio's core async workers never
//!   stall on slow/FUSE/NFS home directories.
//! - Pauses completely (zero timer wakeups, zero syscalls) while no Ratrix window is visible.
//! - Uses `750ms` polling when the file exists and `10s` polling when absent (`> 5s`
//!   `BG_RUNTIME_THREAD_KEEP_ALIVE`) so absent-file checks never pin a blocking-pool thread.

use std::{
    fs::{File, Metadata},
    io::Read as _,
    path::{Path, PathBuf},
    time::Duration,
};

use ratrix_theme::{apply_runtime_theme, reset_runtime_theme, ThemeOverridePalette};
use ratrix_ui::DesktopEvent;

const MAX_THEME_FILE_BYTES: u64 = 64 * 1024;
const THEME_POLL_INTERVAL_PRESENT: Duration = Duration::from_millis(750);
/// Must exceed `BG_RUNTIME_THREAD_KEEP_ALIVE` (`5s`) so absent-file polling lets idle blocking
/// pool threads exit cleanly instead of pinning one permanently.
const THEME_POLL_INTERVAL_ABSENT: Duration = Duration::from_secs(10);
const THEME_EVENT_SEND_TIMEOUT: Duration = Duration::from_secs(2);

/// Resolves the external theme file path (`$RATRIX_THEME_FILE` or `<config_dir>/ratrix/colors.toml`).
///
/// Uses `var_os` so non-UTF-8 paths on Linux are preserved verbatim.
pub fn resolve_theme_file_path() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os("RATRIX_THEME_FILE") {
        if let Some(s) = raw.to_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        } else if !raw.is_empty() {
            return Some(PathBuf::from(raw));
        }
    }
    dirs::config_dir().map(|dir| dir.join("ratrix").join("colors.toml"))
}

/// Abort-on-drop handle owning the background theme watcher task.
pub struct ThemeWatcherGuard(tokio::task::JoinHandle<()>);

impl Drop for ThemeWatcherGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    exists: bool,
    len: u64,
    dev: u64,
    ino: u64,
    ctime: i64,
    ctime_nsec: i64,
    mtime: i64,
    mtime_nsec: i64,
}

#[cfg(target_os = "linux")]
impl FileStamp {
    const fn absent() -> Self {
        Self {
            exists: false,
            len: 0,
            dev: 0,
            ino: 0,
            ctime: 0,
            ctime_nsec: 0,
            mtime: 0,
            mtime_nsec: 0,
        }
    }

    fn from_metadata(meta: &Metadata) -> Self {
        use std::os::linux::fs::MetadataExt as _;
        Self {
            exists: true,
            len: meta.len(),
            dev: meta.st_dev(),
            ino: meta.st_ino(),
            ctime: meta.st_ctime(),
            ctime_nsec: meta.st_ctime_nsec(),
            mtime: meta.st_mtime(),
            mtime_nsec: meta.st_mtime_nsec(),
        }
    }
}

#[cfg(target_os = "windows")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    exists: bool,
    creation_time: u64,
    last_write_time: u64,
    file_size: u64,
}

#[cfg(target_os = "windows")]
impl FileStamp {
    const fn absent() -> Self {
        Self {
            exists: false,
            creation_time: 0,
            last_write_time: 0,
            file_size: 0,
        }
    }

    fn from_metadata(meta: &Metadata) -> Self {
        use std::os::windows::fs::MetadataExt as _;
        Self {
            exists: true,
            creation_time: meta.creation_time(),
            last_write_time: meta.last_write_time(),
            file_size: meta.file_size(),
        }
    }
}

fn read_file_stamp(path: &Path) -> Result<FileStamp, std::io::Error> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => Ok(FileStamp::from_metadata(&meta)),
        Ok(_) => Ok(FileStamp::absent()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(FileStamp::absent()),
        Err(err) => Err(err),
    }
}

#[cfg(target_os = "linux")]
fn open_theme_file(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    const LINUX_O_NONBLOCK: i32 = 0o4000;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(LINUX_O_NONBLOCK)
        .open(path)
}

#[cfg(target_os = "windows")]
fn open_theme_file(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoadOutcome {
    Loaded { stamp: FileStamp, changed: bool },
    ResetToDefault { stamp: FileStamp, changed: bool },
    Rejected { stamp: FileStamp },
    TransientError,
}

fn load_theme_from_path_with_stamp(path: &Path) -> LoadOutcome {
    // Reject non-regular files before opening so a FIFO or device node never hangs startup.
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => {
            let changed = reset_runtime_theme();
            tracing::warn!(
                path = %path.display(),
                "External theme path is not a regular file; using default monochrome palette"
            );
            return LoadOutcome::ResetToDefault {
                stamp: FileStamp::absent(),
                changed,
            };
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let changed = reset_runtime_theme();
            if changed {
                tracing::info!(
                    path = %path.display(),
                    "External theme file removed; restored default monochrome palette"
                );
            }
            return LoadOutcome::ResetToDefault {
                stamp: FileStamp::absent(),
                changed,
            };
        }
        Err(err) => {
            tracing::debug!(path = %path.display(), %err, "Could not stat external theme file");
            return LoadOutcome::TransientError;
        }
    }

    let mut file = match open_theme_file(path) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let changed = reset_runtime_theme();
            if changed {
                tracing::info!(
                    path = %path.display(),
                    "External theme file removed; restored default monochrome palette"
                );
            }
            return LoadOutcome::ResetToDefault {
                stamp: FileStamp::absent(),
                changed,
            };
        }
        Err(err) => {
            tracing::debug!(path = %path.display(), %err, "Could not open external theme file");
            return LoadOutcome::TransientError;
        }
    };

    // Re-validate and capture the stamp from the opened handle to avoid TOCTOU races.
    let meta = match file.metadata() {
        Ok(m) => m,
        Err(err) => {
            tracing::debug!(path = %path.display(), %err, "Could not stat opened theme file");
            return LoadOutcome::TransientError;
        }
    };
    if !meta.is_file() {
        let changed = reset_runtime_theme();
        tracing::warn!(
            path = %path.display(),
            "Opened external theme path is not a regular file; using default monochrome palette"
        );
        return LoadOutcome::ResetToDefault {
            stamp: FileStamp::absent(),
            changed,
        };
    }

    let stamp = FileStamp::from_metadata(&meta);
    if meta.len() > MAX_THEME_FILE_BYTES {
        tracing::warn!(
            path = %path.display(),
            bytes = meta.len(),
            max_bytes = MAX_THEME_FILE_BYTES,
            "Rejecting oversized external theme file"
        );
        return LoadOutcome::Rejected { stamp };
    }

    let mut bytes = Vec::new();
    if let Err(err) = file
        .by_ref()
        .take(MAX_THEME_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
    {
        tracing::debug!(path = %path.display(), %err, "Could not read external theme file");
        return LoadOutcome::TransientError;
    }
    if bytes.len() as u64 > MAX_THEME_FILE_BYTES {
        tracing::warn!(
            path = %path.display(),
            max_bytes = MAX_THEME_FILE_BYTES,
            "Rejecting external theme file exceeding size limit"
        );
        return LoadOutcome::Rejected { stamp };
    }

    let content = match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(err) => {
            tracing::warn!(path = %path.display(), %err, "Rejecting non-UTF-8 external theme file");
            return LoadOutcome::Rejected { stamp };
        }
    };

    let palette = ThemeOverridePalette::parse_toml(&content);
    let changed = apply_runtime_theme(&palette);
    if changed {
        tracing::info!(path = %path.display(), "Applied external theme palette");
    }
    LoadOutcome::Loaded { stamp, changed }
}

/// Loads `colors.toml` from `path` (bounded to 64 KiB, regular files only) or resets to the
/// locked monochrome default when the file is absent or non-regular. Returns `true` if any active
/// runtime color token changed.
#[cfg(test)]
fn load_theme_from_path(path: &Path) -> bool {
    match load_theme_from_path_with_stamp(path) {
        LoadOutcome::Loaded { changed, .. } | LoadOutcome::ResetToDefault { changed, .. } => {
            changed
        }
        LoadOutcome::Rejected { .. } | LoadOutcome::TransientError => false,
    }
}

enum PollOutcome {
    Unchanged,
    Result(LoadOutcome),
}

async fn check_and_reload_once(
    path: &Path,
    last_stamp: &mut FileStamp,
    evt_tx: &flume::Sender<DesktopEvent>,
) -> bool {
    let path_for_poll = path.to_path_buf();
    let prev_stamp = *last_stamp;
    let outcome = tokio::task::spawn_blocking(move || match read_file_stamp(&path_for_poll) {
        Ok(current_stamp) if current_stamp == prev_stamp => PollOutcome::Unchanged,
        Ok(_) => PollOutcome::Result(load_theme_from_path_with_stamp(&path_for_poll)),
        Err(err) => {
            tracing::debug!(path = %path_for_poll.display(), %err, "Could not stat external theme file");
            PollOutcome::Result(LoadOutcome::TransientError)
        }
    })
    .await;

    let changed = match outcome {
        Ok(PollOutcome::Unchanged) | Err(_) => false,
        Ok(PollOutcome::Result(LoadOutcome::Loaded { stamp, changed }))
        | Ok(PollOutcome::Result(LoadOutcome::ResetToDefault { stamp, changed })) => {
            *last_stamp = stamp;
            changed
        }
        Ok(PollOutcome::Result(LoadOutcome::Rejected { stamp })) => {
            *last_stamp = stamp;
            false
        }
        // Do not advance `last_stamp` on transient errors (e.g. Windows editor sharing violations)
        // so the next poll retries cleanly.
        Ok(PollOutcome::Result(LoadOutcome::TransientError)) => false,
    };

    if changed {
        match tokio::time::timeout(
            THEME_EVENT_SEND_TIMEOUT,
            evt_tx.send_async(DesktopEvent::ThemeReloaded),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return false,
            Err(_) => {
                tracing::warn!("Timed out sending DesktopEvent::ThemeReloaded");
            }
        }
    }
    true
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopProbe {
    Paused,
    Checked,
}

#[cfg(test)]
struct LoopTestHooks {
    tick_rx: tokio::sync::mpsc::UnboundedReceiver<()>,
    probe_tx: tokio::sync::mpsc::UnboundedSender<LoopProbe>,
}

async fn watch_theme_loop_inner(
    path: PathBuf,
    initial_stamp: FileStamp,
    evt_tx: flume::Sender<DesktopEvent>,
    mut window_visible_rx: tokio::sync::watch::Receiver<bool>,
    present_interval: Duration,
    absent_interval: Duration,
    #[cfg(test)] mut test_hooks: Option<LoopTestHooks>,
) {
    let mut last_stamp = initial_stamp;
    let mut was_hidden = !*window_visible_rx.borrow_and_update();

    loop {
        if !*window_visible_rx.borrow_and_update() {
            was_hidden = true;
            #[cfg(test)]
            if let Some(ref hooks) = test_hooks {
                let _ = hooks.probe_tx.send(LoopProbe::Paused);
            }
            if window_visible_rx.changed().await.is_err() {
                return;
            }
            continue;
        }

        if was_hidden {
            was_hidden = false;
            if !check_and_reload_once(&path, &mut last_stamp, &evt_tx).await {
                return;
            }
            #[cfg(test)]
            if let Some(ref hooks) = test_hooks {
                let _ = hooks.probe_tx.send(LoopProbe::Checked);
            }
            continue;
        }

        let poll_interval = if last_stamp.exists {
            present_interval
        } else {
            absent_interval
        };

        #[cfg(test)]
        if let Some(ref mut hooks) = test_hooks {
            tokio::select! {
                tick = hooks.tick_rx.recv() => {
                    if tick.is_none() {
                        return;
                    }
                    if !check_and_reload_once(&path, &mut last_stamp, &evt_tx).await {
                        return;
                    }
                    let _ = hooks.probe_tx.send(LoopProbe::Checked);
                }
                res = window_visible_rx.changed() => {
                    if res.is_err() {
                        return;
                    }
                }
            }
            continue;
        }

        tokio::select! {
            _ = tokio::time::sleep(poll_interval) => {
                if !check_and_reload_once(&path, &mut last_stamp, &evt_tx).await {
                    return;
                }
            }
            res = window_visible_rx.changed() => {
                if res.is_err() {
                    return;
                }
            }
        }
    }
}

/// Loads any existing external theme synchronously before returning (avoiding a monochrome flash
/// on first paint) and spawns a lightweight background task that hot-reloads live edits while
/// any Ratrix window is visible and pauses completely while all windows are hidden.
pub fn spawn_theme_watcher(
    bg_runtime: &tokio::runtime::Runtime,
    evt_tx: flume::Sender<DesktopEvent>,
    window_visible_rx: tokio::sync::watch::Receiver<bool>,
) -> ThemeWatcherGuard {
    let path = resolve_theme_file_path();
    let initial_stamp = if let Some(ref p) = path {
        match load_theme_from_path_with_stamp(p) {
            LoadOutcome::Loaded { stamp, .. }
            | LoadOutcome::ResetToDefault { stamp, .. }
            | LoadOutcome::Rejected { stamp } => stamp,
            LoadOutcome::TransientError => FileStamp::absent(),
        }
    } else {
        FileStamp::absent()
    };

    let handle = bg_runtime.spawn(async move {
        let Some(path) = path else {
            return;
        };
        watch_theme_loop_inner(
            path,
            initial_stamp,
            evt_tx,
            window_visible_rx,
            THEME_POLL_INTERVAL_PRESENT,
            THEME_POLL_INTERVAL_ABSENT,
            #[cfg(test)]
            None,
        )
        .await;
    });
    ThemeWatcherGuard(handle)
}

#[cfg(test)]
mod tests {
    use ratrix_theme::{palette, resolve_mono};

    use super::*;

    static THEME_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn write_with_future_mtime(path: &Path, contents: &str, offset_secs: u64) {
        use std::io::Write as _;
        let mut file = File::create(path).expect("create temp theme");
        file.write_all(contents.as_bytes())
            .expect("write temp theme");
        file.set_modified(std::time::SystemTime::now() + Duration::from_secs(offset_secs))
            .expect("set future mtime");
    }

    #[test]
    fn visible_hot_reload_same_length_edit_and_removal_revert() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio test runtime");

        rt.block_on(async {
            let _guard = THEME_TEST_LOCK.lock().await;
            reset_runtime_theme();

            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("colors.toml");

            // Missing file leaves locked defaults intact.
            assert!(!load_theme_from_path(&path));
            assert_eq!(resolve_mono(palette::BG_VOID), palette::BG_VOID.as_u32());

            let initial_stamp = FileStamp::absent();
            let (evt_tx, evt_rx) = flume::bounded(8);
            let (visible_tx, visible_rx) = tokio::sync::watch::channel(true);
            let (tick_tx, tick_rx) = tokio::sync::mpsc::unbounded_channel();
            let (probe_tx, mut probe_rx) = tokio::sync::mpsc::unbounded_channel();

            let handle = tokio::spawn(watch_theme_loop_inner(
                path.clone(),
                initial_stamp,
                evt_tx,
                visible_rx,
                THEME_POLL_INTERVAL_PRESENT,
                THEME_POLL_INTERVAL_ABSENT,
                Some(LoopTestHooks { tick_rx, probe_tx }),
            ));

            // 1. Create file -> hot reload applies and emits ThemeReloaded.
            let tmp_a = dir.path().join("colors.tmp.a");
            std::fs::write(
                &tmp_a,
                "[colors]\nsurface = \"#12162b\"\nprimary = \"#677de4\"\n",
            )
            .expect("write theme a");
            std::fs::rename(&tmp_a, &path).expect("rename theme a");
            tick_tx.send(()).expect("tick 1");
            assert_eq!(probe_rx.recv().await, Some(LoopProbe::Checked));
            assert!(matches!(evt_rx.try_recv(), Ok(DesktopEvent::ThemeReloaded)));
            assert_eq!(resolve_mono(palette::BG_VOID), 0x12162B);
            assert_eq!(resolve_mono(palette::PURE_WHITE), 0x677DE4);

            // 2. Identical poll -> no duplicate reload event.
            tick_tx.send(()).expect("tick 2");
            assert_eq!(probe_rx.recv().await, Some(LoopProbe::Checked));
            assert!(evt_rx.try_recv().is_err());

            // 3. Same-length atomic replacement (new inode/ctime + bumped mtime for NTFS) -> detected.
            let tmp_b = dir.path().join("colors.tmp.b");
            write_with_future_mtime(
                &tmp_b,
                "[colors]\nsurface = \"#0f1419\"\nprimary = \"#ffb454\"\n",
                2,
            );
            std::fs::rename(&tmp_b, &path).expect("rename theme b");
            tick_tx.send(()).expect("tick 3");
            assert_eq!(probe_rx.recv().await, Some(LoopProbe::Checked));
            assert!(matches!(evt_rx.try_recv(), Ok(DesktopEvent::ThemeReloaded)));
            assert_eq!(resolve_mono(palette::BG_VOID), 0x0F1419);
            assert_eq!(resolve_mono(palette::PURE_WHITE), 0xFFB454);

            // 4. Delete file -> reverts cleanly to monochrome defaults.
            std::fs::remove_file(&path).expect("remove theme");
            tick_tx.send(()).expect("tick 4");
            assert_eq!(probe_rx.recv().await, Some(LoopProbe::Checked));
            assert!(matches!(evt_rx.try_recv(), Ok(DesktopEvent::ThemeReloaded)));
            assert_eq!(resolve_mono(palette::BG_VOID), palette::BG_VOID.as_u32());
            assert_eq!(
                resolve_mono(palette::PURE_WHITE),
                palette::PURE_WHITE.as_u32()
            );

            drop(visible_tx);
            drop(tick_tx);
            handle.await.expect("watcher task join");
        });
    }

    #[test]
    fn pauses_while_hidden_and_reloads_on_restore() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio test runtime");

        rt.block_on(async {
            let _guard = THEME_TEST_LOCK.lock().await;
            reset_runtime_theme();

            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("colors.toml");
            std::fs::write(
                &path,
                "[colors]\nsurface = \"#111122\"\nprimary = \"#677de4\"\n",
            )
            .expect("write initial theme");
            let LoadOutcome::Loaded {
                stamp: initial_stamp,
                changed: true,
            } = load_theme_from_path_with_stamp(&path)
            else {
                panic!("expected initial load to succeed");
            };

            let (evt_tx, evt_rx) = flume::bounded(8);
            let (visible_tx, visible_rx) = tokio::sync::watch::channel(true);
            let (tick_tx, tick_rx) = tokio::sync::mpsc::unbounded_channel();
            let (probe_tx, mut probe_rx) = tokio::sync::mpsc::unbounded_channel();

            let handle = tokio::spawn(watch_theme_loop_inner(
                path.clone(),
                initial_stamp,
                evt_tx,
                visible_rx,
                THEME_POLL_INTERVAL_PRESENT,
                THEME_POLL_INTERVAL_ABSENT,
                Some(LoopTestHooks { tick_rx, probe_tx }),
            ));

            // Hide all windows and confirm watcher enters paused state deterministically.
            visible_tx.send_replace(false);
            assert_eq!(probe_rx.recv().await, Some(LoopProbe::Paused));

            let tmp = dir.path().join("colors.tmp");
            write_with_future_mtime(
                &tmp,
                "[colors]\nsurface = \"#223344\"\nprimary = \"#ffb454\"\n",
                2,
            );
            std::fs::rename(&tmp, &path).expect("rename updated theme");

            // While paused, no reload happens even if ticks are queued.
            tick_tx.send(()).expect("queued tick");
            tokio::task::yield_now().await;
            assert!(evt_rx.try_recv().is_err());
            assert_eq!(resolve_mono(palette::BG_VOID), 0x111122);

            // Restore visibility; watcher checks immediately without waiting on a timer.
            visible_tx.send_replace(true);
            assert_eq!(probe_rx.recv().await, Some(LoopProbe::Checked));
            assert!(matches!(evt_rx.try_recv(), Ok(DesktopEvent::ThemeReloaded)));
            assert_eq!(resolve_mono(palette::BG_VOID), 0x223344);

            // Dropping the sender exits cleanly.
            drop(visible_tx);
            drop(tick_tx);
            handle.await.expect("watcher task join");
            reset_runtime_theme();
        });
    }

    #[test]
    fn rejects_oversized_file_without_truncating() {
        let _guard = THEME_TEST_LOCK.blocking_lock();
        reset_runtime_theme();

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("colors.toml");

        let mut oversized = String::from("[colors]\nsurface = \"#123456\"\n# ");
        while oversized.len() as u64 <= MAX_THEME_FILE_BYTES {
            oversized.push('a');
        }
        std::fs::write(&path, oversized).expect("write oversized theme");

        assert!(matches!(
            load_theme_from_path_with_stamp(&path),
            LoadOutcome::Rejected { .. }
        ));
        assert_eq!(resolve_mono(palette::BG_VOID), palette::BG_VOID.as_u32());
    }

    #[test]
    fn non_regular_paths_revert_without_hanging() {
        let _guard = THEME_TEST_LOCK.blocking_lock();
        reset_runtime_theme();

        let dir = tempfile::tempdir().expect("tempdir");
        let valid_path = dir.path().join("valid.toml");
        std::fs::write(&valid_path, "[colors]\nsurface = \"#12162b\"\n").expect("write valid");
        assert!(load_theme_from_path(&valid_path));
        assert_eq!(resolve_mono(palette::BG_VOID), 0x12162B);

        // Replacing theme path with a directory reverts to monochrome defaults.
        let dir_path = dir.path().join("theme_dir");
        std::fs::create_dir(&dir_path).expect("mkdir");
        assert!(matches!(
            load_theme_from_path_with_stamp(&dir_path),
            LoadOutcome::ResetToDefault { changed: true, .. }
        ));
        assert_eq!(resolve_mono(palette::BG_VOID), palette::BG_VOID.as_u32());

        #[cfg(target_os = "linux")]
        {
            assert!(load_theme_from_path(&valid_path));
            let fifo_path = dir.path().join("theme.fifo");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo_path)
                .status()
                .expect("run mkfifo");
            assert!(status.success(), "mkfifo failed");
            assert!(matches!(
                load_theme_from_path_with_stamp(&fifo_path),
                LoadOutcome::ResetToDefault { changed: true, .. }
            ));
            assert_eq!(resolve_mono(palette::BG_VOID), palette::BG_VOID.as_u32());
        }
    }

    #[test]
    fn theme_watcher_guard_aborts_on_drop() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio test runtime");
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let handle = rt.spawn(async move {
            let _tx = tx;
            std::future::pending::<()>().await;
        });
        let guard = ThemeWatcherGuard(handle);
        drop(guard);
        let res = rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), rx).await });
        assert!(matches!(res, Ok(Err(_))));
    }
}
