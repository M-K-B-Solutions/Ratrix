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
mod perf_control;
mod prefs;
mod rtc_host;
mod session_store;
mod updater;

use std::{
    fs::{File, OpenOptions},
    io::Write as _,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use ratrix_core::{
    create_bridge, run_core_actor_with_sinks_call_mod_and_status, AppState, CoreCommand,
    LocalCallModerationUpdate, MatrixSdkBackend, SplitMediaCache,
};
use ratrix_media::{HardwareProbe, PlatformHardwareProbe};
use ratrix_ui::{
    DesktopCommand, NativePopoutHandle, PerfStateSinkFn, RtcViewCommand, ShellLaunchOptions,
};

use ratrix_theme as _;

use crate::{
    desktop::start_desktop_host,
    prefs::{
        apply_pre_probe_startup_gpu_preference, has_existing_install_state, load_rtc_prefs,
        resolve_active_startup_gpu_id, save_rtc_prefs,
    },
    rtc_host::start_rtc_host,
    session_store::{
        canonicalize_store_path, resolve_private_cache_dir, resolve_public_cache_dir,
        resolve_store_dir, InstanceLockError, KeyringMediaKeyProvider, OsKeyringSecretStore,
        SessionBootstrap, StoreInstanceLock,
    },
    updater::{detect_install_method, start_updater_host},
};

/// Top-level startup action resolved from process CLI arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CliAction {
    RunGui,
    PrintVersion(String),
}

const SHUTDOWN_TOTAL_BUDGET: Duration = Duration::from_secs(4);
const SHUTDOWN_PRE_CORE_BUDGET: Duration = Duration::from_secs(3);
const SHUTDOWN_CMD_SEND_TIMEOUT: Duration = Duration::from_millis(250);
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);

/// Background Tokio runtime worker & blocking pool limits.
/// Capping blocking threads at 6 with a 5 s keep-alive prevents SQLite/startup bursts from
/// spawning 16 idle blocking threads (`+15–20 MB` dirty stacks/TLS during active voice calls)
/// while avoiding 2 s thread teardown/respawn churn during periodic SQLite/sync work.
const BG_RUNTIME_WORKER_THREADS: usize = 2;
const BG_RUNTIME_MAX_BLOCKING_THREADS: usize = 6;
const BG_RUNTIME_THREAD_KEEP_ALIVE: Duration = Duration::from_secs(5);

fn send_shutdown_bounded<T>(tx: &flume::Sender<T>, cmd: T, subsystem: &str) {
    match tx.send_timeout(cmd, SHUTDOWN_CMD_SEND_TIMEOUT) {
        Ok(()) => {}
        Err(flume::SendTimeoutError::Timeout(_)) => {
            tracing::warn!(
                subsystem,
                "Timed out sending shutdown command; continuing bounded teardown"
            );
        }
        Err(flume::SendTimeoutError::Disconnected(_)) => {
            tracing::debug!(
                subsystem,
                "Shutdown channel disconnected; continuing bounded teardown"
            );
        }
    }
}

