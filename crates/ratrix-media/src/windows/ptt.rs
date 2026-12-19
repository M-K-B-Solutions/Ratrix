//! Windows global Push-to-Talk via Win32 Raw Input (`RIDEV_INPUTSINK`) on a dedicated
//! `HWND_MESSAGE` thread.
//!
//! Delivers asynchronous global key-down and key-up transitions without consuming keys from
//! foreground games (`RegisterHotKey`) or installing a synchronous `WH_KEYBOARD_LL` hook.

use std::{
    ffi::c_void,
    future::Future,
    mem::size_of,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use windows::{
    core::w,
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
        UI::{
            Input::{
                GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE,
                RAWINPUTHEADER, RIDEV_INPUTSINK, RID_INPUT, RIM_TYPEKEYBOARD,
            },
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
                PostQuitMessage, PostThreadMessageW, RegisterClassExW, TranslateMessage,
                HWND_MESSAGE, MSG, RI_KEY_BREAK, WM_INPUT, WM_QUIT, WNDCLASSEXW,
            },
        },
    },
};

use crate::{
    error::MediaError,
    traits::{GlobalPttBackend, GlobalPttSession, PttEvent, PttShortcutSpec, SessionController},
};

const PTT_EVENT_CHANNEL_CAPACITY: usize = 64;
const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
const HID_USAGE_GENERIC_KEYBOARD: u16 = 0x06;

/// Windows global Push-to-Talk backend powered by Win32 Raw Input (`RIDEV_INPUTSINK`).
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsGlobalPtt;

struct RawInputPttController {
    stop_flag: Arc<AtomicBool>,
    thread_id: Arc<AtomicU32>,
    join_handle: Mutex<Option<JoinHandle<()>>>,
}

impl SessionController for RawInputPttController {
    #[allow(unsafe_code)]
    fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        let tid = self.thread_id.load(Ordering::Acquire);
        if tid != 0 {
            // SAFETY: `tid` is a live Win32 thread ID owning a `GetMessageW` loop; posting `WM_QUIT`
            // wakes `GetMessageW` non-blockingly so the thread exits cleanly.
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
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
                match tokio::time::timeout(
                    Duration::from_millis(1_000),
                    tokio::task::spawn_blocking(move || {
                        let _ = handle.join();
                    }),
                )
                .await
                {
                    Ok(_) => {}
                    Err(_) => {
                        tracing::warn!(
                            "Timed out waiting for Windows raw-input PTT thread to exit"
                        );
                    }
                }
            }
            Ok(())
        })
    }
}

impl GlobalPttBackend for WindowsGlobalPtt {
    async fn start(&self, shortcut: PttShortcutSpec) -> Result<GlobalPttSession, MediaError> {
        let trigger_label = shortcut
            .preferred_trigger
            .clone()
            .unwrap_or_else(|| "F13".to_owned());
        let target_vkey = parse_windows_vkey(&trigger_label).ok_or_else(|| {
            MediaError::Backend(format!(
                "unsupported Windows Push-to-Talk key trigger `{trigger_label}`"
            ))
        })?;

        let (evt_tx, evt_rx) = flume::bounded::<PttEvent>(PTT_EVENT_CHANNEL_CAPACITY);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let thread_id = Arc::new(AtomicU32::new(0));
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<(), String>>();

        let stop_thread = Arc::clone(&stop_flag);
        let tid_thread = Arc::clone(&thread_id);
        let shortcut_id = shortcut.id;

        let join_handle = thread::Builder::new()
            .name("ratrix-win32-ptt".to_owned())
            .spawn(move || {
                run_raw_input_loop(
                    target_vkey,
                    shortcut_id,
                    evt_tx,
                    stop_thread,
                    tid_thread,
                    ready_tx,
                );
            })
            .map_err(|err| {
                MediaError::Backend(format!("failed to spawn Win32 Raw Input PTT thread: {err}"))
            })?;

        match ready_rx.await {
            Ok(Ok(())) => {}
            Ok(Err(reason)) => {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = join_handle.join();
                })
                .await;
                return Err(MediaError::Backend(reason));
            }
            Err(_) => {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = join_handle.join();
                })
                .await;
                return Err(MediaError::Backend(
                    "Win32 Raw Input PTT thread exited during startup".to_owned(),
                ));
            }
        }

        Ok(GlobalPttSession::new(
            evt_rx,
            Some(trigger_label),
            Box::new(RawInputPttController {
                stop_flag,
                thread_id,
                join_handle: Mutex::new(Some(join_handle)),
            }),
        ))
    }
}

struct PttWindowState {
    target_vkey: u16,
    shortcut_id: String,
    evt_tx: flume::Sender<PttEvent>,
    pressed: bool,
    stop_flag: Arc<AtomicBool>,
}

