#![forbid(unsafe_code)]

//! Linux global hotkeys backend (`v0.5.0` M3 Slice 3B):
//! - **Wayland:** single shared `org.freedesktop.portal.GlobalShortcuts` session (`ashpd` 0.14)
//!   registering all enabled call/media actions (`ratrix-toggle-mute`, `ratrix-toggle-deafen`,
//!   `ratrix-disconnect-call`, `ratrix-toggle-screenshare`, `ratrix-ptt`), purely signal-driven
//!   (`Activated` / `Deactivated` / `ShortcutsChanged`) with zero polling.
//! - **X11:** pure-safe `XGrabKey` via `x11rb` 0.13.2 across all 4 `NumLock`/`CapsLock` masks
//!   (`0`, `Mod2`, `Lock`, `Mod2|Lock`), `BadAccess` conflict detection, live reconfigure & clean
//!   ungrab shutdown via private `ClientMessage` wakeup window (zero polling).
//! - **Zero idle overhead:** empty `specs` returns [`GlobalHotkeysStartOutcome::Inactive`]
//!   immediately without opening D-Bus, X11, or spawning any thread/task.

use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as StdMutex,
    },
    thread::{self, JoinHandle},
    time::{SystemTime, UNIX_EPOCH},
};

use ashpd::desktop::{
    global_shortcuts::{GlobalShortcuts, NewShortcut},
    ResponseError, Session,
};
use futures_util::StreamExt;
use tokio::sync::{oneshot, Mutex as AsyncMutex};
use x11rb::{
    connection::Connection,
    errors::ReplyError,
    protocol::{
        xproto::{self, ConnectionExt as _, GrabMode, Keycode, ModMask, Window, WindowClass},
        ErrorKind, Event,
    },
    rust_connection::RustConnection,
};

use crate::{
    error::MediaError,
    hotkeys::{
        chord_to_x11_binding, chord_to_xdg_trigger, GlobalHotkeyBackendStatus, GlobalHotkeyEvent,
        GlobalHotkeySpec, GlobalHotkeysBackend, GlobalHotkeysController, GlobalHotkeysSession,
        GlobalHotkeysStartOutcome, GLOBAL_HOTKEY_EVENT_CHANNEL_CAPACITY,
        GLOBAL_HOTKEY_SHUTDOWN_TIMEOUT, X11_SIGNIFICANT_MOD_MASK,
    },
};

const X11_CMD_STOP: u32 = 1;
const X11_CMD_RECONFIGURE: u32 = 2;

/// Detected Linux desktop display session kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxDisplaySession {
    Wayland,
    X11,
    Headless,
}

impl LinuxDisplaySession {
    /// Detects Wayland vs X11 from standard Linux desktop environment variables.
    pub fn detect() -> Self {
        Self::detect_from_env(
            std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
            std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
            std::env::var("DISPLAY").ok().as_deref(),
        )
    }

    pub fn detect_from_env(
        xdg_session_type: Option<&str>,
        wayland_display: Option<&str>,
        x11_display: Option<&str>,
    ) -> Self {
        let session_is_wayland = xdg_session_type
            .map(str::trim)
            .is_some_and(|s| s.eq_ignore_ascii_case("wayland"));
        let has_wayland = wayland_display.is_some_and(|s| !s.trim().is_empty());
        let has_x11 = x11_display.is_some_and(|s| !s.trim().is_empty());

        if session_is_wayland || has_wayland {
            Self::Wayland
        } else if has_x11 {
            Self::X11
        } else {
            Self::Headless
        }
    }
}

/// Linux global hotkeys backend selecting Wayland `GlobalShortcuts` portal or X11 `XGrabKey`.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxGlobalHotkeys;

impl GlobalHotkeysBackend for LinuxGlobalHotkeys {
    async fn start(&self, specs: Vec<GlobalHotkeySpec>) -> GlobalHotkeysStartOutcome {
        if specs.is_empty() {
            return GlobalHotkeysStartOutcome::Inactive;
        }

        match LinuxDisplaySession::detect() {
            LinuxDisplaySession::Wayland => start_wayland_portal_hotkeys(specs).await,
            LinuxDisplaySession::X11 => start_x11_grab_hotkeys(specs).await,
            LinuxDisplaySession::Headless => GlobalHotkeysStartOutcome::Unsupported {
                reason: "No Wayland or X11 display session detected; global hotkeys unavailable."
                    .to_owned(),
            },
        }
    }
}