fn finish_shutdown_handle(
    subsystem: &str,
    result: Result<Result<(), tokio::task::JoinError>, tokio::time::error::Elapsed>,
    abort_handle: tokio::task::AbortHandle,
) {
    match result {
        Ok(Ok(())) => {}
        Ok(Err(err)) if err.is_cancelled() => {
            tracing::debug!(subsystem, "Shutdown task was cancelled");
        }
        Ok(Err(err)) => {
            tracing::warn!(
                subsystem,
                error = %err,
                "Background subsystem failed during shutdown"
            );
        }
        Err(_) => {
            tracing::warn!(
                subsystem,
                "Background subsystem shutdown timed out; aborting task"
            );
            abort_handle.abort();
        }
    }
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

const PERF_STATE_FILE_ENV: &str = "RATRIX_PERF_STATE_FILE";

struct PerfStateFileState {
    file: Option<File>,
    warned: bool,
}

fn build_perf_state_sink_from_env() -> Option<PerfStateSinkFn> {
    let raw = std::env::var_os(PERF_STATE_FILE_ENV)?;
    if raw.is_empty() {
        return None;
    }
    build_perf_state_sink_for_path(PathBuf::from(raw))
}

fn build_perf_state_sink_for_path(path: PathBuf) -> Option<PerfStateSinkFn> {
    let file = match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(file) => file,
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                %err,
                "Failed to open {PERF_STATE_FILE_ENV}; disabling perf state telemetry"
            );
            return None;
        }
    };
    let state = Mutex::new(PerfStateFileState {
        file: Some(file),
        warned: false,
    });
    Some(Arc::new(move |snapshot| {
        let mut guard = match state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(file) = guard.file.as_mut() else {
            return;
        };
        let line = snapshot.to_jsonl_line();
        if let Err(err) = file.write_all(line.as_bytes()).and_then(|()| file.flush()) {
            if !guard.warned {
                tracing::warn!(
                    path = %path.display(),
                    %err,
                    "Failed writing {PERF_STATE_FILE_ENV}; disabling further telemetry writes"
                );
                guard.warned = true;
            }
            guard.file = None;
        }
    }))
}

#[cfg(target_os = "linux")]
fn build_linux_active_renderer_provider() -> ratrix_ui::ActiveRendererProviderFn {
    use std::sync::atomic::{AtomicU64, Ordering};

    let last_logged_generation = Arc::new(AtomicU64::new(0));
    Arc::new(move || {
        let snapshot = gpui_platform_linux::active_gpu_adapter_info()?;
        let prev = last_logged_generation.swap(snapshot.generation, Ordering::Relaxed);
        if prev != snapshot.generation {
            let reason = if prev == 0 {
                "startup"
            } else {
                "window_recreate"
            };
            tracing::info!(
                reason,
                generation = snapshot.generation,
                count = snapshot.enumerated_adapters.len(),
                "Enumerated wgpu GPU adapter(s)"
            );
            for adapter in &snapshot.enumerated_adapters {
                tracing::info!(
                    adapter = %adapter.adapter_name,
                    device_type = %adapter.device_type,
                    backend = %adapter.backend,
                    vendor = format_args!("{:#06x}", adapter.vendor),
                    device = format_args!("{:#06x}", adapter.device),
                    driver = %adapter.driver_name,
                    driver_info = %adapter.driver_info,
                    software = adapter.is_software,
                    "wgpu enumerated adapter"
                );
            }
            if snapshot.is_software_fallback {
                tracing::warn!(
                    reason,
                    generation = snapshot.generation,
                    adapter = %snapshot.adapter_name,
                    device_type = %snapshot.device_type,
                    backend = %snapshot.backend,
                    vendor = format_args!("{:#06x}", snapshot.vendor),
                    device = format_args!("{:#06x}", snapshot.device),
                    driver = %snapshot.driver_name,
                    driver_info = %snapshot.driver_info,
                    software_fallback = true,
                    "Selected active GPUI wgpu adapter (CPU software fallback)"
                );
            } else {
                tracing::info!(
                    reason,
                    generation = snapshot.generation,
                    adapter = %snapshot.adapter_name,
                    device_type = %snapshot.device_type,
                    backend = %snapshot.backend,
                    vendor = format_args!("{:#06x}", snapshot.vendor),
                    device = format_args!("{:#06x}", snapshot.device),
                    driver = %snapshot.driver_name,
                    driver_info = %snapshot.driver_info,
                    software_fallback = false,
                    "Selected active GPUI wgpu adapter"
                );
            }
        }
        Some(ratrix_ui::UiActiveRendererInfo {
            adapter_name: snapshot.adapter_name,
            backend: snapshot.backend,
            device_type: snapshot.device_type,
            driver_name: snapshot.driver_name,
            driver_info: snapshot.driver_info,
            is_software_fallback: snapshot.is_software_fallback,
        })
    })
}

