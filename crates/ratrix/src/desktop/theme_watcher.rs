//! Cross-platform live external theme loader & watcher for `colors.toml`.
//!
//! Reads `$RATRIX_THEME_FILE` (when set and non-empty) or `<config_dir>/ratrix/colors.toml`,
//! supporting Material 3 `[colors]` palettes from tools such as Noctalia, Matugen, Luciole,
//! and Wallust as well as direct Ratrix token overrides.
//!
//! Uses adaptive metadata polling with zero OS-specific APIs and zero new crates:
//! - Pauses completely (zero timer wakeups, zero syscalls) while the window is hidden to tray.
//! - Runs `spawn_blocking` only when the file stamp actually changes (zero pinned blocking
//!   pool threads at idle).
//! - Polls every `750ms` when the file exists and every `3000ms` when absent.

use std::{
    fs::File,
    io::Read as _,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use ratrix_theme::{apply_runtime_theme, reset_runtime_theme, ThemeOverridePalette};
use ratrix_ui::DesktopEvent;

const MAX_THEME_FILE_BYTES: u64 = 64 * 1024;
const THEME_POLL_INTERVAL_PRESENT: Duration = Duration::from_millis(750);
const THEME_POLL_INTERVAL_ABSENT: Duration = Duration::from_millis(3000);

/// Resolves the external theme file path (`$RATRIX_THEME_FILE` or `<config_dir>/ratrix/colors.toml`).
pub fn resolve_theme_file_path() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("RATRIX_THEME_FILE") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    dirs::config_dir().map(|dir| dir.join("ratrix").join("colors.toml"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    exists: bool,
    len: u64,
    modified: Option<SystemTime>,
}

fn read_file_stamp(path: &Path) -> FileStamp {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => FileStamp {
            exists: true,
            len: meta.len(),
            modified: meta.modified().ok(),
        },
        _ => FileStamp {
            exists: false,
            len: 0,
            modified: None,
        },
    }
}

/// Loads `colors.toml` from `path` (bounded to 64 KiB) or resets to the locked monochrome default
/// when the file does not exist. Returns `true` if any active runtime color token changed.
pub fn load_theme_from_path(path: &Path) -> bool {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let changed = reset_runtime_theme();
            if changed {
                tracing::info!(path = %path.display(), "External theme file removed; restored default monochrome palette");
            }
            return changed;
        }
        Err(err) => {
            tracing::debug!(path = %path.display(), %err, "Could not open external theme file");
            return false;
        }
    };

    let mut content = String::new();
    if let Err(err) = file
        .by_ref()
        .take(MAX_THEME_FILE_BYTES)
        .read_to_string(&mut content)
    {
        tracing::debug!(path = %path.display(), %err, "Could not read external theme file");
        return false;
    }

    let palette = ThemeOverridePalette::parse_toml(&content);
    let changed = apply_runtime_theme(&palette);
    if changed {
        tracing::info!(path = %path.display(), "Applied external theme palette");
    }
    changed
}

async fn check_and_reload_once(
    path: &Path,
    last_stamp: &mut FileStamp,
    evt_tx: &flume::Sender<DesktopEvent>,
) {
    let current_stamp = read_file_stamp(path);
    if current_stamp == *last_stamp {
        return;
    }
    *last_stamp = current_stamp;
    let path_for_load = path.to_path_buf();
    let changed = tokio::task::spawn_blocking(move || load_theme_from_path(&path_for_load))
        .await
        .unwrap_or(false);
    if changed {
        let _ = evt_tx.try_send(DesktopEvent::ThemeReloaded);
    }
}

