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
use tracing_subscriber::EnvFilter;

use ratrix_theme as _;

use crate::{
    desktop::start_desktop_host,
    prefs::{
        apply_pre_probe_startup_gpu_preference, load_rtc_prefs, resolve_active_startup_gpu_id,
    },
    rtc_host::start_rtc_host,
    session_store::{
        canonicalize_store_path, resolve_private_cache_dir, resolve_public_cache_dir,
        resolve_store_dir, KeyringMediaKeyProvider, OsKeyringSecretStore, SessionBootstrap,
    },
    updater::start_updater_host,
};

fn main() {
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new(
            "ratrix=info,ratrix_core=info,ratrix_rtc=info,ratrix_media=info,ratrix_ui=info",
        )
    });

    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(true)
        .init();

    let raw_store_dir = resolve_store_dir();
    let _ = std::fs::create_dir_all(&raw_store_dir);
    let store_dir = canonicalize_store_path(&raw_store_dir);

    // Guard 3: Validate and apply persisted startup UI GPU preference strictly single-threaded
    // BEFORE PlatformHardwareProbe::probe() loads Vulkan or spawns any background threads.
    let rtc_prefs = load_rtc_prefs(&store_dir);
    let applied_linux_dev_id = apply_pre_probe_startup_gpu_preference(&rtc_prefs);
    let hardware_caps = PlatformHardwareProbe.probe();
    let active_startup_gpu_id =
        resolve_active_startup_gpu_id(&rtc_prefs, &hardware_caps, applied_linux_dev_id);

    let bg_runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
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
        ShellLaunchOptions::default(),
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
