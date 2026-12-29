//! Windows global hotkeys backend powered by Win32 `RegisterHotKey` / `UnregisterHotKey`
//! on a lightweight hidden message-only Win32 thread (`v0.5.0` M3 Slice 3B).
//!
//! - Spawned ONLY while at least one global hotkey is enabled (zero idle threads when disabled).
//! - Blocks inside `GetMessageW` with zero polling (`~0%` idle CPU).
//! - Supports live re-registration via `PostThreadMessageW(tid, WM_APP_RECONFIGURE, ...)` and
//!   conflict reporting when another application owns a chord.
//! - Deterministic `< 200 ms` teardown via `PostThreadMessageW(tid, WM_QUIT, ...)` and complete
//!   `UnregisterHotKey` cleanup on exit.

use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{SystemTime, UNIX_EPOCH},
};

use tokio::sync::oneshot;
use windows::Win32::{
    Foundation::{LPARAM, WPARAM},
    System::Threading::GetCurrentThreadId,
    UI::{
        Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS},
        WindowsAndMessaging::{
            GetMessageW, PeekMessageW, PostThreadMessageW, MSG, PM_NOREMOVE, WM_APP, WM_HOTKEY,
            WM_QUIT,
        },
    },
};

use crate::{
    error::MediaError,
    hotkeys::{
        chord_to_win32_hotkey, GlobalHotkeyBackendStatus, GlobalHotkeyEvent, GlobalHotkeySpec,
        GlobalHotkeysBackend, GlobalHotkeysController, GlobalHotkeysSession,
        GlobalHotkeysStartOutcome, GLOBAL_HOTKEY_EVENT_CHANNEL_CAPACITY,
        GLOBAL_HOTKEY_SHUTDOWN_TIMEOUT,
    },
};

const WM_APP_RECONFIGURE: u32 = WM_APP + 1;

struct PendingWin32Reconfigure {
    specs: Vec<GlobalHotkeySpec>,
    reply: oneshot::Sender<GlobalHotkeyBackendStatus>,
}

/// Windows global hotkeys backend using Win32 `RegisterHotKey` / `UnregisterHotKey`.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsGlobalHotkeys;

struct Win32HotkeysController {
    stop_flag: Arc<AtomicBool>,
    thread_id: Arc<AtomicU32>,
    pending_reconfig: Arc<Mutex<Option<PendingWin32Reconfigure>>>,
    join_handle: Mutex<Option<JoinHandle<()>>>,
}

impl GlobalHotkeysController for Win32HotkeysController {
    #[allow(unsafe_code)]
    fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        let tid = self.thread_id.load(Ordering::Acquire);
        if tid != 0 {
            // SAFETY: `tid` is a live Win32 thread ID whose message queue was materialized via
            // `PeekMessageW` before startup signalled readiness; posting `WM_QUIT` wakes
            // `GetMessageW` cleanly.
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }

    #[allow(unsafe_code)]
    fn reconfigure_async(
        &self,
        specs: Vec<GlobalHotkeySpec>,
    ) -> Pin<
        Box<dyn Future<Output = Result<Option<GlobalHotkeyBackendStatus>, MediaError>> + Send + '_>,
    > {
        Box::pin(async move {
            let tid = self.thread_id.load(Ordering::Acquire);
            if tid == 0 || self.stop_flag.load(Ordering::Acquire) {
                return Ok(None);
            }
            let (tx, rx) = oneshot::channel();
            {
                let mut guard = self
                    .pending_reconfig
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                *guard = Some(PendingWin32Reconfigure { specs, reply: tx });
            }
            // SAFETY: `tid` is a live Win32 thread owning a `GetMessageW` loop.
            let posted = unsafe {
                PostThreadMessageW(tid, WM_APP_RECONFIGURE, WPARAM(0), LPARAM(0)).is_ok()
            };
            if !posted {
                return Ok(None);
            }
            match tokio::time::timeout(GLOBAL_HOTKEY_SHUTDOWN_TIMEOUT, rx).await {
                Ok(Ok(status)) => Ok(Some(status)),
                _ => Ok(None),
            }
        })
    }

    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = Result<(), MediaError>> + Send + '_>> {
        Box::pin(async move {
            self.signal_stop();
            let handle = self
                .join_handle
                .lock()
                .ok()
                .and_then(|mut guard| guard.take());
            if let Some(handle) = handle {
                if tokio::time::timeout(
                    GLOBAL_HOTKEY_SHUTDOWN_TIMEOUT,
                    tokio::task::spawn_blocking(move || {
                        let _ = handle.join();
                    }),
                )
                .await
                .is_err()
                {
                    tracing::warn!("Timed out waiting for Windows global hotkeys thread to exit");
                }
            }
            Ok(())
        })
    }
}