#[allow(unsafe_code)]
fn run_raw_input_loop(
    target_vkey: u16,
    shortcut_id: String,
    evt_tx: flume::Sender<PttEvent>,
    stop_flag: Arc<AtomicBool>,
    thread_id_out: Arc<AtomicU32>,
    ready_tx: tokio::sync::oneshot::Sender<Result<(), String>>,
) {
    // SAFETY: Creates a thread-local `HWND_MESSAGE` window, registers `RIDEV_INPUTSINK` keyboard
    // raw input for it, pumps `GetMessageW`, and destroys the window before freeing `Box<PttWindowState>`.
    unsafe {
        let tid = GetCurrentThreadId();
        thread_id_out.store(tid, Ordering::Release);

        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let class_name = w!("RatrixRawInputPttWindow");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(ptt_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);

        let mut boxed_state = Box::new(PttWindowState {
            target_vkey,
            shortcut_id,
            evt_tx,
            pressed: false,
            stop_flag: Arc::clone(&stop_flag),
        });
        let state_ptr: *mut PttWindowState = &mut *boxed_state;

        let hwnd = match CreateWindowExW(
            Default::default(),
            class_name,
            w!("RatrixPttSink"),
            Default::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance.into()),
            Some(state_ptr.cast::<c_void>()),
        ) {
            Ok(h) => h,
            Err(err) => {
                let _ = ready_tx.send(Err(format!("CreateWindowExW(HWND_MESSAGE) failed: {err}")));
                return;
            }
        };

        // Store state pointer in GWLP_USERDATA via SetWindowLongPtrW? No: pass directly via
        // thread-local or SetWindowLongPtrW. Keeping it in `PTT_STATE` TLS avoids SetWindowLongPtrW
        // feature variance across 32/64-bit targets.
        PTT_TLS.with(|cell| {
            *cell.borrow_mut() = Some(state_ptr);
        });

        let rid = RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_GENERIC,
            usUsage: HID_USAGE_GENERIC_KEYBOARD,
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        };
        if let Err(err) = RegisterRawInputDevices(&[rid], size_of::<RAWINPUTDEVICE>() as u32) {
            PTT_TLS.with(|cell| {
                *cell.borrow_mut() = None;
            });
            let _ = DestroyWindow(hwnd);
            let _ = ready_tx.send(Err(format!("RegisterRawInputDevices failed: {err}")));
            return;
        }

        let _ = ready_tx.send(Ok(()));

        let mut msg = MSG::default();
        while !stop_flag.load(Ordering::Acquire) {
            let res = GetMessageW(&mut msg, None, 0, 0).0;
            if res <= 0 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        PTT_TLS.with(|cell| {
            *cell.borrow_mut() = None;
        });
        let _ = DestroyWindow(hwnd);
        drop(boxed_state);
    }
}

thread_local! {
    static PTT_TLS: std::cell::RefCell<Option<*mut PttWindowState>> =
        const { std::cell::RefCell::new(None) };
}

#[allow(unsafe_code)]
unsafe extern "system" fn ptt_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_INPUT {
        PTT_TLS.with(|cell| {
            if let Some(ptr) = *cell.borrow() {
                // SAFETY: `ptr` points to the live `Box<PttWindowState>` owned by `run_raw_input_loop`
                // on this exact thread until `DestroyWindow` completes.
                let state = &mut *ptr;
                if state.stop_flag.load(Ordering::Acquire) {
                    PostQuitMessage(0);
                    return;
                }
                let mut raw = RAWINPUT::default();
                let mut size = size_of::<RAWINPUT>() as u32;
                let written = GetRawInputData(
                    HRAWINPUT(lparam.0 as *mut c_void),
                    RID_INPUT,
                    Some((&mut raw as *mut RAWINPUT).cast::<c_void>()),
                    &mut size,
                    size_of::<RAWINPUTHEADER>() as u32,
                );
                if written != u32::MAX && raw.header.dwType == RIM_TYPEKEYBOARD.0 {
                    let kb = raw.data.keyboard;
                    if kb.VKey == state.target_vkey {
                        let is_break = (u32::from(kb.Flags) & RI_KEY_BREAK) != 0;
                        if is_break && state.pressed {
                            state.pressed = false;
                            let _ = state.evt_tx.try_send(PttEvent::Released {
                                shortcut_id: state.shortcut_id.clone(),
                                timestamp_us: now_us(),
                            });
                        } else if !is_break && !state.pressed {
                            state.pressed = true;
                            let _ = state.evt_tx.try_send(PttEvent::Pressed {
                                shortcut_id: state.shortcut_id.clone(),
                                timestamp_us: now_us(),
                            });
                        }
                    }
                }
            }
        });
        return LRESULT(0);
    }

    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn parse_windows_vkey(trigger: &str) -> Option<u16> {
    let token = trigger.rsplit('+').next().unwrap_or(trigger).trim();
    let upper = token.to_ascii_uppercase();
    if upper.len() == 1 {
        let ch = upper.as_bytes()[0];
        if ch.is_ascii_alphanumeric() {
            return Some(u16::from(ch));
        }
    }
    match upper.as_str() {
        "F1" => Some(0x70),
        "F2" => Some(0x71),
        "F3" => Some(0x72),
        "F4" => Some(0x73),
        "F5" => Some(0x74),
        "F6" => Some(0x75),
        "F7" => Some(0x76),
        "F8" => Some(0x77),
        "F9" => Some(0x78),
        "F10" => Some(0x79),
        "F11" => Some(0x7A),
        "F12" => Some(0x7B),
        "F13" => Some(0x7C),
        "F14" => Some(0x7D),
        "F15" => Some(0x7E),
        "F16" => Some(0x7F),
        "CAPSLOCK" | "CAPS" => Some(0x14),
        "SPACE" => Some(0x20),
        "INSERT" => Some(0x2D),
        "PAUSE" => Some(0x13),
        "SCROLLLOCK" => Some(0x91),
        "CONTROL" | "CTRL" => Some(0x11),
        "SHIFT" => Some(0x10),
        "ALT" | "MENU" => Some(0x12),
        _ => None,
    }
}

#[inline]
fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}