// ===========================================================================
// 1. Wayland `org.freedesktop.portal.GlobalShortcuts` backend
// ===========================================================================

struct WaylandPortalController {
    stop_tx: Arc<StdMutex<Option<oneshot::Sender<()>>>>,
    task_handle: Option<tokio::task::JoinHandle<()>>,
    proxy: Arc<GlobalShortcuts>,
    session: Arc<AsyncMutex<Option<Session<GlobalShortcuts>>>>,
    can_configure_in_portal: bool,
}

impl GlobalHotkeysController for WaylandPortalController {
    fn signal_stop(&self) {
        if let Ok(mut guard) = self.stop_tx.lock() {
            if let Some(tx) = guard.take() {
                let _ = tx.send(());
            }
        }
    }

    fn reconfigure_async(
        &self,
        _specs: Vec<GlobalHotkeySpec>,
    ) -> Pin<
        Box<dyn Future<Output = Result<Option<GlobalHotkeyBackendStatus>, MediaError>> + Send + '_>,
    > {
        // XDG GlobalShortcuts sessions bind their shortcut list once per session; returning
        // `Ok(None)` instructs `rtc_host` to cleanly close and recreate the single shared session.
        Box::pin(async { Ok(None) })
    }

    fn open_portal_configuration_async(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<(), MediaError>> + Send + '_>> {
        let proxy = Arc::clone(&self.proxy);
        let session_arc = Arc::clone(&self.session);
        let can_configure = self.can_configure_in_portal;
        Box::pin(async move {
            if !can_configure {
                return Err(MediaError::Unsupported(
                    "Your Wayland desktop portal does not support ConfigureShortcuts (portal v2 required)."
                        .to_owned(),
                ));
            }
            let guard = session_arc.lock().await;
            let Some(sess) = guard.as_ref() else {
                return Err(MediaError::Unsupported(
                    "Wayland GlobalShortcuts session is no longer active.".to_owned(),
                ));
            };
            proxy
                .configure_shortcuts(sess, None, Default::default())
                .await
                .map_err(map_portal_error)
        })
    }

    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = Result<(), MediaError>> + Send + '_>> {
        Box::pin(async move {
            self.signal_stop();
            let shutdown = async {
                if let Some(handle) = self.task_handle.take() {
                    let _ = handle.await;
                }
                if let Some(sess) = self.session.lock().await.take() {
                    let _ = sess.close().await;
                }
            };
            if tokio::time::timeout(GLOBAL_HOTKEY_SHUTDOWN_TIMEOUT, shutdown)
                .await
                .is_err()
            {
                tracing::debug!(
                    "Wayland GlobalShortcuts shutdown exceeded bounded budget; detaching"
                );
            }
            Ok(())
        })
    }
}

