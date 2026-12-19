//! Composition root for the `ratrix` native desktop binary.
//!
//! Enforces the Tokio / GPUI concurrency boundary:
//! - Resolves & applies startup UI GPU preferences (`GPUI_DEVICE_ID` on Linux via `/sys/class/drm`,
//!   `UserGpuPreferences` on Windows) strictly single-threaded BEFORE probing Vulkan/DXGI or
//!   spawning the background Tokio runtime.
//! - Spawns a dedicated background multi-threaded Tokio runtime hosting `ratrix-core`
//!   (`MatrixSdkBackend` + `run_core_actor`), `ratrix-rtc` (`run_rtc_actor` via `rtc_host`),
//!   and `desktop` tray/notification tasks.
//! - Runs `ratrix-ui` (`gpui`) exclusively on the foreground main thread,
//!   communicating over bounded `flume` channels.
//!
//! Release Windows builds link with the GUI subsystem so launching Ratrix never opens a console
//! window. `--version` still prints to redirected stdout (pipes, `| Out-String`, `> file`), but an
//! interactive console that does not redirect gets no output, since the process has no console.
#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
compile_error!("Ratrix targets Linux and Windows desktop platforms only.");

mod desktop;
mod prefs;
mod rtc_host;
mod session_store;
mod updater;

use std::sync::Arc;

use ratrix_core::{
    create_bridge, run_core_actor_with_cache_and_draft_sink, AppState, CoreCommand,
    MatrixSdkBackend, SplitMediaCache,
};
use ratrix_media::{HardwareProbe, PlatformHardwareProbe};
use ratrix_ui::{DesktopCommand, RtcViewCommand, ShellLaunchOptions};

use ratrix_theme as _;

use crate::{
    desktop::start_desktop_host,
    prefs::{
        apply_pre_probe_startup_gpu_preference, load_rtc_prefs, resolve_active_startup_gpu_id,
    },
    rtc_host::start_rtc_host,
    session_store::{
        canonicalize_store_path, resolve_private_cache_dir, resolve_public_cache_dir,
        resolve_store_dir, InstanceLockError, KeyringMediaKeyProvider, OsKeyringSecretStore,
        SessionBootstrap, StoreInstanceLock,
    },
    updater::start_updater_host,
};

/// Top-level startup action resolved from process CLI arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CliAction {
    RunGui,
    PrintVersion(String),
}

fn format_version_banner() -> String {
    format!("ratrix {}", env!("CARGO_PKG_VERSION"))
}

/// Resolves early-exit CLI flags before tracing, hardware probing, Tokio, or GPUI initialize.
fn resolve_cli_action<I, S>(args: I) -> CliAction
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    for arg in args.into_iter().skip(1) {
        match arg.as_ref() {
            "--version" | "-V" => return CliAction::PrintVersion(format_version_banner()),
            "--" => break,
            _ => {}
        }
    }
    CliAction::RunGui
}

/// Runs `probe_fn` to completion on a short-lived `ratrix-hw-probe` thread and returns its result.
///
/// COM apartment state is per-thread, so MTA initialization done by the Windows probe stays off
/// the calling thread. A panic inside `probe_fn` is re-raised on the calling thread.
fn run_hardware_probe_isolated<F, T>(probe_fn: F) -> T
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let worker = std::thread::Builder::new()
        .name("ratrix-hw-probe".into())
        .spawn(probe_fn)
        .expect("failed to spawn ratrix-hw-probe thread");
    worker
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