impl GlobalHotkeysBackend for WindowsGlobalHotkeys {
    async fn start(&self, specs: Vec<GlobalHotkeySpec>) -> GlobalHotkeysStartOutcome {
        if specs.is_empty() {
            return GlobalHotkeysStartOutcome::Inactive;
        }

        let (evt_tx, evt_rx) =
            flume::bounded::<GlobalHotkeyEvent>(GLOBAL_HOTKEY_EVENT_CHANNEL_CAPACITY);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let thread_id = Arc::new(AtomicU32::new(0));
        let pending_reconfig: Arc<Mutex<Option<PendingWin32Reconfigure>>> =
            Arc::new(Mutex::new(None));
        let (ready_tx, ready_rx) = oneshot::channel::<Result<GlobalHotkeyBackendStatus, String>>();

        let stop_thread = Arc::clone(&stop_flag);
        let tid_thread = Arc::clone(&thread_id);
        let reconfig_thread = Arc::clone(&pending_reconfig);

        let join_handle = match thread::Builder::new()
            .name("ratrix-win32-hotkeys".to_owned())
            .spawn(move || {
                run_win32_hotkeys_loop(
                    specs,
                    evt_tx,
                    stop_thread,
                    tid_thread,
                    reconfig_thread,
                    ready_tx,
                );
            }) {
            Ok(h) => h,
            Err(err) => {
                return GlobalHotkeysStartOutcome::Unsupported {
                    reason: format!("Failed spawning Win32 global hotkeys thread: {err}"),
                };
            }
        };

        match ready_rx.await {
            Ok(Ok(status)) => GlobalHotkeysStartOutcome::Started(GlobalHotkeysSession::new(
                evt_rx,
                status,
                Box::new(Win32HotkeysController {
                    stop_flag,
                    thread_id,
                    pending_reconfig,
                    join_handle: Mutex::new(Some(join_handle)),
                }),
            )),
            Ok(Err(reason)) => {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = join_handle.join();
                })
                .await;
                GlobalHotkeysStartOutcome::Unsupported { reason }
            }
            Err(_) => {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = join_handle.join();
                })
                .await;
                GlobalHotkeysStartOutcome::Unsupported {
                    reason: "Win32 global hotkeys thread exited unexpectedly during startup."
                        .to_owned(),
                }
            }
        }
    }
}

#[allow(unsafe_code)]
fn run_win32_hotkeys_loop(
    initial_specs: Vec<GlobalHotkeySpec>,
    evt_tx: flume::Sender<GlobalHotkeyEvent>,
    stop_flag: Arc<AtomicBool>,
    thread_id_out: Arc<AtomicU32>,
    pending_reconfig: Arc<Mutex<Option<PendingWin32Reconfigure>>>,
    ready_tx: oneshot::Sender<Result<GlobalHotkeyBackendStatus, String>>,
) {
    // SAFETY: Force-creates this thread's Win32 message queue via `PeekMessageW`, registers
    // thread-scoped hotkeys (`hwnd = None`), pumps `GetMessageW` until `WM_QUIT`, and unregisters
    // every hotkey before returning.
    unsafe {
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);

        let tid = GetCurrentThreadId();
        thread_id_out.store(tid, Ordering::Release);

        let mut registered: HashMap<i32, String> = HashMap::new();
        let initial_status = apply_win32_hotkeys(&initial_specs, &mut registered);
        if ready_tx.send(Ok(initial_status)).is_err() {
            unregister_all_win32_hotkeys(&mut registered);
            return;
        }

        while !stop_flag.load(Ordering::Acquire) {
            let res = GetMessageW(&mut msg, None, 0, 0).0;
            if res <= 0 {
                break;
            }
            if msg.message == WM_HOTKEY {
                let id = msg.wParam.0 as i32;
                if let Some(shortcut_id) = registered.get(&id) {
                    let _ = evt_tx.try_send(GlobalHotkeyEvent::Activated {
                        shortcut_id: shortcut_id.clone(),
                        timestamp_us: now_us(),
                    });
                }
            } else if msg.message == WM_APP_RECONFIGURE {
                let req = pending_reconfig
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take();
                if let Some(req) = req {
                    unregister_all_win32_hotkeys(&mut registered);
                    let status = apply_win32_hotkeys(&req.specs, &mut registered);
                    let _ = req.reply.send(status);
                }
            }
        }

        unregister_all_win32_hotkeys(&mut registered);
    }
}

#[allow(unsafe_code)]
unsafe fn apply_win32_hotkeys(
    specs: &[GlobalHotkeySpec],
    registered: &mut HashMap<i32, String>,
) -> GlobalHotkeyBackendStatus {
    let mut registered_ids = Vec::new();
    let mut conflict_ids = Vec::new();
    let mut conflict_details = Vec::new();
    let mut next_id: i32 = 1;

    for spec in specs {
        let Some(ref chord) = spec.chord else {
            continue;
        };
        let Some(binding) = chord_to_win32_hotkey(chord) else {
            conflict_ids.push(spec.id.clone());
            conflict_details.push(format!("Unsupported Windows virtual key `{}`.", chord.key));
            continue;
        };
        let id = next_id;
        next_id += 1;
        match RegisterHotKey(None, id, HOT_KEY_MODIFIERS(binding.modifiers), binding.vk) {
            Ok(()) => {
                registered.insert(id, spec.id.clone());
                registered_ids.push(spec.id.clone());
            }
            Err(err) => {
                tracing::warn!(%err, id = %spec.id, "Win32 RegisterHotKey conflict/error");
                conflict_ids.push(spec.id.clone());
            }
        }
    }

    if !conflict_ids.is_empty() {
        let detail = if conflict_details.is_empty() {
            "Windows RegisterHotKey failed (shortcut already owned by another app).".to_owned()
        } else {
            conflict_details.join(" ")
        };
        GlobalHotkeyBackendStatus::Conflict {
            backend: "Windows RegisterHotKey".to_owned(),
            conflict_ids,
            registered_ids,
            detail,
        }
    } else if registered_ids.is_empty() {
        GlobalHotkeyBackendStatus::Inactive
    } else {
        GlobalHotkeyBackendStatus::Active {
            backend: "Windows RegisterHotKey".to_owned(),
            registered_ids,
        }
    }
}

#[allow(unsafe_code)]
unsafe fn unregister_all_win32_hotkeys(registered: &mut HashMap<i32, String>) {
    for (id, _) in registered.drain() {
        let _ = UnregisterHotKey(None, id);
    }
}

#[inline]
fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn zero_active_bindings_fast_path_returns_inactive_without_spawning() {
        let outcome = WindowsGlobalHotkeys.start(Vec::new()).await;
        assert!(matches!(outcome, GlobalHotkeysStartOutcome::Inactive));
    }
}