async fn start_wayland_portal_hotkeys(specs: Vec<GlobalHotkeySpec>) -> GlobalHotkeysStartOutcome {
    let proxy = match GlobalShortcuts::new().await {
        Ok(p) => Arc::new(p),
        Err(err) => {
            tracing::info!(
                %err,
                "Wayland compositor does not expose org.freedesktop.portal.GlobalShortcuts"
            );
            return GlobalHotkeysStartOutcome::Unsupported {
                reason: "Wayland compositor does not expose org.freedesktop.portal.GlobalShortcuts. Global hotkeys require a compositor supporting XDG GlobalShortcuts (e.g. KDE Plasma 6, Hyprland, GNOME 48+)."
                    .to_owned(),
            };
        }
    };

    let session = match proxy.create_session(Default::default()).await {
        Ok(s) => s,
        Err(err) => {
            let reason = format_portal_unavailable_reason(&err);
            tracing::info!(%err, "XDG GlobalShortcuts CreateSession unavailable/denied");
            return GlobalHotkeysStartOutcome::Unsupported { reason };
        }
    };

    let new_shortcuts: Vec<NewShortcut> = specs
        .iter()
        .map(|spec| {
            let mut s = NewShortcut::new(spec.id.clone(), spec.description.clone());
            if let Some(trigger) = spec.chord.as_ref().and_then(chord_to_xdg_trigger) {
                s = s.preferred_trigger(trigger.as_str());
            }
            s
        })
        .collect();

    let bind_resp = match proxy
        .bind_shortcuts(&session, &new_shortcuts, None, Default::default())
        .await
    {
        Ok(req) => match req.response() {
            Ok(resp) => resp,
            Err(err) => {
                let _ = session.close().await;
                let reason = format_portal_unavailable_reason(&err);
                tracing::info!(%err, "XDG GlobalShortcuts BindShortcuts rejected/cancelled");
                return GlobalHotkeysStartOutcome::Unsupported { reason };
            }
        },
        Err(err) => {
            let _ = session.close().await;
            let reason = format_portal_unavailable_reason(&err);
            tracing::info!(%err, "XDG GlobalShortcuts BindShortcuts failed");
            return GlobalHotkeysStartOutcome::Unsupported { reason };
        }
    };

    let mut bound_triggers = BTreeMap::new();
    let mut registered_ids = Vec::with_capacity(specs.len());
    for sc in bind_resp.shortcuts() {
        let id = sc.id().to_owned();
        if !registered_ids.contains(&id) {
            registered_ids.push(id.clone());
        }
        let desc = sc.trigger_description().trim().to_owned();
        if !desc.is_empty() {
            bound_triggers.insert(id, desc);
        }
    }
    if registered_ids.is_empty() {
        registered_ids = specs.iter().map(|s| s.id.clone()).collect();
    }

    let mut activated = match proxy.receive_activated().await {
        Ok(stream) => stream,
        Err(err) => {
            let _ = session.close().await;
            return GlobalHotkeysStartOutcome::Unsupported {
                reason: format_portal_unavailable_reason(&err),
            };
        }
    };
    let mut deactivated = match proxy.receive_deactivated().await {
        Ok(stream) => stream,
        Err(err) => {
            let _ = session.close().await;
            return GlobalHotkeysStartOutcome::Unsupported {
                reason: format_portal_unavailable_reason(&err),
            };
        }
    };
    let mut changed = match proxy.receive_shortcuts_changed().await {
        Ok(stream) => stream,
        Err(err) => {
            let _ = session.close().await;
            return GlobalHotkeysStartOutcome::Unsupported {
                reason: format_portal_unavailable_reason(&err),
            };
        }
    };

    let can_configure_in_portal = proxy.version() >= 2;
    let allowed_ids: Vec<String> = specs.iter().map(|s| s.id.clone()).collect();
    let status = GlobalHotkeyBackendStatus::PortalConfigured {
        registered_ids,
        can_configure_in_portal,
        bound_triggers,
    };

    let (evt_tx, evt_rx) =
        flume::bounded::<GlobalHotkeyEvent>(GLOBAL_HOTKEY_EVENT_CHANNEL_CAPACITY);
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let stop_tx_arc = Arc::new(StdMutex::new(Some(stop_tx)));
    let session_arc = Arc::new(AsyncMutex::new(Some(session)));
    let session_task = Arc::clone(&session_arc);

    let task_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = &mut stop_rx => break,
                maybe_act = activated.next() => {
                    let Some(act) = maybe_act else { break; };
                    if allowed_ids.iter().any(|id| id == act.shortcut_id()) {
                        let _ = evt_tx.try_send(GlobalHotkeyEvent::Activated {
                            shortcut_id: act.shortcut_id().to_owned(),
                            timestamp_us: now_us(),
                        });
                    }
                }
                maybe_deact = deactivated.next() => {
                    let Some(deact) = maybe_deact else { break; };
                    if allowed_ids.iter().any(|id| id == deact.shortcut_id()) {
                        let _ = evt_tx.try_send(GlobalHotkeyEvent::Deactivated {
                            shortcut_id: deact.shortcut_id().to_owned(),
                            timestamp_us: now_us(),
                        });
                    }
                }
                maybe_chg = changed.next() => {
                    let Some(chg) = maybe_chg else { break; };
                    let mut next_triggers = BTreeMap::new();
                    for sc in chg.shortcuts() {
                        if allowed_ids.iter().any(|id| id == sc.id()) {
                            let desc = sc.trigger_description().trim().to_owned();
                            if !desc.is_empty() {
                                next_triggers.insert(sc.id().to_owned(), desc);
                            }
                        }
                    }
                    let _ = evt_tx.try_send(GlobalHotkeyEvent::BindingsChanged {
                        bound_triggers: next_triggers,
                    });
                }
            }
        }
        if let Some(sess) = session_task.lock().await.take() {
            let _ = sess.close().await;
        }
    });

    GlobalHotkeysStartOutcome::Started(GlobalHotkeysSession::new(
        evt_rx,
        status,
        Box::new(WaylandPortalController {
            stop_tx: stop_tx_arc,
            task_handle: Some(task_handle),
            proxy,
            session: session_arc,
            can_configure_in_portal,
        }),
    ))
}