fn main() {
    if let CliAction::PrintVersion(version_line) = resolve_cli_action(std::env::args()) {
        println!("{version_line}");
        return;
    }

    let session_log_paths = ratrix::logging::init_tracing();

    // P01 T1-2: on proprietary-NVIDIA-only Linux systems, pin glvnd to the NVIDIA EGL
    // vendor before any thread exists, so GPUI's wgpu GL backend never maps Mesa EGL/libLLVM.
    #[cfg(target_os = "linux")]
    ratrix::startup_env::apply_linux_startup_env_guard();

    let raw_store_dir = resolve_store_dir();
    let _ = std::fs::create_dir_all(&raw_store_dir);
    let store_dir = canonicalize_store_path(&raw_store_dir);

    // Hold an exclusive per-store-directory lock for the full lifetime of `main()` before any
    // keyring probe, SQLite store init, or background worker touches the store.
    let _instance_lock = match StoreInstanceLock::acquire(&store_dir) {
        Ok(lock) => lock,
        Err(err @ InstanceLockError::AlreadyRunning) => {
            tracing::error!(%err, store_dir = %store_dir.display(), "Store directory is already in use");
            eprintln!("ratrix: {err}: {}", store_dir.display());
            std::process::exit(1);
        }
        Err(err) => {
            tracing::error!(%err, store_dir = %store_dir.display(), "Failed to acquire store instance lock");
            eprintln!("ratrix: {err}");
            std::process::exit(1);
        }
    };

    // Guard 3: Validate and apply persisted startup UI GPU preference strictly single-threaded,
    // BEFORE any thread is spawned and before PlatformHardwareProbe::probe() loads Vulkan/DXGI.
    // The probe itself then runs on a short-lived worker thread that is joined before
    // `bg_runtime` and GPUI start: on Windows it initializes COM as MTA, which on the main thread
    // would make GPUI's `OleInitialize` (STA) fail with RPC_E_CHANGED_MODE (0x80010106).
    let rtc_prefs = load_rtc_prefs(&store_dir);
    let applied_linux_dev_id = apply_pre_probe_startup_gpu_preference(&rtc_prefs);
    let hardware_caps = run_hardware_probe_isolated(|| PlatformHardwareProbe.probe());
    let active_startup_gpu_id =
        resolve_active_startup_gpu_id(&rtc_prefs, &hardware_caps, applied_linux_dev_id);

    let bg_runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(16)
        .thread_keep_alive(std::time::Duration::from_secs(5))
        .thread_name("ratrix-tokio-bg")
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            tracing::error!(%err, "Failed to build background Tokio runtime");
            eprintln!("ratrix: failed to build background Tokio runtime: {err}");
            std::process::exit(1);
        }
    };

    let secret_store = Arc::new(OsKeyringSecretStore);
    // Probe the OS keyring ONCE on the main thread and reuse the result for media cache init.
    let bootstrap = SessionBootstrap::prepare(store_dir.clone(), secret_store.clone());
    let cache_prefs_path = store_dir.join("cache_prefs.json");
    let media_probe_hint = bootstrap.startup_media_probe_hint(&cache_prefs_path);
    let public_cache_dir = resolve_public_cache_dir(&store_dir);
    let private_cache_dir = resolve_private_cache_dir(&store_dir);
    let media_key_provider = Arc::new(KeyringMediaKeyProvider::new_with_startup_probe(
        secret_store.clone(),
        &store_dir,
        media_probe_hint,
    ));
    let media_cache = SplitMediaCache::open(
        public_cache_dir,
        private_cache_dir,
        Some(cache_prefs_path),
        media_key_provider,
    );

    let initial_drafts = rtc_prefs.room_drafts.clone();
    let mut initial_state = AppState::empty_logged_out();
    initial_state.cache = media_cache.settings();
    initial_state.cache_stats = media_cache.stats();
    initial_state.room_drafts = initial_drafts.clone();

    let (ui_bridge, worker_endpoints) = create_bridge();
    let matrix_backend = Arc::new(MatrixSdkBackend::new());
    let (draft_watch_tx, draft_watch_rx) = tokio::sync::watch::channel(initial_drafts.clone());

    let actor_handle = bg_runtime.spawn(run_core_actor_with_cache_and_draft_sink(
        initial_state.clone(),
        Arc::clone(&matrix_backend),
        Arc::clone(&media_cache),
        worker_endpoints,
        Some(draft_watch_tx),
    ));
    if !initial_drafts.is_empty() {
        ui_bridge.send(CoreCommand::HydrateRoomDrafts {
            drafts: initial_drafts,
        });
    }

    let auto_check_updates = rtc_prefs.auto_check_updates;
    let (rtc_bridge, initial_rtc_state, rtc_handle) = start_rtc_host(
        &bg_runtime,
        store_dir.clone(),
        hardware_caps,
        rtc_prefs,
        active_startup_gpu_id,
        Arc::clone(&matrix_backend),
        media_cache,
        draft_watch_rx,
    );

    if let Some(restore_cmd) = bootstrap.startup_restore {
        tracing::info!(
            "Found encrypted session envelope + OS keyring passphrase; restoring session"
        );
        ui_bridge.send(restore_cmd);
    }

    let (desktop_bridge, foreground_tray_init, desktop_handle) = start_desktop_host(&bg_runtime);
    let (initial_update_status, update_bridge, updater_handle) =
        start_updater_host(&bg_runtime, store_dir, auto_check_updates);

    tracing::info!("Launching foreground GPUI shell (Layout A default)");
    ratrix_ui::shell::run_app_with_updater(
        initial_state,
        ui_bridge.clone(),
        desktop_bridge.clone(),
        rtc_bridge.clone(),
        initial_rtc_state,
        bootstrap.ui_info,
        foreground_tray_init,
        ShellLaunchOptions {
            diagnostic_log_path: session_log_paths.map(|p| p.session_log_file),
            ..Default::default()
        },
        Some(initial_update_status),
        Some(update_bridge),
    );

    // Ordered clean shutdown once the foreground GPUI event loop exits:
    // 1. Drain RTC & desktop hosts FIRST while MatrixSdkBackend is still live so active
    //    calls can cancel delayed leaves and clear `m.call.member` state cleanly.
    rtc_bridge.send(RtcViewCommand::Shutdown);
    desktop_bridge.send(DesktopCommand::Shutdown);
    let _ = bg_runtime.block_on(rtc_handle);
    let _ = bg_runtime.block_on(desktop_handle);
    let _ = bg_runtime.block_on(updater_handle);

    // 2. Drain core actor (wipes RamOnly private cache, stops Sliding Sync, and flushes
    //    SQLite cleanly before the Tokio runtime drops).
    ui_bridge.send(CoreCommand::Shutdown);
    let _ = bg_runtime.block_on(actor_handle);

    // 3. Drop remaining bridges & backend handles, then shut down Tokio with a bounded grace period.
    drop(ui_bridge);
    drop(rtc_bridge);
    drop(desktop_bridge);
    drop(matrix_backend);
    bg_runtime.shutdown_timeout(std::time::Duration::from_secs(5));
}