fn main() {
    // Cap glibc dynamic malloc arenas before any threads spawn (respects explicit MALLOC_ARENA_MAX).
    #[cfg(target_os = "linux")]
    let _arena_capped = ratrix_media::configure_glibc_arena_limit();

    if let CliAction::PrintVersion(version_line) = resolve_cli_action(std::env::args()) {
        println!("{version_line}");
        return;
    }

    let session_log_paths = ratrix::logging::init_tracing();
    #[cfg(target_os = "linux")]
    tracing::debug!(
        arena_cap_applied = _arena_capped,
        "Configured Linux glibc malloc arena limit"
    );

    // P01 T1-2: on proprietary-NVIDIA-only Linux systems, pin glvnd to the NVIDIA EGL
    // vendor before any thread exists, so GPUI's wgpu GL backend never maps Mesa EGL/libLLVM.
    #[cfg(target_os = "linux")]
    ratrix::startup_env::apply_linux_startup_env_guard();

    let raw_store_dir = resolve_store_dir();
    let _ = std::fs::create_dir_all(&raw_store_dir);
    let store_dir = canonicalize_store_path(&raw_store_dir);

    // Hold an exclusive per-store-directory lock for the full lifetime of `main()` before any
    // keyring probe, SQLite store init, or background worker touches the store.
    let instance_lock = match StoreInstanceLock::acquire(&store_dir) {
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
    let had_existing_install_state = has_existing_install_state(&store_dir);
    let mut rtc_prefs = load_rtc_prefs(&store_dir);
    let perf_harness_active =
        std::env::var_os("RATRIX_PERF_CONTROL_FILE").is_some_and(|v| !v.is_empty());
    let initial_whats_new = match ratrix_ui::resolve_whats_new_for_launch(
        &ratrix_ui::load_embedded_whats_new_manifest(),
        env!("CARGO_PKG_VERSION"),
        rtc_prefs.last_seen_whats_new_version.as_deref(),
        had_existing_install_state,
        ratrix_ui::PlatformTarget::current(),
    ) {
        ratrix_ui::WhatsNewResolution::Show(notes) => {
            if perf_harness_active {
                None
            } else {
                Some(notes)
            }
        }
        ratrix_ui::WhatsNewResolution::SeedOnly(version) => {
            rtc_prefs.last_seen_whats_new_version = Some(version);
            if let Err(err) = save_rtc_prefs(&store_dir, &rtc_prefs) {
                tracing::warn!(%err, "Failed seeding last_seen_whats_new_version preference");
            }
            None
        }
        ratrix_ui::WhatsNewResolution::None => None,
    };
    let applied_linux_dev_id = apply_pre_probe_startup_gpu_preference(&rtc_prefs);
    let hardware_caps = run_hardware_probe_isolated(|| PlatformHardwareProbe.probe());
    let active_startup_gpu_id =
        resolve_active_startup_gpu_id(&rtc_prefs, &hardware_caps, applied_linux_dev_id);

    let bg_runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(BG_RUNTIME_WORKER_THREADS)
        .max_blocking_threads(BG_RUNTIME_MAX_BLOCKING_THREADS)
        .thread_keep_alive(BG_RUNTIME_THREAD_KEEP_ALIVE)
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
    let initial_minimize_to_tray = rtc_prefs.minimize_to_tray_on_close;
    let initial_user_status = rtc_prefs.last_user_status;
    let mut initial_state = AppState::empty_logged_out();
    initial_state.cache = media_cache.settings();
    initial_state.cache_stats = media_cache.stats();
    initial_state.room_drafts = initial_drafts.clone();
    initial_state.system.minimize_to_tray_on_close = initial_minimize_to_tray;
    initial_state.user_status = initial_user_status;

    let (ui_bridge, worker_endpoints) = create_bridge();
    let matrix_backend = Arc::new(MatrixSdkBackend::new());
    matrix_backend.set_initial_user_status(initial_user_status);
    let (draft_watch_tx, draft_watch_rx) = tokio::sync::watch::channel(initial_drafts.clone());
    let (tray_watch_tx, tray_watch_rx) = tokio::sync::watch::channel(initial_minimize_to_tray);
    let (status_watch_tx, status_watch_rx) = tokio::sync::watch::channel(initial_user_status);
    let (call_mod_tx, call_mod_rx) = flume::bounded::<LocalCallModerationUpdate>(128);

    let actor_handle = bg_runtime.spawn(run_core_actor_with_sinks_call_mod_and_status(
        initial_state.clone(),
        Arc::clone(&matrix_backend),
        Arc::clone(&media_cache),
        worker_endpoints,
        Some(draft_watch_tx),
        Some(tray_watch_tx),
        Some(call_mod_tx),
        Some(status_watch_tx),
    ));
    if !initial_drafts.is_empty() {
        ui_bridge.send(CoreCommand::HydrateRoomDrafts {
            drafts: initial_drafts,
        });
    }

    let auto_check_updates = rtc_prefs.auto_check_updates;
    let initial_keybindings = rtc_prefs.keybindings.clone();
    let (ringtone_settings_tx, ringtone_settings_rx) =
        tokio::sync::watch::channel((rtc_prefs.cue_sounds_volume, rtc_prefs.cue_ringtone_enabled));
    let (rtc_bridge, initial_rtc_state, rtc_handle) = start_rtc_host(
        &bg_runtime,
        store_dir.clone(),
        hardware_caps,
        rtc_prefs,
        active_startup_gpu_id,
        Arc::clone(&matrix_backend),
        media_cache,
        draft_watch_rx,
        tray_watch_rx,
        status_watch_rx,
        call_mod_rx,
        ringtone_settings_tx,
    );

    if let Some(restore_cmd) = bootstrap.startup_restore {
        tracing::info!(
            "Found encrypted session envelope + OS keyring passphrase; restoring session"
        );
        ui_bridge.send(restore_cmd);
    }

    let install_method = detect_install_method();
    let (desktop_bridge, foreground_tray_init, desktop_handle) = start_desktop_host(
        &bg_runtime,
        install_method.uses_registered_windows_aumid(),
        ringtone_settings_rx,
    );
    let (initial_update_status, update_bridge, post_exit_update_slot, updater_handle) =
        start_updater_host(&bg_runtime, store_dir, auto_check_updates, install_method);
    let (perf_control_rx, perf_control_handle) =
        match perf_control::start_perf_control_poller_from_env(&bg_runtime) {
            Some((rx, handle)) => (Some(rx), Some(handle)),
            None => (None, None),
        };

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
            window_always_on_top_fn: Some(Arc::new(|handle, enabled| match handle {
                #[cfg(target_os = "linux")]
                NativePopoutHandle::X11 { window_id } => {
                    ratrix_media::set_x11_window_always_on_top(window_id, enabled)
                }
                #[cfg(target_os = "windows")]
                NativePopoutHandle::Win32 { hwnd } => {
                    ratrix_media::set_win32_window_always_on_top(hwnd, enabled)
                }
                #[cfg(not(target_os = "linux"))]
                NativePopoutHandle::X11 { .. } => {
                    Err("X11 always-on-top is unavailable on this OS".to_owned())
                }
                #[cfg(not(target_os = "windows"))]
                NativePopoutHandle::Win32 { .. } => {
                    Err("Win32 always-on-top is unavailable on this OS".to_owned())
                }
            })),
            #[cfg(target_os = "linux")]
            activation_token_sink: Some(Arc::new(|token| {
                gpui_platform_linux::set_pending_activation_token(token);
            })),
            #[cfg(not(target_os = "linux"))]
            activation_token_sink: None,
            #[cfg(target_os = "linux")]
            active_renderer_provider: Some(build_linux_active_renderer_provider()),
            #[cfg(not(target_os = "linux"))]
            active_renderer_provider: None,
            perf_state_sink: build_perf_state_sink_from_env(),
            perf_control_rx,
            initial_whats_new,
            initial_keybindings,
            ..Default::default()
        },
        Some(initial_update_status),
        Some(update_bridge),
    );

    // Bounded, non-dropping shutdown once the foreground GPUI event loop exits:
    // signal the core actor immediately so it cannot stay blocked on a full UI event channel,
    // then drain RTC & desktop hosts FIRST while MatrixSdkBackend is still live so active
    // calls can cancel delayed leaves and clear `m.call.member` state cleanly.
    ui_bridge.request_shutdown();

    let (rtc_cmd_tx, rtc_evt_rx) = (rtc_bridge.cmd_tx, rtc_bridge.evt_rx);
    let (desktop_cmd_tx, desktop_evt_rx) = (desktop_bridge.cmd_tx, desktop_bridge.evt_rx);
    drop(rtc_evt_rx);
    drop(desktop_evt_rx);
    let core_cmd_tx = ui_bridge.into_shutdown_sender();

    send_shutdown_bounded(&rtc_cmd_tx, RtcViewCommand::Shutdown, "ratrix-rtc");
    send_shutdown_bounded(&desktop_cmd_tx, DesktopCommand::Shutdown, "ratrix-desktop");
    drop(rtc_cmd_tx);
    drop(desktop_cmd_tx);

    // Never let a slow background update check (curl) or perf control poller block process exit.
    updater_handle.abort();
    if let Some(handle) = perf_control_handle {
        handle.abort();
    }

    let shutdown_start = std::time::Instant::now();
    let pre_core_deadline = shutdown_start + SHUTDOWN_PRE_CORE_BUDGET;
    let overall_deadline = shutdown_start + SHUTDOWN_TOTAL_BUDGET;

    let rtc_abort = rtc_handle.abort_handle();
    let desktop_abort = desktop_handle.abort_handle();
    let updater_abort = updater_handle.abort_handle();
    let pre_core_remaining = pre_core_deadline.saturating_duration_since(std::time::Instant::now());
    let (rtc_res, desktop_res, updater_res) = bg_runtime.block_on(async {
        tokio::join!(
            tokio::time::timeout(pre_core_remaining, rtc_handle),
            tokio::time::timeout(pre_core_remaining, desktop_handle),
            tokio::time::timeout(pre_core_remaining, updater_handle),
        )
    });
    finish_shutdown_handle("ratrix-rtc", rtc_res, rtc_abort);
    finish_shutdown_handle("ratrix-desktop", desktop_res, desktop_abort);
    finish_shutdown_handle("ratrix-updater", updater_res, updater_abort);

    // Drain core actor (wipes RamOnly private cache, stops Sliding Sync, and flushes
    // SQLite cleanly before the Tokio runtime drops).
    send_shutdown_bounded(&core_cmd_tx, CoreCommand::Shutdown, "ratrix-core");
    drop(core_cmd_tx);
    let actor_abort = actor_handle.abort_handle();
    let core_remaining = overall_deadline.saturating_duration_since(std::time::Instant::now());
    let actor_res =
        bg_runtime.block_on(async { tokio::time::timeout(core_remaining, actor_handle).await });
    finish_shutdown_handle("ratrix-core", actor_res, actor_abort);

    // Drop remaining backend handles, then shut down Tokio with a bounded grace period so any
    // lingering spawn_blocking thread cannot stall process exit.
    drop(matrix_backend);
    bg_runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);

    // Release the per-store instance lock strictly BEFORE spawning the updated AppImage or
    // Windows silent installer, so the relaunched process never hits StoreInstanceLock contention.
    drop(instance_lock);

    if let Some(action) = post_exit_update_slot
        .lock()
        .ok()
        .and_then(|mut slot| slot.take())
    {
        updater::execute_post_exit_action(action);
    }
}