fn map_portal_error(err: ashpd::Error) -> MediaError {
    match err {
        ashpd::Error::Response(ResponseError::Cancelled) => MediaError::Cancelled,
        ashpd::Error::Response(ResponseError::Other) => {
            MediaError::PermissionDenied("XDG GlobalShortcuts portal request rejected".to_owned())
        }
        other => MediaError::Backend(other.to_string()),
    }
}

fn format_portal_unavailable_reason(err: &ashpd::Error) -> String {
    match err {
        ashpd::Error::Response(ResponseError::Cancelled) => {
            "Wayland GlobalShortcuts permission dialog was cancelled. Toggle a [GLOBAL] binding to retry."
                .to_owned()
        }
        ashpd::Error::Response(ResponseError::Other) => {
            "Wayland compositor rejected org.freedesktop.portal.GlobalShortcuts registration."
                .to_owned()
        }
        other => format!(
            "Wayland compositor does not expose org.freedesktop.portal.GlobalShortcuts ({other})."
        ),
    }
}

// ===========================================================================
// 2. X11 `XGrabKey` backend via locked `x11rb` (100% safe Rust)
// ===========================================================================

struct PendingX11Reconfigure {
    specs: Vec<GlobalHotkeySpec>,
    reply: oneshot::Sender<GlobalHotkeyBackendStatus>,
}

struct X11GrabEntry {
    shortcut_id: String,
    keycode: Keycode,
    clean_modifiers: u16,
    lock_masks: [u16; 4],
    is_hold: bool,
    pressed: bool,
}

struct X11HotkeysController {
    conn: Arc<RustConnection>,
    wakeup_win: Window,
    ctrl_atom: u32,
    stop_flag: Arc<AtomicBool>,
    pending_reconfig: Arc<StdMutex<Option<PendingX11Reconfigure>>>,
    join_handle: StdMutex<Option<JoinHandle<()>>>,
}

impl X11HotkeysController {
    fn send_wakeup(&self, cmd: u32) {
        let ev =
            xproto::ClientMessageEvent::new(32, self.wakeup_win, self.ctrl_atom, [cmd, 0, 0, 0, 0]);
        let _ = self
            .conn
            .send_event(false, self.wakeup_win, xproto::EventMask::NO_EVENT, ev);
        let _ = self.conn.flush();
    }
}

impl GlobalHotkeysController for X11HotkeysController {
    fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        self.send_wakeup(X11_CMD_STOP);
    }

    fn reconfigure_async(
        &self,
        specs: Vec<GlobalHotkeySpec>,
    ) -> Pin<
        Box<dyn Future<Output = Result<Option<GlobalHotkeyBackendStatus>, MediaError>> + Send + '_>,
    > {
        Box::pin(async move {
            let (tx, rx) = oneshot::channel();
            {
                let mut guard = self
                    .pending_reconfig
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                *guard = Some(PendingX11Reconfigure { specs, reply: tx });
            }
            self.send_wakeup(X11_CMD_RECONFIGURE);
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
                let _ = tokio::time::timeout(
                    GLOBAL_HOTKEY_SHUTDOWN_TIMEOUT,
                    tokio::task::spawn_blocking(move || {
                        let _ = handle.join();
                    }),
                )
                .await;
            }
            Ok(())
        })
    }
}

struct X11ReadyHandle {
    conn: Arc<RustConnection>,
    wakeup_win: Window,
    ctrl_atom: u32,
    status: GlobalHotkeyBackendStatus,
}