async fn watch_theme_loop(
    path: PathBuf,
    initial_stamp: FileStamp,
    evt_tx: flume::Sender<DesktopEvent>,
    mut window_visible_rx: tokio::sync::watch::Receiver<bool>,
    present_interval: Duration,
    absent_interval: Duration,
) {
    let mut last_stamp = initial_stamp;
    let mut was_hidden = !*window_visible_rx.borrow_and_update();

    loop {
        if !*window_visible_rx.borrow_and_update() {
            was_hidden = true;
            if window_visible_rx.changed().await.is_err() {
                return;
            }
            continue;
        }

        if was_hidden {
            was_hidden = false;
            check_and_reload_once(&path, &mut last_stamp, &evt_tx).await;
            continue;
        }

        let poll_interval = if last_stamp.exists {
            present_interval
        } else {
            absent_interval
        };

        tokio::select! {
            _ = tokio::time::sleep(poll_interval) => {
                check_and_reload_once(&path, &mut last_stamp, &evt_tx).await;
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
/// the window is visible and pauses completely while hidden to tray.
pub fn spawn_theme_watcher(
    bg_runtime: &tokio::runtime::Runtime,
    evt_tx: flume::Sender<DesktopEvent>,
    window_visible_rx: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    let path = resolve_theme_file_path();
    let initial_stamp = if let Some(ref p) = path {
        let _ = load_theme_from_path(p);
        read_file_stamp(p)
    } else {
        FileStamp {
            exists: false,
            len: 0,
            modified: None,
        }
    };

    bg_runtime.spawn(async move {
        let Some(path) = path else {
            return;
        };
        watch_theme_loop(
            path,
            initial_stamp,
            evt_tx,
            window_visible_rx,
            THEME_POLL_INTERVAL_PRESENT,
            THEME_POLL_INTERVAL_ABSENT,
        )
        .await;
    })
}

#[cfg(test)]
mod tests {
    use ratrix_theme::{palette, resolve_mono};

    use super::*;

    static THEME_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[test]
    fn load_modify_and_remove_theme_file_updates_runtime_palette() {
        let _guard = THEME_TEST_LOCK.blocking_lock();
        reset_runtime_theme();

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("colors.toml");

        // Missing file leaves locked defaults intact.
        assert!(!load_theme_from_path(&path));
        assert_eq!(resolve_mono(palette::BG_VOID), palette::BG_VOID.as_u32());

        // Writing an external Material 3 palette updates runtime tokens.
        std::fs::write(
            &path,
            "[colors]\nsurface = \"#12162b\"\nprimary = \"#677de4\"\n",
        )
        .expect("write theme");
        assert!(load_theme_from_path(&path));
        assert_eq!(resolve_mono(palette::BG_VOID), 0x12162B);
        assert_eq!(resolve_mono(palette::PURE_WHITE), 0x677DE4);

        // Reloading identical contents reports unchanged.
        assert!(!load_theme_from_path(&path));

        // Updating the file applies the new palette live.
        std::fs::write(
            &path,
            "[colors]\nsurface = \"#0f1419\"\nprimary = \"#ffb454\"\n",
        )
        .expect("update theme");
        assert!(load_theme_from_path(&path));
        assert_eq!(resolve_mono(palette::BG_VOID), 0x0F1419);
        assert_eq!(resolve_mono(palette::PURE_WHITE), 0xFFB454);

        // Deleting the file reverts cleanly back to monochrome defaults.
        std::fs::remove_file(&path).expect("remove theme");
        assert!(load_theme_from_path(&path));
        assert_eq!(resolve_mono(palette::BG_VOID), palette::BG_VOID.as_u32());
        assert_eq!(
            resolve_mono(palette::PURE_WHITE),
            palette::PURE_WHITE.as_u32()
        );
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
            assert!(load_theme_from_path(&path));
            let initial_stamp = read_file_stamp(&path);

            let (evt_tx, evt_rx) = flume::bounded(8);
            let (visible_tx, visible_rx) = tokio::sync::watch::channel(true);
            let handle = tokio::spawn(watch_theme_loop(
                path.clone(),
                initial_stamp,
                evt_tx,
                visible_rx,
                Duration::from_millis(25),
                Duration::from_millis(50),
            ));

            // Hide to tray and modify the file; watcher must stay paused without reloading.
            visible_tx.send_replace(false);
            tokio::time::sleep(Duration::from_millis(40)).await;
            std::fs::write(
                &path,
                "# modified while hidden\n[colors]\nsurface = \"#223344\"\nprimary = \"#ffb454\"\n",
            )
            .expect("write updated theme");
            tokio::time::sleep(Duration::from_millis(120)).await;

            assert!(evt_rx.try_recv().is_err());
            assert_eq!(resolve_mono(palette::BG_VOID), 0x111122);

            // Restore window visibility; watcher must check immediately and emit ThemeReloaded.
            visible_tx.send_replace(true);
            let evt = tokio::time::timeout(Duration::from_secs(2), evt_rx.recv_async())
                .await
                .expect("reload event timeout")
                .expect("reload event");
            assert!(matches!(evt, DesktopEvent::ThemeReloaded));
            assert_eq!(resolve_mono(palette::BG_VOID), 0x223344);

            // Dropping the sender exits the watcher loop cleanly.
            drop(visible_tx);
            tokio::time::timeout(Duration::from_secs(2), handle)
                .await
                .expect("watcher shutdown timeout")
                .expect("watcher task join");

            reset_runtime_theme();
        });
    }
}