/// Pure `.rc` renderer shared with `build.rs`, compiled here only so its unit tests run.
#[cfg(test)]
#[path = "../build_support/windows_resource.rs"]
mod windows_resource;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bg_runtime_blocking_pool_constants_are_capped() {
        assert_eq!(BG_RUNTIME_MAX_BLOCKING_THREADS, 6);
        assert_eq!(BG_RUNTIME_THREAD_KEEP_ALIVE, Duration::from_secs(5));
    }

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

    #[test]
    fn send_shutdown_bounded_handles_ok_timeout_and_disconnected_without_tokio_reactor() {
        // Must execute synchronously without any ambient Tokio runtime (regression guard for
        // the v0.4.1 panic-on-exit when shutdown deadlines used tokio::time::Instant).
        let start = std::time::Instant::now();
        let deadline = start + SHUTDOWN_PRE_CORE_BUDGET;
        assert!(deadline.saturating_duration_since(start) <= SHUTDOWN_PRE_CORE_BUDGET);

        // 1. Open channel delivers immediately.
        let (tx, rx) = flume::bounded(1);
        send_shutdown_bounded(&tx, 42_u8, "test-ok");
        assert_eq!(rx.recv_timeout(Duration::from_millis(50)), Ok(42_u8));

        // 2. Full channel times out cleanly without blocking indefinitely.
        tx.send(1_u8).expect("fill bounded channel");
        let send_start = std::time::Instant::now();
        send_shutdown_bounded(&tx, 2_u8, "test-timeout");
        assert!(send_start.elapsed() < Duration::from_secs(2));
        assert_eq!(rx.recv_timeout(Duration::from_millis(50)), Ok(1_u8));

        // 3. Disconnected channel returns immediately without panicking.
        drop(rx);
        send_shutdown_bounded(&tx, 3_u8, "test-disconnected");
    }

    #[test]
    fn perf_state_sink_appends_valid_jsonl_and_ignores_unwritable_path() {
        use std::borrow::Cow;

        use ratrix_ui::{PerfStateSnapshot, PERF_STATE_SCHEMA_V};

        let unique = format!(
            "ratrix-perf-state-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let file_path = dir.join("state.jsonl");

        let sink = build_perf_state_sink_for_path(file_path.clone()).expect("open writable sink");
        let first = PerfStateSnapshot {
            schema_v: PERF_STATE_SCHEMA_V,
            ts_ms: 1000,
            pid: 99,
            auth: Cow::Borrowed("logged_out"),
            sync: Cow::Borrowed("offline"),
            call: Cow::Borrowed("idle"),
            active_room_encrypted: false,
            local_share_active: false,
            local_share_res: None,
            local_share_fps: None,
            remote_video_published_count: 0,
            remote_video_subscribed_count: 0,
            remote_video_attached_count: 0,
            remote_audio_published_count: 0,
            remote_audio_subscribed_count: 0,
            fullscreen: false,
            popout_active: false,
            in_tray: false,
            shutting_down: false,
        };
        let mut second = first.clone();
        second.ts_ms = 2000;
        second.auth = Cow::Borrowed("logged_in");
        second.sync = Cow::Borrowed("syncing");
        second.in_tray = true;

        sink(&first);
        sink(&second);

        let contents = std::fs::read_to_string(&file_path).expect("read state jsonl");
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("\"auth\":\"logged_out\""));
        assert!(lines[0].contains("\"in_tray\":false"));
        assert!(lines[1].contains("\"auth\":\"logged_in\""));
        assert!(lines[1].contains("\"sync\":\"syncing\""));
        assert!(lines[1].contains("\"in_tray\":true"));

        // Passing a directory path fails cleanly without panicking.
        assert!(build_perf_state_sink_for_path(dir.clone()).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