/// Pure `.rc` renderer shared with `build.rs`, compiled here only so its unit tests run.
#[cfg(test)]
#[path = "../build_support/windows_resource.rs"]
mod windows_resource;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_version_flags_return_print_version_without_launching_gui() {
        let expected = format!("ratrix {}", env!("CARGO_PKG_VERSION"));
        assert_eq!(
            resolve_cli_action(["ratrix", "--version"]),
            CliAction::PrintVersion(expected.clone())
        );
        assert_eq!(
            resolve_cli_action(["ratrix", "-V"]),
            CliAction::PrintVersion(expected)
        );
    }

    #[test]
    fn hardware_probe_runs_on_a_different_thread_and_returns_its_result() {
        let caller = std::thread::current().id();
        let (probe_thread, result) = run_hardware_probe_isolated(|| {
            (std::thread::current().id(), "probe-result".to_owned())
        });
        assert_ne!(probe_thread, caller);
        assert_eq!(result, "probe-result");
    }

    #[test]
    fn cli_normal_or_empty_args_return_run_gui() {
        assert_eq!(resolve_cli_action(Vec::<&str>::new()), CliAction::RunGui);
        assert_eq!(resolve_cli_action(["ratrix"]), CliAction::RunGui);
        assert_eq!(
            resolve_cli_action(["ratrix", "--", "--version"]),
            CliAction::RunGui
        );
    }
}