async fn start_x11_grab_hotkeys(specs: Vec<GlobalHotkeySpec>) -> GlobalHotkeysStartOutcome {
    let (evt_tx, evt_rx) =
        flume::bounded::<GlobalHotkeyEvent>(GLOBAL_HOTKEY_EVENT_CHANNEL_CAPACITY);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let pending_reconfig: Arc<StdMutex<Option<PendingX11Reconfigure>>> =
        Arc::new(StdMutex::new(None));
    let (ready_tx, ready_rx) = oneshot::channel::<Result<X11ReadyHandle, String>>();

    let stop_thread = Arc::clone(&stop_flag);
    let reconfig_thread = Arc::clone(&pending_reconfig);

    let join_handle = match thread::Builder::new()
        .name("ratrix-x11-hotkeys".to_owned())
        .spawn(move || {
            run_x11_hotkeys_loop(specs, evt_tx, stop_thread, reconfig_thread, ready_tx);
        }) {
        Ok(h) => h,
        Err(err) => {
            return GlobalHotkeysStartOutcome::Unsupported {
                reason: format!("Failed spawning X11 global hotkeys thread: {err}"),
            };
        }
    };

    match ready_rx.await {
        Ok(Ok(ready)) => GlobalHotkeysStartOutcome::Started(GlobalHotkeysSession::new(
            evt_rx,
            ready.status,
            Box::new(X11HotkeysController {
                conn: ready.conn,
                wakeup_win: ready.wakeup_win,
                ctrl_atom: ready.ctrl_atom,
                stop_flag,
                pending_reconfig,
                join_handle: StdMutex::new(Some(join_handle)),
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
                reason: "X11 global hotkeys thread exited unexpectedly during startup.".to_owned(),
            }
        }
    }
}

fn run_x11_hotkeys_loop(
    initial_specs: Vec<GlobalHotkeySpec>,
    evt_tx: flume::Sender<GlobalHotkeyEvent>,
    stop_flag: Arc<AtomicBool>,
    pending_reconfig: Arc<StdMutex<Option<PendingX11Reconfigure>>>,
    ready_tx: oneshot::Sender<Result<X11ReadyHandle, String>>,
) {
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(pair) => pair,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("Failed connecting to X11 display: {err}")));
            return;
        }
    };
    let conn = Arc::new(conn);
    let Some(screen) = conn.setup().roots.get(screen_num) else {
        let _ = ready_tx.send(Err(format!("X11 screen {screen_num} unavailable")));
        return;
    };
    let root = screen.root;

    let wakeup_win = match conn.generate_id() {
        Ok(id) => id,
        Err(err) => {
            let _ = ready_tx.send(Err(format!(
                "Failed allocating X11 wakeup window ID: {err}"
            )));
            return;
        }
    };
    if let Err(err) = conn.create_window(
        0,
        wakeup_win,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &xproto::CreateWindowAux::new(),
    ) {
        let _ = ready_tx.send(Err(format!("Failed creating X11 wakeup window: {err}")));
        return;
    }

    let ctrl_atom = match conn
        .intern_atom(false, b"RATRIX_GLOBAL_HOTKEYS_CTRL")
        .ok()
        .and_then(|c| c.reply().ok())
    {
        Some(reply) => reply.atom,
        None => {
            let _ = conn.destroy_window(wakeup_win);
            let _ = conn.flush();
            let _ = ready_tx.send(Err("Failed interning X11 control atom".to_owned()));
            return;
        }
    };

    let mut active_specs = initial_specs;
    let mut grabs: Vec<X11GrabEntry> = Vec::new();
    let initial_status = apply_x11_grabs(&conn, root, &active_specs, &mut grabs);

    if ready_tx
        .send(Ok(X11ReadyHandle {
            conn: Arc::clone(&conn),
            wakeup_win,
            ctrl_atom,
            status: initial_status,
        }))
        .is_err()
    {
        ungrab_all_x11(&conn, root, &mut grabs);
        let _ = conn.destroy_window(wakeup_win);
        let _ = conn.flush();
        return;
    }

    let mut pending_event: Option<Event> = None;

    while !stop_flag.load(Ordering::Acquire) {
        let event = if let Some(ev) = pending_event.take() {
            ev
        } else {
            match conn.wait_for_event() {
                Ok(ev) => ev,
                Err(_) => break,
            }
        };

        if stop_flag.load(Ordering::Acquire) {
            break;
        }

        match event {
            Event::ClientMessage(msg) if msg.window == wakeup_win && msg.type_ == ctrl_atom => {
                let cmd = msg.data.as_data32()[0];
                if cmd == X11_CMD_STOP {
                    break;
                }
                if cmd == X11_CMD_RECONFIGURE {
                    let req = pending_reconfig
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .take();
                    if let Some(req) = req {
                        ungrab_all_x11(&conn, root, &mut grabs);
                        active_specs = req.specs;
                        let status = apply_x11_grabs(&conn, root, &active_specs, &mut grabs);
                        let _ = req.reply.send(status);
                    }
                }
            }
            Event::MappingNotify(_) => {
                ungrab_all_x11(&conn, root, &mut grabs);
                let status = apply_x11_grabs(&conn, root, &active_specs, &mut grabs);
                let _ = evt_tx.try_send(GlobalHotkeyEvent::StatusChanged(status));
            }
            Event::KeyPress(ev) => {
                let clean_mods = u16::from(ev.state) & X11_SIGNIFICANT_MOD_MASK;
                if let Some(entry) = grabs
                    .iter_mut()
                    .find(|g| g.keycode == ev.detail && g.clean_modifiers == clean_mods)
                {
                    if !entry.pressed {
                        entry.pressed = true;
                        let _ = evt_tx.try_send(GlobalHotkeyEvent::Activated {
                            shortcut_id: entry.shortcut_id.clone(),
                            timestamp_us: now_us(),
                        });
                    }
                }
            }
            Event::KeyRelease(ev) => {
                // Filter X11 synthetic auto-repeat pairs (KeyRelease immediately followed by
                // KeyPress of the same keycode and timestamp).
                let mut is_auto_repeat = false;
                if let Ok(Some(next_ev)) = conn.poll_for_event() {
                    if let Event::KeyPress(ref next_press) = next_ev {
                        if next_press.detail == ev.detail && next_press.time == ev.time {
                            is_auto_repeat = true;
                        } else {
                            pending_event = Some(next_ev);
                        }
                    } else {
                        pending_event = Some(next_ev);
                    }
                }
                if is_auto_repeat {
                    continue;
                }
                let clean_mods = u16::from(ev.state) & X11_SIGNIFICANT_MOD_MASK;
                if let Some(entry) = grabs.iter_mut().find(|g| {
                    g.keycode == ev.detail && (g.clean_modifiers == clean_mods || g.pressed)
                }) {
                    if entry.pressed {
                        entry.pressed = false;
                        if entry.is_hold {
                            let _ = evt_tx.try_send(GlobalHotkeyEvent::Deactivated {
                                shortcut_id: entry.shortcut_id.clone(),
                                timestamp_us: now_us(),
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }

    ungrab_all_x11(&conn, root, &mut grabs);
    let _ = conn.destroy_window(wakeup_win);
    let _ = conn.flush();
}

fn build_x11_keysym_to_keycode_map(conn: &RustConnection) -> HashMap<u32, Keycode> {
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let count = max_kc.saturating_sub(min_kc).saturating_add(1);
    let mut map = HashMap::new();
    let Ok(cookie) = conn.get_keyboard_mapping(min_kc, count) else {
        return map;
    };
    let Ok(reply) = cookie.reply() else {
        return map;
    };
    let per_keycode = usize::from(reply.keysyms_per_keycode);
    if per_keycode == 0 {
        return map;
    }
    for (idx, chunk) in reply.keysyms.chunks_exact(per_keycode).enumerate() {
        let kc = min_kc.saturating_add(idx as u8);
        // Check unshifted (col 0) first, then shifted (col 1) as fallback.
        for &sym in chunk.iter().take(2) {
            if sym != 0 {
                map.entry(sym).or_insert(kc);
            }
        }
    }
    map
}

fn apply_x11_grabs(
    conn: &RustConnection,
    root: Window,
    specs: &[GlobalHotkeySpec],
    grabs: &mut Vec<X11GrabEntry>,
) -> GlobalHotkeyBackendStatus {
    let keysym_map = build_x11_keysym_to_keycode_map(conn);
    let mut registered_ids = Vec::new();
    let mut conflict_ids = Vec::new();
    let mut conflict_details = Vec::new();

    for spec in specs {
        let Some(ref chord) = spec.chord else {
            continue;
        };
        let Some(binding) = chord_to_x11_binding(chord) else {
            conflict_ids.push(spec.id.clone());
            conflict_details.push(format!("Unsupported X11 key `{}`.", chord.key));
            continue;
        };
        let Some(&keycode) = keysym_map.get(&binding.keysym) else {
            conflict_ids.push(spec.id.clone());
            conflict_details.push(format!(
                "Key `{}` is not mapped in the current X11 keyboard layout.",
                chord.key
            ));
            continue;
        };

        let lock_masks = binding.lock_expanded_modifiers();
        let mut grabbed_masks = Vec::with_capacity(4);
        let mut grab_conflict = false;

        for mask in lock_masks {
            match conn
                .grab_key(
                    false,
                    root,
                    ModMask::from(mask),
                    keycode,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )
                .map_err(ReplyError::from)
                .and_then(|cookie| cookie.check())
            {
                Ok(()) => grabbed_masks.push(mask),
                Err(ReplyError::X11Error(err)) if err.error_kind == ErrorKind::Access => {
                    grab_conflict = true;
                    break;
                }
                Err(err) => {
                    tracing::warn!(%err, id = %spec.id, "XGrabKey failed");
                    grab_conflict = true;
                    break;
                }
            }
        }

        if grab_conflict {
            for mask in grabbed_masks {
                let _ = conn.ungrab_key(keycode, root, ModMask::from(mask));
            }
            conflict_ids.push(spec.id.clone());
        } else {
            registered_ids.push(spec.id.clone());
            grabs.push(X11GrabEntry {
                shortcut_id: spec.id.clone(),
                keycode,
                clean_modifiers: binding.modifiers,
                lock_masks,
                is_hold: spec.is_hold,
                pressed: false,
            });
        }
    }

    let _ = conn.flush();

    if !conflict_ids.is_empty() {
        let detail = if conflict_details.is_empty() {
            "X11 XGrabKey returned BadAccess.".to_owned()
        } else {
            conflict_details.join(" ")
        };
        GlobalHotkeyBackendStatus::Conflict {
            backend: "X11 XGrabKey".to_owned(),
            conflict_ids,
            registered_ids,
            detail,
        }
    } else if registered_ids.is_empty() {
        GlobalHotkeyBackendStatus::Inactive
    } else {
        GlobalHotkeyBackendStatus::Active {
            backend: "X11 XGrabKey".to_owned(),
            registered_ids,
        }
    }
}

fn ungrab_all_x11(conn: &RustConnection, root: Window, grabs: &mut Vec<X11GrabEntry>) {
    for entry in grabs.drain(..) {
        for mask in entry.lock_masks {
            let _ = conn.ungrab_key(entry.keycode, root, ModMask::from(mask));
        }
    }
    let _ = conn.flush();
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

    #[test]
    fn linux_display_session_detection_prefers_wayland_then_x11_then_headless() {
        assert_eq!(
            LinuxDisplaySession::detect_from_env(Some("wayland"), Some("wayland-0"), Some(":0")),
            LinuxDisplaySession::Wayland
        );
        assert_eq!(
            LinuxDisplaySession::detect_from_env(None, Some("wayland-1"), None),
            LinuxDisplaySession::Wayland
        );
        assert_eq!(
            LinuxDisplaySession::detect_from_env(Some("x11"), None, Some(":0")),
            LinuxDisplaySession::X11
        );
        assert_eq!(
            LinuxDisplaySession::detect_from_env(Some("tty"), None, None),
            LinuxDisplaySession::Headless
        );
    }

    #[tokio::test]
    async fn zero_active_bindings_fast_path_returns_inactive_without_spawning() {
        let outcome = LinuxGlobalHotkeys.start(Vec::new()).await;
        assert!(matches!(outcome, GlobalHotkeysStartOutcome::Inactive));
    }
}
