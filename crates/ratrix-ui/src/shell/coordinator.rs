//! App-level ForegroundCoordinator, pop-out & tray window lifecycle, and `run_app*` bootstrap.

use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::Instant,
};

use gpui::{
    prelude::*, px, size, App, AsyncApp, Bounds, Context, Global, KeyBinding, Pixels, QuitMode,
    TitlebarOptions, Window, WindowBounds, WindowHandle, WindowId, WindowOptions, WindowVisibility,
};
use ratrix_core::{AppState, AuthState, CoreCommand, CoreEvent, SecretString, UiBridge};

use crate::{
    components::text_input::bind_text_input_keys,
    desktop_bridge::{
        resolve_window_close_action, should_emit_desktop_notification_for_status,
        should_keep_alive_on_window_close, ActivationTokenSinkFn, DesktopBridge, DesktopCommand,
        DesktopEvent, ForegroundTrayInit, RingtoneKind, WindowCloseAction,
    },
    foreground_tray::{ForegroundTraySlot, TrayUpdate},
    keybindings::{
        GlobalHotkeyDeduplicator, HotkeyTriggerSource, KeybindAction, KeybindingsConfig,
    },
    modals::settings_modal::SettingsTab,
    perf_control::PerfControlCommand,
    perf_state::{build_perf_state_snapshot, PerfStateEmitter, PerfStateSinkFn},
    rtc_bridge::{
        is_local_preview_stream_key, local_preview_stream_key, recommended_bitrate_bps,
        ActiveRendererProviderFn, RtcViewBridge, RtcViewCommand, RtcViewEvent, UiFrameRatePreset,
        UiMicMeter, UiResolutionPreset, UiRtcState, UiScreenshareConfig, UiVideoCodec,
        UiVideoFrameReceiver,
    },
    viewport_report::RemoteViewportAggregator,
    views::{
        call_stage::{CallStageOverride, ScreenshareAudioWarningState},
        login_view::{is_allowed_browser_url, validate_login_form_detailed, SessionBootstrapInfo},
        stream_popout::{
            format_popout_window_title, resolve_always_on_top_support,
            should_show_popout_placeholder, StreamPopoutView, WindowAlwaysOnTopFn,
            POPOUT_DEFAULT_HEIGHT, POPOUT_DEFAULT_WIDTH, POPOUT_MIN_HEIGHT, POPOUT_MIN_WIDTH,
            POPOUT_WINDOW_APP_ID,
        },
    },
};

use super::*;

pub(super) const MIN_SAVED_WINDOW_WIDTH: f32 = 320.0;
pub(super) const MIN_SAVED_WINDOW_HEIGHT: f32 = 240.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct SavedMainWindowGeometry {
    pub(super) bounds: Option<Bounds<Pixels>>,
    pub(super) size: (f32, f32),
    pub(super) maximized: bool,
}

impl SavedMainWindowGeometry {
    pub(super) fn from_default_size(width: f32, height: f32) -> Self {
        Self {
            bounds: None,
            size: (width, height),
            maximized: false,
        }
    }

    pub(super) fn capture(window_bounds: WindowBounds, fallback_size: (f32, f32)) -> Self {
        let inner = window_bounds.get_bounds();
        let valid = is_valid_saved_bounds(inner);
        let size = if valid {
            (f32::from(inner.size.width), f32::from(inner.size.height))
        } else {
            fallback_size
        };
        Self {
            bounds: valid.then_some(inner),
            size,
            maximized: matches!(window_bounds, WindowBounds::Maximized(_)),
        }
    }

    pub(super) fn to_window_bounds(self, cx: &App) -> WindowBounds {
        let bounds = self
            .bounds
            .unwrap_or_else(|| Bounds::centered(None, size(px(self.size.0), px(self.size.1)), cx));
        if self.maximized {
            WindowBounds::Maximized(bounds)
        } else {
            WindowBounds::Windowed(bounds)
        }
    }
}

pub(super) fn is_valid_saved_bounds(bounds: Bounds<Pixels>) -> bool {
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    let x = f32::from(bounds.origin.x);
    let y = f32::from(bounds.origin.y);
    w.is_finite()
        && h.is_finite()
        && x.is_finite()
        && y.is_finite()
        && w >= MIN_SAVED_WINDOW_WIDTH
        && h >= MIN_SAVED_WINDOW_HEIGHT
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ShowWindowAction {
    OpenNew,
    ActivateExisting,
    NoopAlreadyFocused,
}

#[inline]
pub(super) const fn resolve_show_window_action(
    main_window_exists: bool,
    is_visible: bool,
    is_focused: bool,
) -> ShowWindowAction {
    if !main_window_exists {
        ShowWindowAction::OpenNew
    } else if is_visible && is_focused {
        ShowWindowAction::NoopAlreadyFocused
    } else {
        ShowWindowAction::ActivateExisting
    }
}

#[inline]
pub(super) const fn should_close_popout_on_main_window_close(action: WindowCloseAction) -> bool {
    matches!(action, WindowCloseAction::Quit)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PopoutDockBackAction {
    DockIntoExistingMain,
    ReopenMainWindow,
}

#[inline]
pub(super) const fn resolve_popout_dock_back_action(
    main_window_updated: bool,
) -> PopoutDockBackAction {
    if main_window_updated {
        PopoutDockBackAction::DockIntoExistingMain
    } else {
        PopoutDockBackAction::ReopenMainWindow
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PopoutStopWatchingAction {
    HandledByMain,
    UnsubscribeDirectlyAndClearStaleMain,
}

#[inline]
pub(super) const fn resolve_popout_stop_watching_action(
    main_window_updated: bool,
) -> PopoutStopWatchingAction {
    if main_window_updated {
        PopoutStopWatchingAction::HandledByMain
    } else {
        PopoutStopWatchingAction::UnsubscribeDirectlyAndClearStaleMain
    }
}

pub(super) fn select_initial_active_video_stream(
    initial_video_streams: &BTreeMap<(String, String), UiVideoFrameReceiver>,
    preferred: Option<&(String, String)>,
    popped_out: Option<&(String, String)>,
) -> Option<(String, String)> {
    if let Some(pref) = preferred {
        if initial_video_streams.contains_key(pref) {
            return Some(pref.clone());
        }
    }
    if let Some(popped) = popped_out {
        if initial_video_streams.contains_key(popped) {
            return Some(popped.clone());
        }
    }
    initial_video_streams
        .keys()
        .find(|k| !is_local_preview_stream_key(k))
        .or_else(|| initial_video_streams.keys().next())
        .cloned()
}

pub(super) fn should_mount_initial_main_viewport(
    stage_visible: bool,
    active_video_stream: Option<&(String, String)>,
    popped_out_stream_key: Option<&(String, String)>,
    local_preview_watching: bool,
) -> bool {
    if !stage_visible {
        return false;
    }
    let Some(key) = active_video_stream else {
        return false;
    };
    if is_local_preview_stream_key(key) && !local_preview_watching {
        return false;
    }
    !should_show_popout_placeholder(Some(key), popped_out_stream_key)
}

#[inline]
pub(super) fn compute_any_window_visible(main_visible: bool, popout_open: bool) -> bool {
    main_visible || popout_open
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PopoutCloseDisposition {
    NotPopout,
    Internal,
    DockBackIntoMain { key: Option<(String, String)> },
    StopWatchingOrphaned { key: Option<(String, String)> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WindowClosedPlan {
    pub(super) clear_active_window: bool,
    pub(super) clear_popout_window: bool,
    pub(super) clear_popped_out_stream_key: bool,
    pub(super) close_popout_for_quit: bool,
    pub(super) popout_disposition: PopoutCloseDisposition,
    pub(super) publish_tray_hidden: bool,
    pub(super) wipe_private_ram_cache: bool,
    pub(super) enter_tray_idle: bool,
    pub(super) quit_app: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_window_closed_by_id(
    closed_window_id: WindowId,
    active_window_id: Option<WindowId>,
    popout_window_id: Option<WindowId>,
    popped_out_stream_key: Option<(String, String)>,
    internally_closing_popouts: &mut HashSet<WindowId>,
    opening_main_window: bool,
    minimize_to_tray_on_close: bool,
    tray_available: bool,
    quitting: bool,
) -> WindowClosedPlan {
    let keep_alive =
        should_keep_alive_on_window_close(minimize_to_tray_on_close, tray_available, quitting);

    if active_window_id == Some(closed_window_id) {
        return WindowClosedPlan {
            clear_active_window: true,
            clear_popout_window: false,
            clear_popped_out_stream_key: false,
            close_popout_for_quit: !keep_alive && popout_window_id.is_some(),
            popout_disposition: PopoutCloseDisposition::NotPopout,
            publish_tray_hidden: keep_alive,
            wipe_private_ram_cache: keep_alive,
            enter_tray_idle: keep_alive && popout_window_id.is_none() && !opening_main_window,
            quit_app: !keep_alive,
        };
    }

    let is_internal_popout = internally_closing_popouts.remove(&closed_window_id);
    let matches_popout = popout_window_id == Some(closed_window_id);
    if is_internal_popout || matches_popout {
        let clear_popout_window = matches_popout;
        let popout_still_open = popout_window_id.is_some() && !clear_popout_window;
        let main_still_open = active_window_id.is_some() || opening_main_window;
        let zero_windows_left = !main_still_open && !popout_still_open;

        let (clear_popped_out_stream_key, popout_disposition) = if is_internal_popout {
            (false, PopoutCloseDisposition::Internal)
        } else if active_window_id.is_some() {
            (
                true,
                PopoutCloseDisposition::DockBackIntoMain {
                    key: popped_out_stream_key,
                },
            )
        } else {
            (
                true,
                PopoutCloseDisposition::StopWatchingOrphaned {
                    key: popped_out_stream_key,
                },
            )
        };

        return WindowClosedPlan {
            clear_active_window: false,
            clear_popout_window,
            clear_popped_out_stream_key,
            close_popout_for_quit: false,
            popout_disposition,
            publish_tray_hidden: zero_windows_left && keep_alive,
            wipe_private_ram_cache: false,
            enter_tray_idle: zero_windows_left && keep_alive,
            quit_app: zero_windows_left && !keep_alive,
        };
    }

    let zero_windows_left =
        active_window_id.is_none() && popout_window_id.is_none() && !opening_main_window;
    WindowClosedPlan {
        clear_active_window: false,
        clear_popout_window: false,
        clear_popped_out_stream_key: false,
        close_popout_for_quit: false,
        popout_disposition: PopoutCloseDisposition::NotPopout,
        publish_tray_hidden: zero_windows_left && keep_alive,
        wipe_private_ram_cache: false,
        enter_tray_idle: zero_windows_left && keep_alive,
        quit_app: zero_windows_left && !keep_alive,
    }
}

pub(super) struct ForegroundCoordinator {
    pub(super) latest_state: Arc<AppState>,
    pub(super) latest_rtc_state: Arc<UiRtcState>,
    /// Newest telemetry sample since `latest_rtc_state`; merged in only when a window opens.
    pub(super) latest_telemetry: Option<crate::rtc_bridge::UiCallTelemetry>,
    pub(super) latest_mic_meter: UiMicMeter,
    pub(super) screenshare_audio_warning: ScreenshareAudioWarningState,
    pub(super) attached_video_streams: BTreeMap<(String, String), UiVideoFrameReceiver>,
    pub(super) local_preview_watching: bool,
    pub(super) outgoing_ringing_room_id: Option<String>,
    pub(super) active_ringtone: Option<RingtoneKind>,
    pub(super) active_window: Option<WindowHandle<RatrixShell>>,
    pub(super) main_window_visible: bool,
    pub(super) last_any_window_visible: bool,
    pub(super) in_tray: bool,
    pub(super) pending_perf_select_room: Option<String>,
    pub(super) pending_perf_join_call_room: Option<String>,
    pub(super) popout_window: Option<WindowHandle<StreamPopoutView>>,
    pub(super) popped_out_stream_key: Option<(String, String)>,
    pub(super) preferred_active_video_stream: Option<(String, String)>,
    pub(super) internally_closing_popouts: HashSet<WindowId>,
    pub(super) always_on_top_fn: Option<WindowAlwaysOnTopFn>,
    pub(super) activation_token_sink: Option<ActivationTokenSinkFn>,
    pub(super) active_renderer_provider: Option<ActiveRendererProviderFn>,
    pub(super) perf_state_emitter: PerfStateEmitter,
    pub(super) stage_fullscreen: bool,
    pub(super) opening_window: bool,
    pub(super) saved_window_geometry: SavedMainWindowGeometry,
    pub(super) initial_settings_tab: Option<SettingsTab>,
    pub(super) initial_telemetry_hud_expanded: bool,
    pub(super) initial_whats_new: Option<crate::whats_new::ResolvedWhatsNew>,
    pub(super) keybindings: KeybindingsConfig,
    pub(super) hotkey_dedup: GlobalHotkeyDeduplicator,
    pub(super) diagnostic_log_path: Option<PathBuf>,
    pub(super) quitting: bool,
    pub(super) quit_dispatched: bool,
    pub(super) ui_bridge: UiBridge,
    pub(super) desktop_bridge: DesktopBridge,
    pub(super) rtc_bridge: RtcViewBridge,
    pub(super) session_bootstrap: SessionBootstrapInfo,
    pub(super) update_status: UpdateUiStatus,
    pub(super) update_bridge: Option<UpdateUiBridge>,
    /// Main-thread tray (Windows) or forwarding stub (Linux); dropped on the foreground thread.
    pub(super) tray: ForegroundTraySlot,
    /// Aggregates per-stream visibility and quantized (64 px) rendered dimensions across main
    /// `VideoViewport` and `StreamPopoutView` with a 300 ms debounce before notifying LiveKit.
    pub(super) viewport_aggregator: RemoteViewportAggregator,
    pub(super) viewport_debounce_generation: u64,
    pub(super) viewport_debounce_task: Option<gpui::Task<()>>,
}

/// Optional window dimensions and initial presentation overrides for [`run_app_with_options`].
#[derive(Clone)]
pub struct ShellLaunchOptions {
    pub window_width: f32,
    pub window_height: f32,
    pub initial_settings_tab: Option<SettingsTab>,
    pub initial_telemetry_hud_expanded: bool,
    pub initial_whats_new: Option<crate::whats_new::ResolvedWhatsNew>,
    pub initial_keybindings: KeybindingsConfig,
    pub initial_mic_meter: UiMicMeter,
    pub initial_video_streams: BTreeMap<(String, String), UiVideoFrameReceiver>,
    pub diagnostic_log_path: Option<PathBuf>,
    pub window_always_on_top_fn: Option<WindowAlwaysOnTopFn>,
    pub activation_token_sink: Option<ActivationTokenSinkFn>,
    pub active_renderer_provider: Option<ActiveRendererProviderFn>,
    pub perf_state_sink: Option<PerfStateSinkFn>,
    pub perf_control_rx: Option<flume::Receiver<PerfControlCommand>>,
}

impl Default for ShellLaunchOptions {
    fn default() -> Self {
        Self {
            window_width: 1280.0,
            window_height: 800.0,
            initial_settings_tab: None,
            initial_telemetry_hud_expanded: false,
            initial_whats_new: None,
            initial_keybindings: KeybindingsConfig::default(),
            initial_mic_meter: UiMicMeter::default(),
            initial_video_streams: BTreeMap::new(),
            diagnostic_log_path: None,
            window_always_on_top_fn: None,
            activation_token_sink: None,
            active_renderer_provider: None,
            perf_state_sink: None,
            perf_control_rx: None,
        }
    }
}

impl ForegroundCoordinator {
    #[inline]
    fn can_hide_to_tray(&self) -> bool {
        self.latest_state.system.minimize_to_tray_on_close && self.desktop_bridge.tray_available
    }

    fn sync_any_window_visibility(&mut self) {
        let visible =
            compute_any_window_visible(self.main_window_visible, self.popout_window.is_some());
        if visible != self.last_any_window_visible
            && self
                .desktop_bridge
                .try_send(DesktopCommand::SetAnyWindowVisible { visible })
        {
            self.last_any_window_visible = visible;
        }
    }

    fn publish_tray_state(&mut self) {
        let update = build_tray_update_with_rtc(
            &self.latest_state,
            &self.latest_rtc_state,
            self.main_window_visible,
            self.can_hide_to_tray(),
        );
        self.tray.publish(update, &self.desktop_bridge);
        self.sync_any_window_visibility();
    }

    fn stage_activation_token(&self, token: Option<String>) {
        if let Some(sink) = &self.activation_token_sink {
            sink(token);
        }
    }

    pub(super) fn maybe_emit_perf_state(&mut self) {
        if !self.perf_state_emitter.is_enabled() {
            return;
        }
        let active_room_encrypted = self
            .latest_rtc_state
            .active_room_id
            .as_deref()
            .and_then(|room_id| {
                self.latest_state
                    .rooms
                    .iter()
                    .find(|room| room.id == room_id)
            })
            .is_some_and(|room| room.is_encrypted);
        let remote_video_attached_count = self
            .attached_video_streams
            .keys()
            .filter(|k| !is_local_preview_stream_key(k))
            .count();
        let auth = &self.latest_state.auth;
        let sync = self.latest_state.sync;
        let rtc = &self.latest_rtc_state;
        let active_telemetry = self.latest_telemetry.as_ref();
        let fullscreen = self.stage_fullscreen;
        let popout_active = self.popped_out_stream_key.is_some();
        let in_tray = self.in_tray;
        let shutting_down = self.quitting;
        let _ = self.perf_state_emitter.maybe_emit(|| {
            build_perf_state_snapshot(
                auth,
                sync,
                active_room_encrypted,
                rtc,
                active_telemetry,
                remote_video_attached_count,
                fullscreen,
                popout_active,
                in_tray,
                shutting_down,
            )
        });
    }
}

impl Global for ForegroundCoordinator {}

pub(super) fn handoff_shell_ringtone_to_coordinator(
    coord_outgoing_ringing_room_id: &mut Option<String>,
    coord_active_ringtone: &mut Option<RingtoneKind>,
    shell_outgoing_ringing_room_id: Option<String>,
    shell_active_ringtone: Option<RingtoneKind>,
) {
    *coord_outgoing_ringing_room_id = shell_outgoing_ringing_room_id;
    *coord_active_ringtone = shell_active_ringtone;
}

pub(super) fn sync_coordinator_ringtone(coord: &mut ForegroundCoordinator) {
    let logged_in = matches!(coord.latest_state.auth, AuthState::LoggedIn(_));
    if !logged_in {
        coord.outgoing_ringing_room_id = None;
    }
    let call_active = coord.latest_rtc_state.connection.is_active();
    if !call_active || !coord.latest_rtc_state.participants.is_empty() {
        coord.outgoing_ringing_room_id = None;
    }
    let outgoing = coord.outgoing_ringing_room_id.is_some()
        && coord.outgoing_ringing_room_id.as_deref()
            == coord.latest_rtc_state.active_room_id.as_deref();
    let desired = if logged_in {
        resolve_desired_ringtone(
            coord.latest_state.incoming_call.as_ref(),
            call_active,
            outgoing,
            coord.latest_rtc_state.participants.len(),
            coord.latest_state.is_do_not_disturb(),
        )
    } else {
        None
    };
    if desired != coord.active_ringtone {
        coord.active_ringtone = desired;
        match desired {
            Some(kind) => coord
                .desktop_bridge
                .send(DesktopCommand::StartRingtone { kind }),
            None => coord.desktop_bridge.send(DesktopCommand::StopRingtone),
        }
    }
}

/// Schedules (or cancels) the foreground 300 ms debounce timer for outgoing remote video
/// viewport visibility and dimension updates.
pub(super) fn schedule_remote_viewport_debounce(cx: &mut App) {
    if !cx.has_global::<ForegroundCoordinator>() {
        return;
    }
    let next_deadline = cx
        .global::<ForegroundCoordinator>()
        .viewport_aggregator
        .next_deadline();
    let Some(deadline) = next_deadline else {
        cx.global_mut::<ForegroundCoordinator>()
            .viewport_debounce_task = None;
        return;
    };
    let delay = deadline.saturating_duration_since(Instant::now());
    let gen = {
        let coord = cx.global_mut::<ForegroundCoordinator>();
        coord.viewport_debounce_generation = coord.viewport_debounce_generation.wrapping_add(1);
        coord.viewport_debounce_generation
    };
    let bg = cx.background_executor().clone();
    let task = cx.spawn(async move |cx: &mut AsyncApp| {
        if !delay.is_zero() {
            bg.timer(delay).await;
        }
        cx.update(|cx| {
            flush_due_remote_viewport_updates(gen, cx);
        });
    });
    cx.global_mut::<ForegroundCoordinator>()
        .viewport_debounce_task = Some(task);
}

pub(super) fn flush_due_remote_viewport_updates(expected_gen: u64, cx: &mut App) {
    if !cx.has_global::<ForegroundCoordinator>() {
        return;
    }
    let (updates, rtc_bridge) = {
        let coord = cx.global_mut::<ForegroundCoordinator>();
        if coord.viewport_debounce_generation != expected_gen {
            return;
        }
        coord.viewport_debounce_task = None;
        let updates = coord.viewport_aggregator.flush_due(Instant::now());
        (updates, coord.rtc_bridge.clone())
    };
    for update in updates {
        rtc_bridge.send(RtcViewCommand::UpdateRemoteVideoViewport {
            participant_id: update.participant_id,
            track_id: update.track_id,
            visible: update.visible,
            width: update.width,
            height: update.height,
        });
    }
    schedule_remote_viewport_debounce(cx);
}

pub(super) fn report_main_viewport_visibility(
    stream_key: Option<(String, String)>,
    visible: bool,
    cx: &mut App,
) {
    if !cx.has_global::<ForegroundCoordinator>() {
        return;
    }
    cx.global_mut::<ForegroundCoordinator>()
        .viewport_aggregator
        .set_main_visibility(stream_key, visible, Instant::now());
    schedule_remote_viewport_debounce(cx);
}

pub(super) fn report_main_viewport_bounds(
    stream_key: (String, String),
    width: u32,
    height: u32,
    cx: &mut App,
) {
    if !cx.has_global::<ForegroundCoordinator>() {
        return;
    }
    cx.global_mut::<ForegroundCoordinator>()
        .viewport_aggregator
        .set_main_bounds(&stream_key, width, height, Instant::now());
    schedule_remote_viewport_debounce(cx);
}

pub(super) fn report_popout_viewport_visibility(
    stream_key: Option<(String, String)>,
    visible: bool,
    cx: &mut App,
) {
    if !cx.has_global::<ForegroundCoordinator>() {
        return;
    }
    cx.global_mut::<ForegroundCoordinator>()
        .viewport_aggregator
        .set_popout_visibility(stream_key, visible, Instant::now());
    schedule_remote_viewport_debounce(cx);
}

pub(super) fn report_popout_viewport_bounds(
    stream_key: (String, String),
    width: u32,
    height: u32,
    cx: &mut App,
) {
    if !cx.has_global::<ForegroundCoordinator>() {
        return;
    }
    cx.global_mut::<ForegroundCoordinator>()
        .viewport_aggregator
        .set_popout_bounds(&stream_key, width, height, Instant::now());
    schedule_remote_viewport_debounce(cx);
}

/// Closes the active pop-out screenshare window without triggering automatic dock-back or app quit.
pub(crate) fn close_popout_window_internally(cx: &mut App) -> Option<(String, String)> {
    if !cx.has_global::<ForegroundCoordinator>() {
        return None;
    }
    let (handle, key) = {
        let coord = cx.global_mut::<ForegroundCoordinator>();
        let handle = coord.popout_window.take();
        let key = coord.popped_out_stream_key.take();
        if let Some(h) = handle {
            coord.internally_closing_popouts.insert(h.window_id());
        }
        coord.sync_any_window_visibility();
        coord.maybe_emit_perf_state();
        (handle, key)
    };
    report_popout_viewport_visibility(None, false, cx);
    if let Some(handle) = handle {
        let _ = handle.update(cx, |view, window, cx| {
            view.clear_gpu_resources(Some(window), cx);
            window.remove_window();
        });
    }
    key
}

/// Dispatches shutdown commands and `cx.quit()` at most once across app-quit paths.
pub(super) fn dispatch_app_quit_shutdown(cx: &mut App) {
    if !cx.has_global::<ForegroundCoordinator>() {
        cx.quit();
        return;
    }
    let to_dispatch = {
        let coord = cx.global_mut::<ForegroundCoordinator>();
        coord.quitting = true;
        coord.active_ringtone = None;
        coord.maybe_emit_perf_state();
        if coord.quit_dispatched {
            None
        } else {
            coord.quit_dispatched = true;
            Some((coord.rtc_bridge.clone(), coord.desktop_bridge.clone()))
        }
    };
    if let Some((rtc_bridge, desktop_bridge)) = to_dispatch {
        rtc_bridge.send(RtcViewCommand::Shutdown);
        desktop_bridge.send(DesktopCommand::StopRingtone);
        desktop_bridge.send(DesktopCommand::Shutdown);
        cx.quit();
    }
}

/// Unsubscribes from a remote screenshare directly through `ForegroundCoordinator` when the
/// main window is hidden in tray or its handle is stale/dead.
pub(super) fn unsubscribe_remote_stream_without_main(
    pid: String,
    tid: String,
    clear_stale_main: bool,
    cx: &mut App,
) {
    if !cx.has_global::<ForegroundCoordinator>() {
        return;
    }
    let coord = cx.global_mut::<ForegroundCoordinator>();
    if clear_stale_main {
        coord.active_window = None;
        coord.main_window_visible = false;
        coord.publish_tray_state();
    }
    coord
        .attached_video_streams
        .remove(&(pid.clone(), tid.clone()));
    coord
        .viewport_aggregator
        .untrack_stream(&(pid.clone(), tid.clone()));
    coord
        .rtc_bridge
        .send(RtcViewCommand::SetRemoteScreenshareWatching {
            participant_id: pid,
            video_track_id: tid,
            subscribed: false,
        });
    coord.maybe_emit_perf_state();
    schedule_remote_viewport_debounce(cx);
}

/// Unified pre-close preparation for hiding the main window to the system tray (used by both
/// main-window `X` when `minimize_to_tray_on_close && tray_available` and tray `"Hide to Tray"`).
///
/// Intentionally preserves any live pop-out screenshare window and `coord.popped_out_stream_key`.
pub(super) fn prepare_main_window_hide_to_tray(
    shell: &mut RatrixShell,
    window: &mut Window,
    cx: &mut Context<RatrixShell>,
) {
    let captured_bounds = window.window_bounds();
    if cx.has_global::<ForegroundCoordinator>() {
        let coord = cx.global_mut::<ForegroundCoordinator>();
        coord.saved_window_geometry =
            SavedMainWindowGeometry::capture(captured_bounds, coord.saved_window_geometry.size);
        coord.stage_fullscreen = false;
        handoff_shell_ringtone_to_coordinator(
            &mut coord.outgoing_ringing_room_id,
            &mut coord.active_ringtone,
            shell.outgoing_ringing_room_id.clone(),
            shell.active_ringtone,
        );
    }
    shell.flush_main_room_draft();
    // Clears ONLY main-window GPU resources (`media_assets`, `private_image_assets`, and main
    // `video_viewport`); live pop-out `StreamPopoutView` textures and frame pump stay untouched.
    shell.clear_gpu_resources(Some(window), cx);
}

/// Hides the main window to the system tray when hide-to-tray is enabled and available, keeping
/// any active pop-out screenshare window alive.
pub(super) fn hide_main_window_to_tray(cx: &mut App) {
    let Some((active_window, can_hide)) = cx
        .try_global::<ForegroundCoordinator>()
        .map(|coord| (coord.active_window, coord.can_hide_to_tray()))
    else {
        return;
    };
    if !can_hide {
        return;
    }
    let Some(handle) = active_window else {
        return;
    };
    let updated = handle.update(cx, |shell, window, cx| {
        prepare_main_window_hide_to_tray(shell, window, cx);
        window.remove_window();
    });
    if updated.is_err() && cx.has_global::<ForegroundCoordinator>() {
        let coord = cx.global_mut::<ForegroundCoordinator>();
        coord.active_window = None;
        coord.main_window_visible = false;
        coord.in_tray = true;
        coord.publish_tray_state();
        coord.maybe_emit_perf_state();
    }
}

/// Shared graceful quit handler for both `DesktopEvent::QuitRequested` and `PerfControlCommand::Quit`.
pub(super) fn handle_quit_requested(cx: &mut App) {
    let _ = close_popout_window_internally(cx);
    let active_window = cx
        .try_global::<ForegroundCoordinator>()
        .and_then(|coord| coord.active_window);
    if let Some(handle) = active_window {
        let _ = handle.update(cx, |shell, window, cx| {
            shell.flush_main_room_draft();
            shell.cancel_main_room_draft();
            shell.clear_gpu_resources(Some(window), cx);
        });
    }
    dispatch_app_quit_shutdown(cx);
}

pub fn build_perf_screenshare_config(
    width: u32,
    height: u32,
    fps: u32,
    synthetic: bool,
    rtc: &UiRtcState,
) -> UiScreenshareConfig {
    let resolution = if width <= 1280 && height <= 720 {
        UiResolutionPreset::P720
    } else if width <= 1920 && height <= 1080 {
        UiResolutionPreset::P1080
    } else if width <= 2560 && height <= 1440 {
        UiResolutionPreset::P1440
    } else {
        UiResolutionPreset::Native
    };
    let fps_preset = if fps <= 15 {
        UiFrameRatePreset::Fps15
    } else if fps <= 30 {
        UiFrameRatePreset::Fps30
    } else {
        UiFrameRatePreset::Fps60
    };
    let codec = rtc
        .graphics_prefs
        .default_screenshare_codec
        .filter(|&c| rtc.hardware.is_codec_selectable(c))
        .or_else(|| {
            rtc.hardware
                .is_codec_selectable(UiVideoCodec::H264)
                .then_some(UiVideoCodec::H264)
        })
        .or_else(|| rtc.hardware.selectable_codecs().into_iter().next())
        .unwrap_or(UiVideoCodec::H264);

    UiScreenshareConfig {
        codec,
        resolution,
        fps: fps_preset,
        max_bitrate_bps: recommended_bitrate_bps(resolution, fps_preset),
        simulcast: false,
        preferred_backend: rtc.graphics_prefs.default_encoder_backend,
        include_system_audio: false,
        selected_capture_target_id: None,
        selected_audio_target_id: None,
        audio_filter: rtc.screenshare_audio_filter.clone(),
        preserve_resolution: synthetic,
        dual_share: Default::default(),
    }
}

fn dispatch_perf_join_call(room_id: String, cx: &mut App) {
    if !cx.has_global::<ForegroundCoordinator>() {
        return;
    }
    let (active_window, ui_bridge, rtc_bridge, needs_select) = {
        let coord = cx.global::<ForegroundCoordinator>();
        (
            coord.active_window,
            coord.ui_bridge.clone(),
            coord.rtc_bridge.clone(),
            coord.latest_state.active_room_id != room_id,
        )
    };
    if needs_select {
        ui_bridge.send(CoreCommand::SelectRoom(room_id.clone()));
    }
    if let Some(handle) = active_window {
        let room_for_shell = room_id.clone();
        let updated = handle.update(cx, |shell, _window, cx| {
            shell.join_call_in_room(room_for_shell);
            cx.notify();
        });
        if updated.is_ok() {
            return;
        }
    }
    rtc_bridge.send(RtcViewCommand::JoinCall { room_id });
}

fn flush_pending_perf_room_actions(cx: &mut App) {
    if !cx.has_global::<ForegroundCoordinator>() {
        return;
    }
    let (select_ready, join_ready, ui_bridge) = {
        let coord = cx.global_mut::<ForegroundCoordinator>();
        let select_ready = coord
            .pending_perf_select_room
            .as_deref()
            .is_some_and(|rid| coord.latest_state.rooms.iter().any(|r| r.id == rid))
            .then(|| coord.pending_perf_select_room.take())
            .flatten();
        let join_ready = coord
            .pending_perf_join_call_room
            .as_deref()
            .is_some_and(|rid| coord.latest_state.rooms.iter().any(|r| r.id == rid))
            .then(|| coord.pending_perf_join_call_room.take())
            .flatten();
        (select_ready, join_ready, coord.ui_bridge.clone())
    };
    if let Some(room_id) = select_ready {
        ui_bridge.send(CoreCommand::SelectRoom(room_id));
    }
    if let Some(room_id) = join_ready {
        dispatch_perf_join_call(room_id, cx);
    }
}

fn handle_perf_control_command(cmd: PerfControlCommand, cx: &mut App) {
    if !cx.has_global::<ForegroundCoordinator>() {
        return;
    }
    match cmd {
        PerfControlCommand::Login {
            homeserver_url,
            username,
            password,
        } => {
            let validated =
                match validate_login_form_detailed(&homeserver_url, &username, &password, None) {
                    Ok(v) => v,
                    Err((field, err)) => {
                        tracing::warn!(
                            ?field,
                            %err,
                            "Ignoring invalid perf control login command"
                        );
                        return;
                    }
                };
            let (bootstrap, ui_bridge) = {
                let coord = cx.global::<ForegroundCoordinator>();
                (coord.session_bootstrap.clone(), coord.ui_bridge.clone())
            };
            let store_dir = bootstrap.store_dir.clone();
            let resolver = Arc::clone(&bootstrap.resolve_or_create_passphrase);
            let keyring_available = bootstrap.keyring_available;
            let bg = cx.background_executor().clone();
            cx.spawn(async move |_cx: &mut AsyncApp| {
                let passphrase = if keyring_available {
                    match bg.spawn(async move { resolver() }).await {
                        Ok(pw) => pw,
                        Err(err) => {
                            tracing::warn!(
                                %err,
                                "OS keyring unavailable during perf control login; using ephemeral session store passphrase"
                            );
                            format!("ratrix-perf-ephemeral-{}", std::process::id())
                        }
                    }
                } else {
                    tracing::info!(
                        "OS keyring unavailable in perf automation environment; using ephemeral session store passphrase"
                    );
                    format!("ratrix-perf-ephemeral-{}", std::process::id())
                };
                ui_bridge.send(CoreCommand::Login {
                    homeserver_url: validated.homeserver_url,
                    username: validated.username,
                    password: validated.password,
                    store_dir,
                    store_passphrase: SecretString::new(passphrase),
                });
            })
            .detach();
        }
        PerfControlCommand::SelectRoom { room_id } => {
            let room_id = room_id.trim().to_owned();
            if room_id.is_empty() {
                tracing::warn!("Ignoring perf control select_room with empty room_id");
                return;
            }
            let (already_synced, ui_bridge) = {
                let coord = cx.global_mut::<ForegroundCoordinator>();
                let synced = coord.latest_state.rooms.iter().any(|r| r.id == room_id);
                if !synced {
                    coord.pending_perf_select_room = Some(room_id.clone());
                } else {
                    coord.pending_perf_select_room = None;
                }
                (synced, coord.ui_bridge.clone())
            };
            if already_synced {
                ui_bridge.send(CoreCommand::SelectRoom(room_id));
            }
        }
        PerfControlCommand::JoinCall { room_id } => {
            let room_id = room_id.trim().to_owned();
            if room_id.is_empty() {
                tracing::warn!("Ignoring perf control join_call with empty room_id");
                return;
            }
            let already_synced = {
                let coord = cx.global_mut::<ForegroundCoordinator>();
                let synced = coord.latest_state.rooms.iter().any(|r| r.id == room_id);
                if !synced {
                    coord.pending_perf_join_call_room = Some(room_id.clone());
                } else {
                    coord.pending_perf_join_call_room = None;
                }
                synced
            };
            if already_synced {
                dispatch_perf_join_call(room_id, cx);
            }
        }
        PerfControlCommand::LeaveCall => {
            let active_window = cx.global::<ForegroundCoordinator>().active_window;
            if let Some(handle) = active_window {
                let updated = handle.update(cx, |shell, window, cx| {
                    shell.disconnect_call(window, cx);
                });
                if updated.is_ok() {
                    return;
                }
            }
            let _ = close_popout_window_internally(cx);
            let coord = cx.global_mut::<ForegroundCoordinator>();
            coord.outgoing_ringing_room_id = None;
            coord.screenshare_audio_warning.dismiss();
            coord.rtc_bridge.send(RtcViewCommand::LeaveCall);
            sync_coordinator_ringtone(coord);
        }
        PerfControlCommand::StartScreenshare {
            width,
            height,
            fps,
            synthetic,
        } => {
            let (rtc_bridge, config) = {
                let coord = cx.global::<ForegroundCoordinator>();
                (
                    coord.rtc_bridge.clone(),
                    build_perf_screenshare_config(
                        width,
                        height,
                        fps,
                        synthetic,
                        &coord.latest_rtc_state,
                    ),
                )
            };
            if synthetic {
                rtc_bridge.send(RtcViewCommand::StartSyntheticScreenshare {
                    config,
                    width,
                    height,
                    fps,
                });
            } else {
                rtc_bridge.send(RtcViewCommand::StartScreenshare(config));
            }
        }
        PerfControlCommand::StopScreenshare => {
            cx.global::<ForegroundCoordinator>()
                .rtc_bridge
                .send(RtcViewCommand::StopScreenshare);
        }
        PerfControlCommand::WatchRemoteStream => {
            let (target, active_window, rtc_bridge) = {
                let coord = cx.global::<ForegroundCoordinator>();
                let preferred = coord
                    .latest_rtc_state
                    .participants
                    .values()
                    .find(|p| p.has_screenshare_video && !p.screenshare_video_subscribed)
                    .or_else(|| {
                        coord
                            .latest_rtc_state
                            .participants
                            .values()
                            .find(|p| p.has_screenshare_video)
                    })
                    .and_then(|p| {
                        p.published_video_track_id()
                            .map(|tid| (p.participant_id.clone(), tid.to_owned()))
                    });
                (preferred, coord.active_window, coord.rtc_bridge.clone())
            };
            let Some((pid, tid)) = target else {
                tracing::warn!(
                    "Perf control watch_remote_stream: no remote screenshare video stream published"
                );
                return;
            };
            if let Some(handle) = active_window {
                let pid_for_shell = pid.clone();
                let tid_for_shell = tid.clone();
                let updated = handle.update(cx, |shell, window, cx| {
                    shell.call_stage_override = CallStageOverride::Expanded;
                    let key = (pid_for_shell.clone(), tid_for_shell.clone());
                    if shell.available_video_streams.contains(&key) {
                        shell.active_video_stream = Some(key);
                        shell.sync_video_viewport_visibility(window, cx);
                    }
                    shell.set_remote_video_watching(pid_for_shell, tid_for_shell, true, window, cx);
                    cx.notify();
                });
                if updated.is_ok() {
                    return;
                }
            }
            rtc_bridge.send(RtcViewCommand::SetRemoteScreenshareWatching {
                participant_id: pid,
                video_track_id: tid,
                subscribed: true,
            });
        }
        PerfControlCommand::StopWatchingRemoteStream => {
            let (target, popped_out, active_window) = {
                let coord = cx.global::<ForegroundCoordinator>();
                let from_popout = coord
                    .popped_out_stream_key
                    .as_ref()
                    .filter(|k| !is_local_preview_stream_key(k))
                    .cloned();
                let from_attached = coord
                    .attached_video_streams
                    .keys()
                    .find(|k| !is_local_preview_stream_key(k))
                    .cloned();
                let from_participant = coord
                    .latest_rtc_state
                    .participants
                    .values()
                    .find(|p| p.is_watching_screenshare_video())
                    .and_then(|p| {
                        p.published_video_track_id()
                            .map(|tid| (p.participant_id.clone(), tid.to_owned()))
                    });
                let key = from_popout.or(from_attached).or(from_participant);
                let is_popout = key.is_some() && coord.popped_out_stream_key == key;
                (key, is_popout, coord.active_window)
            };
            let Some((pid, tid)) = target else {
                tracing::debug!(
                    "Perf control stop_watching_remote_stream: no watched remote stream active"
                );
                return;
            };
            if popped_out {
                stop_watching_popout_stream(Some((pid, tid)), cx);
                return;
            }
            if let Some(handle) = active_window {
                let pid_for_shell = pid.clone();
                let tid_for_shell = tid.clone();
                let updated = handle.update(cx, |shell, window, cx| {
                    shell.set_remote_video_watching(
                        pid_for_shell,
                        tid_for_shell,
                        false,
                        window,
                        cx,
                    );
                });
                if updated.is_ok() {
                    return;
                }
                unsubscribe_remote_stream_without_main(pid, tid, true, cx);
                return;
            }
            unsubscribe_remote_stream_without_main(pid, tid, false, cx);
        }
        PerfControlCommand::HideToTray => {
            if !cx.global::<ForegroundCoordinator>().can_hide_to_tray() {
                tracing::warn!(
                    minimize_to_tray = cx
                        .global::<ForegroundCoordinator>()
                        .latest_state
                        .system
                        .minimize_to_tray_on_close,
                    tray_available = cx
                        .global::<ForegroundCoordinator>()
                        .desktop_bridge
                        .tray_available,
                    "Perf control hide_to_tray skipped because hide-to-tray is unavailable"
                );
            }
            hide_main_window_to_tray(cx);
        }
        PerfControlCommand::ShowFromTray => {
            open_or_focus_main_window(cx, None);
        }
        PerfControlCommand::Quit => {
            handle_quit_requested(cx);
        }
    }
}

/// Docks the active pop-out screenshare stream back into the main Call Stage.
/// If the main window is hidden in tray or dead, reopens & focuses it with that stream docked.
pub(crate) fn dock_back_popout_window(cx: &mut App) {
    let key = close_popout_window_internally(cx);
    let main_window = cx
        .try_global::<ForegroundCoordinator>()
        .and_then(|c| c.active_window);
    let updated_main = main_window.is_some_and(|main_handle| {
        main_handle
            .update(cx, |shell, window, cx| {
                shell.popped_out_stream_key = None;
                if let Some(k) = key.as_ref() {
                    if shell.available_video_streams.contains(k) {
                        shell.active_video_stream = Some(k.clone());
                    }
                }
                shell.sync_video_viewport_visibility(window, cx);
                window.activate_window();
                cx.notify();
            })
            .is_ok()
    });
    if resolve_popout_dock_back_action(updated_main) == PopoutDockBackAction::ReopenMainWindow {
        if cx.has_global::<ForegroundCoordinator>() {
            let coord = cx.global_mut::<ForegroundCoordinator>();
            if main_window.is_some() {
                coord.active_window = None;
                coord.main_window_visible = false;
            }
            coord.preferred_active_video_stream = key;
        }
        open_or_focus_main_window(cx, None);
    }
}

/// Closes the pop-out screenshare window and unsubscribes from its remote video track.
#[allow(dead_code)]
pub(crate) fn stop_watching_popout_window(cx: &mut App) {
    stop_watching_popout_stream(None, cx);
}

/// Closes the pop-out screenshare window and always sends
/// `SetRemoteScreenshareWatching { subscribed: false }`, even when `active_window` is `None` or
/// `main_handle.update(...)` returns `Err`.
pub(crate) fn stop_watching_popout_stream(fallback_key: Option<(String, String)>, cx: &mut App) {
    let Some((pid, tid)) = close_popout_window_internally(cx).or(fallback_key) else {
        return;
    };
    let main_window = cx
        .try_global::<ForegroundCoordinator>()
        .and_then(|c| c.active_window);
    let updated_main = main_window.is_some_and(|main_handle| {
        let pid_clone = pid.clone();
        let tid_clone = tid.clone();
        main_handle
            .update(cx, |shell, window, cx| {
                shell.popped_out_stream_key = None;
                shell.set_remote_video_watching(pid_clone, tid_clone, false, window, cx);
            })
            .is_ok()
    });
    if resolve_popout_stop_watching_action(updated_main)
        == PopoutStopWatchingAction::UnsubscribeDirectlyAndClearStaleMain
    {
        unsubscribe_remote_stream_without_main(pid, tid, main_window.is_some(), cx);
    }
}

pub(super) fn sync_keybindings_to_coordinator_and_popout(
    keybindings: KeybindingsConfig,
    cx: &mut App,
) {
    if !cx.has_global::<ForegroundCoordinator>() {
        return;
    }
    let popout = {
        let coord = cx.global_mut::<ForegroundCoordinator>();
        coord.keybindings = keybindings.clone();
        coord.popout_window
    };
    if let Some(handle) = popout {
        let _ = handle.update(cx, |view, _window, cx| {
            view.apply_keybindings(keybindings, cx);
        });
    }
}

pub(super) fn open_or_replace_stream_popout(
    key: (String, String),
    display_name: String,
    cx: &mut App,
) {
    let _ = close_popout_window_internally(cx);
    if !cx.has_global::<ForegroundCoordinator>() {
        return;
    }
    let (frames, rtc_state, rtc_bridge, always_on_top_fn, keybindings) = {
        let coord = cx.global_mut::<ForegroundCoordinator>();
        let Some(frames) = coord.attached_video_streams.get(&key).cloned() else {
            return;
        };
        coord.popped_out_stream_key = Some(key.clone());
        coord.maybe_emit_perf_state();
        (
            frames,
            Arc::clone(&coord.latest_rtc_state),
            coord.rtc_bridge.clone(),
            coord.always_on_top_fn.clone(),
            coord.keybindings.clone(),
        )
    };

    let always_on_top_support = resolve_always_on_top_support(
        cfg!(target_os = "windows"),
        cfg!(target_os = "linux"),
        cx.compositor_name(),
    );
    let title = format_popout_window_title(&display_name);
    let bounds = Bounds::centered(
        None,
        size(px(POPOUT_DEFAULT_WIDTH), px(POPOUT_DEFAULT_HEIGHT)),
        cx,
    );
    let window_options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            ..Default::default()
        }),
        kind: gpui::WindowKind::Normal,
        app_id: Some(POPOUT_WINDOW_APP_ID.to_owned()),
        window_min_size: Some(size(px(POPOUT_MIN_WIDTH), px(POPOUT_MIN_HEIGHT))),
        focus: true,
        show: true,
        is_movable: true,
        is_resizable: true,
        is_minimizable: true,
        ..Default::default()
    };

    let key_for_build = key.clone();
    let open_task = cx.open_window(window_options, move |window, cx| {
        let key_for_vis = key_for_build.clone();
        let view = cx.new(|cx| {
            StreamPopoutView::new(
                key_for_build.clone(),
                display_name,
                frames,
                rtc_state,
                rtc_bridge,
                keybindings,
                always_on_top_support,
                always_on_top_fn,
                Some(Arc::new(report_popout_viewport_bounds)),
                window,
                cx,
            )
        });
        let popout_focus = view.read(cx).focus_handle(cx);
        window.focus(&popout_focus, cx);
        let popout_vis_sub = window.observe_window_visibility(move |visibility, _window, cx| {
            let visible = visibility == WindowVisibility::Visible;
            report_popout_viewport_visibility(Some(key_for_vis.clone()), visible, cx);
        });
        view.update(cx, |v, _| {
            v._subscriptions.push(popout_vis_sub);
        });
        report_popout_viewport_visibility(
            Some(key_for_build),
            window.visibility() == WindowVisibility::Visible,
            cx,
        );
        let weak_view = view.downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            if let Some(ent) = weak_view.upgrade() {
                ent.update(cx, |view, cx| {
                    view.clear_gpu_resources(Some(window), cx);
                });
            }
            true
        });
        view
    });

    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = open_task.await;
        cx.update(|cx| {
            if !cx.has_global::<ForegroundCoordinator>() {
                return;
            }
            match result {
                Ok(handle) => {
                    let still_wanted = cx
                        .global::<ForegroundCoordinator>()
                        .popped_out_stream_key
                        .as_ref()
                        == Some(&key);
                    if !still_wanted {
                        cx.global_mut::<ForegroundCoordinator>()
                            .internally_closing_popouts
                            .insert(handle.window_id());
                        let _ = handle.update(cx, |view, window, cx| {
                            view.clear_gpu_resources(Some(window), cx);
                            window.remove_window();
                        });
                        return;
                    }
                    let coord = cx.global_mut::<ForegroundCoordinator>();
                    coord.popout_window = Some(handle);
                    coord.sync_any_window_visibility();
                }
                Err(err) => {
                    tracing::error!(?err, "Failed to open pop-out screenshare window");
                    let main_window = {
                        let coord = cx.global_mut::<ForegroundCoordinator>();
                        if coord.popped_out_stream_key.as_ref() == Some(&key) {
                            coord.popped_out_stream_key = None;
                        }
                        coord.maybe_emit_perf_state();
                        coord.active_window
                    };
                    if let Some(main_handle) = main_window {
                        let _ = main_handle.update(cx, |shell, window, cx| {
                            if shell.popped_out_stream_key.as_ref() == Some(&key) {
                                shell.popped_out_stream_key = None;
                            }
                            shell.sync_video_viewport_visibility(window, cx);
                            cx.notify();
                        });
                    }
                }
            }
        });
    })
    .detach();
}

pub(crate) fn main_window_options(window_bounds: WindowBounds) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(window_bounds),
        titlebar: Some(TitlebarOptions {
            title: Some("Ratrix".into()),
            ..Default::default()
        }),
        app_id: Some(MAIN_WINDOW_APP_ID.to_owned()),
        focus: true,
        show: true,
        is_movable: true,
        is_resizable: true,
        is_minimizable: true,
        ..Default::default()
    }
}

pub(super) fn open_or_focus_main_window(cx: &mut App, mut activation_token: Option<String>) {
    let (existing, already_opening, saved_geometry) = {
        let Some(coord) = cx.try_global::<ForegroundCoordinator>() else {
            return;
        };
        (
            coord.active_window,
            coord.opening_window,
            coord.saved_window_geometry,
        )
    };

    if let Some(handle) = existing {
        let mut token_for_activate = activation_token.take();
        let updated = handle.update(cx, |_, window, cx| {
            let is_visible = window.visibility() == WindowVisibility::Visible;
            let is_focused = window.is_window_active();
            match resolve_show_window_action(true, is_visible, is_focused) {
                ShowWindowAction::NoopAlreadyFocused => {
                    if let Some(coord) = cx.try_global::<ForegroundCoordinator>() {
                        coord.stage_activation_token(None);
                    }
                }
                ShowWindowAction::ActivateExisting => {
                    if let Some(coord) = cx.try_global::<ForegroundCoordinator>() {
                        coord.stage_activation_token(token_for_activate.take());
                    }
                    window.activate_window();
                    if let Some(coord) = cx.try_global::<ForegroundCoordinator>() {
                        coord.stage_activation_token(None);
                    }
                }
                ShowWindowAction::OpenNew => {}
            }
        });
        if updated.is_ok() {
            if cx.has_global::<ForegroundCoordinator>() {
                let coord = cx.global_mut::<ForegroundCoordinator>();
                coord.in_tray = false;
                coord
                    .rtc_bridge
                    .send(RtcViewCommand::SetTrayVideoPaused(false));
                coord.maybe_emit_perf_state();
            }
            return;
        }
        // Existing handle is stale/dead: clear it and recreate the main window below.
        if cx.has_global::<ForegroundCoordinator>() {
            let coord = cx.global_mut::<ForegroundCoordinator>();
            coord.active_window = None;
            coord.main_window_visible = false;
            coord.publish_tray_state();
        }
        activation_token = token_for_activate;
    }

    if already_opening {
        if activation_token.is_some() {
            if let Some(coord) = cx.try_global::<ForegroundCoordinator>() {
                coord.stage_activation_token(activation_token);
            }
        }
        return;
    }

    {
        let coord = cx.global_mut::<ForegroundCoordinator>();
        coord.opening_window = true;
        coord.stage_activation_token(activation_token);
    }

    let window_bounds = saved_geometry.to_window_bounds(cx);
    let window_options = main_window_options(window_bounds);

    let open_task = cx.open_window(window_options, |window, cx| {
        let (
            initial_state,
            initial_rtc_state,
            initial_mic_meter,
            initial_video_streams,
            initial_local_preview_watching,
            initial_popped_out_stream_key,
            preferred_active_video_stream,
            initial_settings_tab,
            initial_telemetry_hud_expanded,
            initial_whats_new,
            initial_keybindings,
            diagnostic_log_path,
            initial_audio_warning,
            initial_outgoing_ringing_room_id,
            initial_active_ringtone,
            ui_bridge,
            rtc_bridge,
            tray_available,
            session_bootstrap,
            desktop_bridge,
            initial_update_status,
            update_bridge,
            active_renderer_provider,
        ) = {
            let coord = cx.global_mut::<ForegroundCoordinator>();
            (
                Arc::clone(&coord.latest_state),
                {
                    if let Some(telemetry) = coord.latest_telemetry.take() {
                        Arc::make_mut(&mut coord.latest_rtc_state).telemetry = telemetry;
                    }
                    Arc::clone(&coord.latest_rtc_state)
                },
                coord.latest_mic_meter,
                coord.attached_video_streams.clone(),
                coord.local_preview_watching,
                coord.popped_out_stream_key.clone(),
                coord.preferred_active_video_stream.take(),
                coord.initial_settings_tab.take(),
                std::mem::take(&mut coord.initial_telemetry_hud_expanded),
                coord.initial_whats_new.take(),
                coord.keybindings.clone(),
                coord.diagnostic_log_path.clone(),
                coord.screenshare_audio_warning.clone(),
                coord.outgoing_ringing_room_id.clone(),
                coord.active_ringtone,
                coord.ui_bridge.clone(),
                coord.rtc_bridge.clone(),
                coord.desktop_bridge.tray_available,
                coord.session_bootstrap.clone(),
                coord.desktop_bridge.clone(),
                coord.update_status.clone(),
                coord.update_bridge.clone(),
                coord.active_renderer_provider.clone(),
            )
        };

        cx.activate(false);
        let shell = cx.new(|cx| {
            let mut shell = RatrixShell::new(
                initial_state,
                initial_rtc_state,
                initial_mic_meter,
                &initial_video_streams,
                initial_local_preview_watching,
                initial_popped_out_stream_key,
                preferred_active_video_stream,
                ui_bridge,
                rtc_bridge,
                desktop_bridge,
                tray_available,
                session_bootstrap,
                window,
                cx,
            );
            shell.screenshare_audio_warning = initial_audio_warning;
            shell.outgoing_ringing_room_id = initial_outgoing_ringing_room_id;
            shell.active_ringtone = initial_active_ringtone;
            shell.keybindings = initial_keybindings;
            shell.toasts_and_updates.update_status = initial_update_status;
            shell.toasts_and_updates.update_bridge = update_bridge;
            shell.diagnostic_log_path = diagnostic_log_path;
            shell.active_renderer_provider = active_renderer_provider;
            shell.refresh_active_renderer(window);
            if let Some(inc) = shell.state.incoming_call.clone() {
                shell.schedule_incoming_call_expiry_timer(
                    inc.event_id,
                    inc.room_id,
                    inc.expires_at_ms,
                    cx,
                );
            }
            if initial_telemetry_hud_expanded {
                shell.telemetry_hud_expanded = true;
            }
            if let Some(tab) = initial_settings_tab {
                shell.open_settings_tab(tab, window, cx);
            } else if let Some(notes) = initial_whats_new {
                if shell.active_modal.is_none() {
                    shell.whats_new_modal = Some((notes, true));
                    shell.active_modal = Some(ActiveModal::WhatsNew);
                }
            }
            shell
        });
        let weak_shell = shell.downgrade();
        let visibility_weak = shell.downgrade();
        let this_window_id = window.window_handle().window_id();
        let visibility_sub = window.observe_window_visibility(move |visibility, window, cx| {
            let hidden = visibility == WindowVisibility::Hidden;
            if let Some(shell_ent) = visibility_weak.upgrade() {
                shell_ent.update(cx, |shell, cx| {
                    if hidden {
                        shell.flush_main_room_draft();
                    }
                    shell.set_main_window_hidden(hidden, window, cx);
                });
            }
            if cx.has_global::<ForegroundCoordinator>() {
                let coord = cx.global_mut::<ForegroundCoordinator>();
                if coord
                    .active_window
                    .is_some_and(|h| h.window_id() == this_window_id)
                {
                    coord.main_window_visible = !hidden;
                    coord.publish_tray_state();
                }
            }
        });
        let activation_sub = shell.update(cx, |_shell, cx| {
            cx.observe_window_activation(window, |shell, window, cx| {
                let active = window.is_window_active();
                shell.set_main_window_active(active, cx);
            })
        });
        shell.update(cx, |shell, _| {
            shell._subscriptions.push(visibility_sub);
            shell._subscriptions.push(activation_sub);
        });
        window.on_window_should_close(cx, move |window, cx| {
            let Some(coord) = cx.try_global::<ForegroundCoordinator>() else {
                return true;
            };
            let minimize_to_tray = coord.latest_state.system.minimize_to_tray_on_close;
            let tray_available = coord.desktop_bridge.tray_available;
            let quitting = coord.quitting;
            let action = resolve_window_close_action(minimize_to_tray, tray_available, quitting);
            tracing::info!(
                minimize_to_tray,
                tray_available,
                quitting,
                popout_open = coord.popout_window.is_some(),
                action = action.as_str(),
                "Main window close requested"
            );
            match action {
                WindowCloseAction::Minimize => {
                    // Suspend main-window viewport uploads while minimized;
                    // any active pop-out window keeps its own VideoViewport live.
                    if let Some(shell_ent) = weak_shell.upgrade() {
                        shell_ent.update(cx, |shell, cx| {
                            shell.set_main_window_hidden(true, window, cx);
                        });
                    }
                    if cx.has_global::<ForegroundCoordinator>() {
                        let coord = cx.global_mut::<ForegroundCoordinator>();
                        coord.main_window_visible = false;
                        coord.publish_tray_state();
                    }
                    window.minimize_window();
                    false
                }
                WindowCloseAction::HideToTray => {
                    // Unified hide-to-tray path: preserves live pop-out window and stream key.
                    if let Some(shell_ent) = weak_shell.upgrade() {
                        shell_ent.update(cx, |shell, cx| {
                            prepare_main_window_hide_to_tray(shell, window, cx);
                        });
                    }
                    true
                }
                WindowCloseAction::Quit => {
                    if let Some(shell_ent) = weak_shell.upgrade() {
                        shell_ent.update(cx, |shell, cx| {
                            shell.flush_main_room_draft();
                            shell.cancel_main_room_draft();
                            shell.popped_out_stream_key = None;
                            shell.clear_gpu_resources(Some(window), cx);
                        });
                    }
                    if should_close_popout_on_main_window_close(action) {
                        let _ = close_popout_window_internally(cx);
                    }
                    if cx.has_global::<ForegroundCoordinator>() {
                        let coord = cx.global_mut::<ForegroundCoordinator>();
                        coord.quitting = true;
                        coord.maybe_emit_perf_state();
                    }
                    true
                }
            }
        });

        shell
    });

    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = open_task.await;
        cx.update(|cx| {
            if !cx.has_global::<ForegroundCoordinator>() {
                return;
            }
            let coord = cx.global_mut::<ForegroundCoordinator>();
            coord.opening_window = false;
            coord.stage_activation_token(None);
            match result {
                Ok(window_handle) => {
                    coord.active_window = Some(window_handle);
                    coord
                        .rtc_bridge
                        .send(RtcViewCommand::SetTrayVideoPaused(false));
                    coord.main_window_visible = true;
                    coord.in_tray = false;
                    coord.publish_tray_state();
                    coord.maybe_emit_perf_state();
                }
                Err(err) => {
                    tracing::error!(?err, "Failed to open primary Ratrix GPUI window");
                    coord.main_window_visible = false;
                    coord.publish_tray_state();
                }
            }
        });
    })
    .detach();
}

/// Text antialiasing applied to the whole app at startup.
#[cfg(any(target_os = "linux", test))]
pub(super) fn app_text_rendering_mode() -> gpui::TextRenderingMode {
    #[cfg(target_os = "linux")]
    return gpui::TextRenderingMode::Grayscale;
    #[cfg(not(target_os = "linux"))]
    gpui::TextRenderingMode::PlatformDefault
}

/// Sums `unread_count` across all rooms that are not `RoomNotificationMode::Muted`.
pub fn compute_unmuted_unread_total(state: &AppState) -> u32 {
    state
        .rooms
        .iter()
        .filter(|r| {
            r.is_invited
                || state.room_notification_mode_for(&r.id)
                    != ratrix_core::RoomNotificationMode::Muted
        })
        .map(|r| r.unread_count)
        .fold(0, u32::saturating_add)
}

pub(super) fn build_tray_tooltip(state: &AppState) -> String {
    let user = state.auth.user_id().unwrap_or("offline");
    format!("Ratrix ({user}) {}", state.e2ee.tag())
}

pub(super) fn build_tray_tooltip_with_rtc(state: &AppState, rtc: &UiRtcState) -> String {
    let base = build_tray_tooltip(state);
    if !rtc.connection.is_active() {
        return base;
    }
    let audio_tag = if rtc.deafened {
        "[DEAFENED]"
    } else if rtc.mic_muted {
        "[MUTED]"
    } else {
        "[LIVE]"
    };
    format!("{base} · Call {audio_tag}")
}

pub(super) fn build_tray_update_with_rtc(
    state: &AppState,
    rtc: &UiRtcState,
    window_visible: bool,
    can_hide_to_tray: bool,
) -> TrayUpdate {
    TrayUpdate {
        tooltip: build_tray_tooltip_with_rtc(state, rtc),
        unread_count: compute_unmuted_unread_total(state),
        window_visible,
        can_hide_to_tray,
        logged_in: matches!(state.auth, AuthState::LoggedIn(_)),
    }
}

/// Checks cross-source focus deduplication for an in-app keybind trigger in GPUI.
pub(super) fn accept_in_app_keybind_trigger(action: KeybindAction, cx: &mut App) -> bool {
    if !cx.has_global::<ForegroundCoordinator>() {
        return true;
    }
    cx.global_mut::<ForegroundCoordinator>()
        .hotkey_dedup
        .should_accept(action, HotkeyTriggerSource::InApp)
}

/// Launches the foreground GPUI event loop and opens the primary Ratrix desktop window.
pub fn run_app(
    initial_state: AppState,
    ui_bridge: UiBridge,
    desktop_bridge: DesktopBridge,
    rtc_bridge: RtcViewBridge,
    initial_rtc_state: UiRtcState,
    session_bootstrap: SessionBootstrapInfo,
    foreground_tray_init: Option<ForegroundTrayInit>,
) {
    run_app_with_options(
        initial_state,
        ui_bridge,
        desktop_bridge,
        rtc_bridge,
        initial_rtc_state,
        session_bootstrap,
        foreground_tray_init,
        ShellLaunchOptions::default(),
    );
}

/// Launches the foreground GPUI event loop with explicit [`ShellLaunchOptions`].
#[allow(clippy::too_many_arguments)]
pub fn run_app_with_options(
    initial_state: AppState,
    ui_bridge: UiBridge,
    desktop_bridge: DesktopBridge,
    rtc_bridge: RtcViewBridge,
    initial_rtc_state: UiRtcState,
    session_bootstrap: SessionBootstrapInfo,
    foreground_tray_init: Option<ForegroundTrayInit>,
    options: ShellLaunchOptions,
) {
    run_app_with_updater(
        initial_state,
        ui_bridge,
        desktop_bridge,
        rtc_bridge,
        initial_rtc_state,
        session_bootstrap,
        foreground_tray_init,
        options,
        None,
        None,
    );
}

/// Launches the foreground GPUI event loop with [`ShellLaunchOptions`] and an optional update notifier bridge.
#[allow(clippy::too_many_arguments)]
pub fn run_app_with_updater(
    initial_state: AppState,
    ui_bridge: UiBridge,
    desktop_bridge: DesktopBridge,
    rtc_bridge: RtcViewBridge,
    initial_rtc_state: UiRtcState,
    session_bootstrap: SessionBootstrapInfo,
    foreground_tray_init: Option<ForegroundTrayInit>,
    options: ShellLaunchOptions,
    initial_update_status: Option<UpdateUiStatus>,
    update_bridge: Option<UpdateUiBridge>,
) {
    // Explicit quit mode prevents GPUI from auto-calling `cx.quit()` when the last window closes
    // while hiding to the system tray (GPUI's default is `LastWindowClosed` on Linux and Windows).
    gpui_platform::application()
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx: &mut App| {
        #[cfg(target_os = "linux")]
        cx.set_text_rendering_mode(app_text_rendering_mode());
        cx.bind_keys([
            KeyBinding::new("ctrl-n", QuickSwitcherNext, Some("QuickSwitcher")),
            KeyBinding::new("ctrl-p", QuickSwitcherPrev, Some("QuickSwitcher")),
            KeyBinding::new("ctrl-f", ToggleRoomSearch, None),
            KeyBinding::new("ctrl-,", OpenSettings, None),
            KeyBinding::new("escape", CloseModal, None),
            KeyBinding::new("ctrl-q", QuitApp, None),
        ]);
        bind_text_input_keys(cx);

        // Builds the Windows `!Send` tray here, on GPUI's foreground thread, where it stays.
        let tray = ForegroundTraySlot::install(foreground_tray_init);
        let mut desktop_bridge = desktop_bridge;
        desktop_bridge.tray_available = tray.resolve_tray_available(desktop_bridge.tray_available);

        let evt_rx = ui_bridge.evt_rx.clone();
        let desktop_evt_rx = desktop_bridge.evt_rx.clone();
        let rtc_evt_rx = rtc_bridge.evt_rx.clone();
        let update_evt_rx = update_bridge.as_ref().map(|b| b.evt_rx.clone());
        let perf_control_rx = options.perf_control_rx;

        let mut initial_viewport_aggregator = RemoteViewportAggregator::default();
        let now_init = Instant::now();
        for key in options.initial_video_streams.keys() {
            initial_viewport_aggregator.track_stream(key.clone(), now_init);
        }

        cx.set_global(ForegroundCoordinator {
            latest_state: Arc::new(initial_state),
            latest_rtc_state: Arc::new(initial_rtc_state),
            latest_telemetry: None,
            latest_mic_meter: options.initial_mic_meter,
            screenshare_audio_warning: ScreenshareAudioWarningState::default(),
            attached_video_streams: options.initial_video_streams,
            local_preview_watching: true,
            outgoing_ringing_room_id: None,
            active_ringtone: None,
            active_window: None,
            main_window_visible: false,
            last_any_window_visible: true,
            in_tray: false,
            pending_perf_select_room: None,
            pending_perf_join_call_room: None,
            popout_window: None,
            popped_out_stream_key: None,
            preferred_active_video_stream: None,
            internally_closing_popouts: HashSet::new(),
            always_on_top_fn: options.window_always_on_top_fn,
            activation_token_sink: options.activation_token_sink,
            active_renderer_provider: options.active_renderer_provider,
            perf_state_emitter: PerfStateEmitter::new(options.perf_state_sink),
            stage_fullscreen: false,
            opening_window: false,
            saved_window_geometry: SavedMainWindowGeometry::from_default_size(
                options.window_width,
                options.window_height,
            ),
            initial_settings_tab: options.initial_settings_tab,
            initial_telemetry_hud_expanded: options.initial_telemetry_hud_expanded,
            initial_whats_new: options.initial_whats_new,
            keybindings: options.initial_keybindings,
            hotkey_dedup: GlobalHotkeyDeduplicator::default(),
            diagnostic_log_path: options.diagnostic_log_path,
            quitting: false,
            quit_dispatched: false,
            ui_bridge,
            desktop_bridge,
            rtc_bridge,
            session_bootstrap,
            update_status: initial_update_status.unwrap_or_default(),
            update_bridge,
            tray,
            viewport_aggregator: initial_viewport_aggregator,
            viewport_debounce_generation: 0,
            viewport_debounce_task: None,
        });
        cx.global_mut::<ForegroundCoordinator>()
            .maybe_emit_perf_state();

        // Remove the tray icon on the foreground thread before GPUI tears down, so Windows never
        // keeps a ghost `Shell_NotifyIconW` entry and the `!Send` handle never leaves this thread.
        cx.on_app_quit(|cx| {
            if cx.has_global::<ForegroundCoordinator>() {
                let coord = cx.global_mut::<ForegroundCoordinator>();
                coord.quitting = true;
                coord.maybe_emit_perf_state();
                coord.tray.shutdown();
            }
            async {}
        })
        .detach();

        // App-level fallbacks when window focus is `None`; view-handled actions call `cx.stop_propagation()` to stay single-fire.
        cx.on_action(|_: &ToggleQuickJump, cx| {
            if let Some(handle) = cx
                .try_global::<ForegroundCoordinator>()
                .and_then(|c| c.active_window)
            {
                let _ = handle.update(cx, |shell, window, cx| {
                    shell.toggle_quick_jump(window, cx);
                });
            }
        });
        cx.on_action(|_: &ToggleRoomSearch, cx| {
            if let Some(handle) = cx
                .try_global::<ForegroundCoordinator>()
                .and_then(|c| c.active_window)
            {
                let _ = handle.update(cx, |shell, window, cx| {
                    shell.handle_ctrl_f_shortcut(window, cx);
                });
            }
        });
        cx.on_action(|_: &OpenSettings, cx| {
            if let Some(handle) = cx
                .try_global::<ForegroundCoordinator>()
                .and_then(|c| c.active_window)
            {
                let _ = handle.update(cx, |shell, window, cx| {
                    shell.toggle_settings(window, cx);
                });
            }
        });
        cx.on_action(|_: &CloseModal, cx| {
            if let Some(handle) = cx
                .try_global::<ForegroundCoordinator>()
                .and_then(|c| c.active_window)
            {
                let _ = handle.update(cx, |shell, window, cx| {
                    shell.handle_escape(window, cx);
                });
            }
        });
        cx.on_action(|_: &ToggleStageFullscreen, cx| {
            if let Some(handle) = cx
                .try_global::<ForegroundCoordinator>()
                .and_then(|c| c.active_window)
            {
                let _ = handle.update(cx, |shell, window, cx| {
                    shell.toggle_stage_fullscreen(window, cx);
                });
            }
        });
        cx.on_action(|_: &QuitApp, cx| {
            let active_window = cx
                .try_global::<ForegroundCoordinator>()
                .and_then(|c| c.active_window);
            if let Some(handle) = active_window {
                let updated = handle.update(cx, |shell, window, cx| {
                    shell.quit_application(window, cx);
                });
                if updated.is_ok() {
                    return;
                }
            }
            let _ = close_popout_window_internally(cx);
            dispatch_app_quit_shutdown(cx);
        });

        // App-level CoreEvent pump: stays alive even with zero open GPUI windows when hidden in tray.
        cx.spawn(async move |cx: &mut AsyncApp| {
            while let Ok(event) = evt_rx.recv_async().await {
                match event {
                    CoreEvent::StateChanged(next_state) => {
                        cx.update(|cx| {
                            if matches!(next_state.auth, AuthState::LoggedOut) {
                                let _ = close_popout_window_internally(cx);
                            }
                            let active_window = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                if matches!(next_state.auth, AuthState::LoggedOut) {
                                    coord.attached_video_streams.clear();
                                    coord.viewport_aggregator.clear();
                                    coord.viewport_debounce_task = None;
                                    coord.outgoing_ringing_room_id = None;
                                    coord.popped_out_stream_key = None;
                                    coord.preferred_active_video_stream = None;
                                }
                                coord.latest_state = Arc::clone(&next_state);
                                if coord.active_window.is_none() {
                                    sync_coordinator_ringtone(coord);
                                }
                                coord.publish_tray_state();
                                coord.maybe_emit_perf_state();
                                coord.active_window
                            };

                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, window, cx| {
                                    shell.apply_state_snapshot(next_state, window, cx);
                                });
                            }
                            flush_pending_perf_room_actions(cx);
                        });
                    }
                    CoreEvent::AttachmentDownloaded {
                        room_id,
                        event_id,
                        filename,
                        mime_type,
                        data,
                    } => {
                        cx.update(|cx| {
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|c| c.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_attachment_downloaded(
                                        room_id, event_id, filename, mime_type, data, cx,
                                    );
                                });
                            }
                        });
                    }
                    CoreEvent::DesktopNotification {
                        room_id,
                        room_name,
                        sender,
                        summary,
                    } => {
                        cx.update(|cx| {
                            let (active_win, in_tray) = {
                                let coord = cx.global::<ForegroundCoordinator>();
                                (coord.active_window, coord.in_tray)
                            };
                            let window_open_and_active = !in_tray
                                && active_win
                                    .and_then(|h| {
                                        h.update(cx, |_, window, _| window.is_window_active()).ok()
                                    })
                                    .unwrap_or(false);
                            let coord = cx.global::<ForegroundCoordinator>();
                            if should_emit_desktop_notification_for_status(
                                coord.latest_state.system.desktop_notifications,
                                coord.latest_state.user_status,
                                window_open_and_active,
                                &coord.latest_state.active_room_id,
                                &room_id,
                            ) {
                                let is_dm = coord
                                    .latest_state
                                    .rooms
                                    .iter()
                                    .find(|r| r.id == room_id)
                                    .is_some_and(|r| r.is_direct);
                                coord.desktop_bridge.send(DesktopCommand::SendNotification {
                                    room_id,
                                    room_name: if is_dm { String::new() } else { room_name },
                                    sender,
                                    summary,
                                });
                            }
                        });
                    }
                    CoreEvent::CallDeclined {
                        room_id,
                        decliner_display_name,
                        ..
                    } => {
                        cx.update(|cx| {
                            let active_window = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                if coord.outgoing_ringing_room_id.as_deref()
                                    == Some(room_id.as_str())
                                {
                                    coord.outgoing_ringing_room_id = None;
                                }
                                sync_coordinator_ringtone(coord);
                                coord.active_window
                            };
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_call_declined(
                                        room_id,
                                        decliner_display_name,
                                        cx,
                                    );
                                });
                            }
                        });
                    }
                    CoreEvent::ErrorOccurred { scope, message } => {
                        tracing::warn!(%scope, %message, "Core error surfaced to UI");
                        if scope == "soundboard" {
                            cx.update(|cx| {
                                let active_window = cx
                                    .try_global::<ForegroundCoordinator>()
                                    .and_then(|c| c.active_window);
                                if let Some(handle) = active_window {
                                    let _ = handle.update(cx, |shell, _window, cx| {
                                        shell.handle_soundboard_error(message, cx);
                                    });
                                }
                            });
                        }
                    }
                    CoreEvent::PublicMediaLoaded { mxc_uri, data, .. } => {
                        cx.update(|cx| {
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|c| c.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_public_media_loaded(mxc_uri, data, cx);
                                });
                            }
                        });
                    }
                    CoreEvent::PublicMediaFailed { mxc_uri, reason } => {
                        cx.update(|cx| {
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|c| c.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_public_media_failed(mxc_uri, reason, cx);
                                });
                            }
                        });
                    }
                    CoreEvent::OpenBrowserUrl { url } => {
                        if is_allowed_browser_url(&url) {
                            cx.update(|cx| {
                                cx.open_url(&url);
                            });
                        }
                    }
                    CoreEvent::RecoveryKeyGenerated { recovery_key } => {
                        cx.update(|cx| {
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|c| c.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_recovery_key_generated(recovery_key, cx);
                                });
                            }
                        });
                    }
                    CoreEvent::PrivateImagePreviewLoaded {
                        room_id,
                        event_id,
                        data,
                        ..
                    } => {
                        cx.update(|cx| {
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|c| c.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_private_image_preview_loaded(
                                        room_id, event_id, data, cx,
                                    );
                                });
                            }
                        });
                    }
                    CoreEvent::PrivateImagePreviewFailed {
                        room_id,
                        event_id,
                        reason,
                    } => {
                        cx.update(|cx| {
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|c| c.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_private_image_preview_failed(
                                        room_id, event_id, reason, cx,
                                    );
                                });
                            }
                        });
                    }
                    CoreEvent::LightboxImageLoaded {
                        request_id, data, ..
                    } => {
                        cx.update(|cx| {
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|c| c.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_lightbox_image_loaded(request_id, data, cx);
                                });
                            }
                        });
                    }
                    CoreEvent::LightboxImageFailed { request_id, reason } => {
                        cx.update(|cx| {
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|c| c.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_lightbox_image_failed(request_id, reason, cx);
                                });
                            }
                        });
                    }
                }
            }
        })
        .detach();

        // App-level RtcViewEvent pump: stays alive even while hidden in tray so active calls keep state & tracks.
        cx.spawn(async move |cx: &mut AsyncApp| {
            while let Ok(event) = rtc_evt_rx.recv_async().await {
                match event {
                    RtcViewEvent::StateChanged(next_rtc) => {
                        cx.update(|cx| {
                            let call_inactive = !next_rtc.connection.is_active();
                            if call_inactive {
                                let _ = close_popout_window_internally(cx);
                            }
                            let (active_window, popout_window) = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                if call_inactive {
                                    coord.attached_video_streams.clear();
                                    coord.local_preview_watching = true;
                                    coord.viewport_aggregator.clear();
                                    coord.viewport_debounce_task = None;
                                } else if next_rtc.active_screenshare.is_none() {
                                    coord
                                        .attached_video_streams
                                        .remove(&local_preview_stream_key());
                                    coord.local_preview_watching = true;
                                }
                                coord.latest_rtc_state = Arc::clone(&next_rtc);
                                coord.latest_telemetry = None;
                                coord
                                    .screenshare_audio_warning
                                    .sync_with_rtc_state(&next_rtc);
                                if coord.active_window.is_none() {
                                    sync_coordinator_ringtone(coord);
                                }
                                coord.publish_tray_state();
                                coord.maybe_emit_perf_state();
                                (coord.active_window, coord.popout_window)
                            };
                            if let Some(popout_handle) = popout_window {
                                let rtc_for_popout = Arc::clone(&next_rtc);
                                let _ = popout_handle.update(cx, |view, window, cx| {
                                    view.apply_rtc_state(rtc_for_popout, window, cx);
                                });
                            }
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, window, cx| {
                                    shell.apply_rtc_state_snapshot(next_rtc, window, cx);
                                });
                            }
                        });
                    }
                    RtcViewEvent::TelemetryTick(telemetry) => {
                        cx.update(|cx| {
                            let active_window = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                coord.latest_telemetry = Some(telemetry.clone());
                                coord.maybe_emit_perf_state();
                                coord.active_window
                            };
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.apply_rtc_telemetry(telemetry, cx);
                                });
                            }
                        });
                    }
                    RtcViewEvent::MicLevelUpdated(meter) => {
                        cx.update(|cx| {
                            let active_window = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                coord.latest_mic_meter = meter;
                                coord.active_window
                            };
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.apply_mic_meter(meter, cx);
                                });
                            }
                        });
                    }
                    RtcViewEvent::RemoteVideoTrackAttached {
                        participant_id,
                        track_id,
                        frames,
                    } => {
                        cx.update(|cx| {
                            let key = (participant_id, track_id);
                            let (active_window, popout_window) = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                coord
                                    .attached_video_streams
                                    .insert(key.clone(), frames.clone());
                                coord
                                    .viewport_aggregator
                                    .track_stream(key.clone(), Instant::now());
                                coord.maybe_emit_perf_state();
                                let forward = should_forward_attach_to_popout(
                                    &key,
                                    coord.popped_out_stream_key.as_ref(),
                                    coord.popout_window.is_some(),
                                );
                                let popout = if forward { coord.popout_window } else { None };
                                (coord.active_window, popout)
                            };
                            // The main shell defers (`DeferPoppedOut`); without this the open
                            // pop-out keeps rendering the dead receiver from before reconnect.
                            if let Some(popout_handle) = popout_window {
                                let popout_frames = frames.clone();
                                let _ = popout_handle.update(cx, |view, window, cx| {
                                    view.reattach_stream(popout_frames, window, cx);
                                });
                            }
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, window, cx| {
                                    shell.attach_remote_video_stream(key, frames, window, cx);
                                });
                            }
                            schedule_remote_viewport_debounce(cx);
                        });
                    }
                    RtcViewEvent::RemoteVideoTrackDetached {
                        participant_id,
                        track_id,
                    } => {
                        cx.update(|cx| {
                            let key = (participant_id, track_id);
                            let (active_window, fallback, closed_popout) = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                coord.attached_video_streams.remove(&key);
                                coord.viewport_aggregator.untrack_stream(&key);
                                let matches_popout =
                                    coord.popped_out_stream_key.as_ref() == Some(&key);
                                let fb = coord
                                    .attached_video_streams
                                    .iter()
                                    .find(|(k, _)| !is_local_preview_stream_key(k))
                                    .or_else(|| coord.attached_video_streams.iter().next())
                                    .map(|(k, v)| (k.clone(), v.clone()));
                                coord.maybe_emit_perf_state();
                                (coord.active_window, fb, matches_popout)
                            };
                            if closed_popout {
                                let _ = close_popout_window_internally(cx);
                            }
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, window, cx| {
                                    if closed_popout {
                                        shell.popped_out_stream_key = None;
                                    }
                                    shell.detach_remote_video_stream(&key, fallback, window, cx);
                                });
                            }
                            schedule_remote_viewport_debounce(cx);
                        });
                    }
                    RtcViewEvent::LocalScreensharePreviewAttached { frames } => {
                        cx.update(|cx| {
                            let key = local_preview_stream_key();
                            let active_window = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                coord.attached_video_streams.insert(key, frames.clone());
                                coord.local_preview_watching = true;
                                coord.maybe_emit_perf_state();
                                coord.active_window
                            };
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, window, cx| {
                                    shell.attach_local_screenshare_preview(frames, window, cx);
                                });
                            }
                        });
                    }
                    RtcViewEvent::LocalScreensharePreviewDetached => {
                        cx.update(|cx| {
                            let key = local_preview_stream_key();
                            let (active_window, fallback) = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                coord.attached_video_streams.remove(&key);
                                coord.local_preview_watching = true;
                                let fb = coord
                                    .attached_video_streams
                                    .iter()
                                    .find(|(k, _)| !is_local_preview_stream_key(k))
                                    .map(|(k, v)| (k.clone(), v.clone()));
                                coord.maybe_emit_perf_state();
                                (coord.active_window, fb)
                            };
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, window, cx| {
                                    shell.detach_local_screenshare_preview(fallback, window, cx);
                                });
                            }
                        });
                    }
                    RtcViewEvent::SoundboardPlaybackStarted {
                        shortcode,
                        sender_user_id,
                        duration_ms,
                        ..
                    } => {
                        cx.update(|cx| {
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|c| c.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_soundboard_playback_started(
                                        shortcode,
                                        sender_user_id,
                                        duration_ms,
                                        cx,
                                    );
                                });
                            }
                        });
                    }
                    RtcViewEvent::CallNotice { message, .. } => {
                        cx.update(|cx| {
                            let active_window = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                let mut updated = (*coord.latest_rtc_state).clone();
                                updated.call_notice = Some(message);
                                coord.latest_rtc_state = Arc::new(updated);
                                coord.active_window
                            };
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    let mut updated = (*shell.rtc_state).clone();
                                    updated.call_notice = shell
                                        .rtc_state
                                        .call_notice
                                        .clone()
                                        .or_else(|| {
                                            cx.try_global::<ForegroundCoordinator>()
                                                .and_then(|c| c.latest_rtc_state.call_notice.clone())
                                        });
                                    shell.rtc_state = Arc::new(updated);
                                    cx.notify();
                                });
                            }
                        });
                    }
                    RtcViewEvent::AudioDeviceNotice(notice) => {
                        cx.update(|cx| {
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|c| c.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_audio_device_notice(notice, cx);
                                });
                            }
                        });
                    }
                    RtcViewEvent::GlobalHotkeyTriggered { action } => {
                        cx.update(|cx| {
                            // Record global trigger timestamp so an overlapping in-app keydown
                            // within the deduplication window is suppressed. Direct Quick-Share
                            // start/stop for ToggleScreenshare is executed directly in rtc_host.
                            let coord = cx.global_mut::<ForegroundCoordinator>();
                            let _ = coord
                                .hotkey_dedup
                                .should_accept(action, HotkeyTriggerSource::Global);
                        });
                    }
                    RtcViewEvent::ErrorOccurred { scope, message } => {
                        tracing::warn!(%scope, %message, "RTC error surfaced to UI");
                        cx.update(|cx| {
                            let active_window = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                coord
                                    .screenshare_audio_warning
                                    .on_rtc_error(&scope, &message);
                                coord.active_window
                            };
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_rtc_error(&scope, &message, cx);
                                });
                            }
                        });
                    }
                }
            }
        })
        .detach();

        // App-level UpdateUiEvent pump: keeps update status & terminal-fallback toast in sync.
        if let Some(update_evt_rx) = update_evt_rx {
            cx.spawn(async move |cx: &mut AsyncApp| {
                while let Ok(event) = update_evt_rx.recv_async().await {
                    cx.update(|cx| match event {
                        UpdateUiEvent::StatusUpdated(status) => {
                            let status = *status;
                            let active_window = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                coord.update_status = status.clone();
                                coord.active_window
                            };
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.toasts_and_updates.update_status = status;
                                    cx.notify();
                                });
                            }
                        }
                        UpdateUiEvent::TerminalLaunchResult { launched, .. } => {
                            if !launched {
                                let active_window = cx
                                    .try_global::<ForegroundCoordinator>()
                                    .and_then(|c| c.active_window);
                                if let Some(handle) = active_window {
                                    let _ = handle.update(cx, |shell, _window, cx| {
                                        shell.toasts_and_updates.update_toast = Some(
                                            "Update command copied to clipboard (no terminal emulator found)."
                                                .to_owned(),
                                        );
                                        cx.notify();
                                    });
                                }
                            }
                        }
                        UpdateUiEvent::RequestAppQuit => {
                            let _ = close_popout_window_internally(cx);
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|coord| coord.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, window, cx| {
                                    shell.flush_main_room_draft();
                                    shell.cancel_main_room_draft();
                                    shell.clear_gpu_resources(Some(window), cx);
                                });
                            }
                            dispatch_app_quit_shutdown(cx);
                        }
                    });
                }
            })
            .detach();
        }

        // App-level DesktopEvent pump: restores or hides window from system tray or quits cleanly.
        cx.spawn(async move |cx: &mut AsyncApp| {
            while let Ok(event) = desktop_evt_rx.recv_async().await {
                cx.update(|cx| match event {
                    DesktopEvent::ShowWindow { activation_token } => {
                        open_or_focus_main_window(cx, activation_token);
                    }
                    DesktopEvent::HideWindow => {
                        hide_main_window_to_tray(cx);
                    }
                    DesktopEvent::QuitRequested => {
                        handle_quit_requested(cx);
                    }
                    DesktopEvent::AttachmentSaved { filename, .. } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                if let Some(key) =
                                    shell.in_flight_attachment_saves.remove(&filename)
                                {
                                    shell
                                        .attachment_downloads
                                        .insert(key, AttachmentDownloadStatus::Saved(filename));
                                }
                                cx.notify();
                            });
                        }
                    }
                    DesktopEvent::AttachmentSaveFailed { filename, reason } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                if let Some(key) =
                                    shell.in_flight_attachment_saves.remove(&filename)
                                {
                                    shell.attachment_downloads.insert(
                                        key,
                                        AttachmentDownloadStatus::Failed(reason.clone()),
                                    );
                                }
                                shell.desktop_error_notice =
                                    Some(format!("Save failed for {filename}: {reason}"));
                                cx.notify();
                            });
                        }
                    }
                    DesktopEvent::SpaceAvatarFileLoaded {
                        space_id,
                        data,
                        mime_type,
                    } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                let space_still_exists = shell
                                    .state
                                    .spaces
                                    .iter()
                                    .any(|s| s.id == space_id && !s.is_synthetic_dm_bucket);
                                if !space_still_exists {
                                    return;
                                }
                                shell.dispatch(CoreCommand::UpdateSpaceAvatar {
                                    space_id: space_id.clone(),
                                    data,
                                    mime_type,
                                });
                                if shell.space_settings_form.logic.space_id == space_id {
                                    shell.space_settings_form.logic.profile_error = None;
                                    shell.space_settings_form.logic.avatar_notice =
                                        Some("Space avatar update sent.".to_owned());
                                }
                                cx.notify();
                            });
                        }
                    }
                    DesktopEvent::SpaceAvatarFileReadFailed { space_id, reason } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                if shell.space_settings_form.logic.space_id == space_id {
                                    shell.space_settings_form.logic.avatar_notice = None;
                                    shell.space_settings_form.logic.profile_error = Some(reason);
                                    cx.notify();
                                }
                            });
                        }
                    }
                    DesktopEvent::AudioPlaybackProgress {
                        room_id,
                        event_id,
                        is_playing,
                        position_ms,
                        duration_ms,
                    } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                shell.active_audio_playback = Some(ActiveAudioPlaybackState {
                                    room_id,
                                    event_id,
                                    is_playing,
                                    position_ms,
                                    duration_ms,
                                });
                                cx.notify();
                            });
                        }
                    }
                    DesktopEvent::AudioPlaybackFinished {
                        room_id,
                        event_id,
                        error,
                    } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ =
                                handle.update(cx, |shell, _window, cx| {
                                    if shell.active_audio_playback.as_ref().is_some_and(|a| {
                                        a.room_id == room_id && a.event_id == event_id
                                    }) {
                                        shell.active_audio_playback = None;
                                    }
                                    if let Some(err) = error {
                                        shell.desktop_error_notice = Some(err.clone());
                                        shell.audio_playback_error = Some((room_id, event_id, err));
                                    }
                                    cx.notify();
                                });
                        }
                    }
                    DesktopEvent::AttachmentsStaged { attachments } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                shell.on_attachments_staged(attachments, cx);
                            });
                        }
                    }
                    DesktopEvent::AttachmentStageFailed { errors } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                shell.on_attachment_stage_failed(errors, cx);
                            });
                        }
                    }
                    DesktopEvent::VoiceNoteRecordingProgress {
                        elapsed_ms,
                        peak_level,
                        preview_bars,
                    } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                shell.on_voice_note_progress(
                                    elapsed_ms,
                                    peak_level,
                                    preview_bars,
                                    cx,
                                );
                            });
                        }
                    }
                    DesktopEvent::VoiceNoteRecorded {
                        filename,
                        mime_type,
                        duration_ms,
                        waveform,
                        data,
                    } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                shell.on_voice_note_recorded(
                                    filename,
                                    mime_type,
                                    duration_ms,
                                    waveform,
                                    data,
                                    cx,
                                );
                            });
                        }
                    }
                    DesktopEvent::VoiceNoteRecordingCancelled => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                shell.on_voice_note_cancelled(cx);
                            });
                        }
                    }
                    DesktopEvent::VoiceNoteRecordingFailed { message } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                shell.on_voice_note_failed(message, cx);
                            });
                        }
                    }
                    DesktopEvent::OpenPathFailed {
                        path_display,
                        reason,
                    } => {
                        tracing::warn!(
                            path = %path_display,
                            reason = %reason,
                            "Desktop open-path request failed"
                        );
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                shell.desktop_error_notice =
                                    Some(format!("Could not open {path_display}: {reason}"));
                                cx.notify();
                            });
                        }
                    }
                    DesktopEvent::ThemeReloaded => {
                        let (active_window, popout_window) = cx
                            .try_global::<ForegroundCoordinator>()
                            .map(|c| (c.active_window, c.popout_window))
                            .unwrap_or((None, None));
                        if let Some(handle) = active_window {
                            let mut shell_id = None;
                            let _ = handle.update(cx, |_shell, window, cx| {
                                shell_id = Some(cx.entity_id());
                                window.refresh();
                                cx.notify();
                            });
                            if let Some(shell_id) = shell_id {
                                crate::layouts::layout_a::notify_layout_a_cached_sidebars(
                                    shell_id, cx,
                                );
                                crate::layouts::layout_b::notify_layout_b_cached_sidebar(
                                    shell_id, cx,
                                );
                            }
                        }
                        if let Some(handle) = popout_window {
                            let _ = handle.update(cx, |_popout, window, cx| {
                                window.refresh();
                                cx.notify();
                            });
                        }
                    }
                });
            }
        })
        .detach();

        cx.on_window_closed(|cx, closed_window_id| {
            if !cx.has_global::<ForegroundCoordinator>() {
                return;
            }
            let (plan, main_handle, ui_bridge, minimize_to_tray, tray_available, quitting) = {
                let coord = cx.global_mut::<ForegroundCoordinator>();
                let active_window_id = coord.active_window.map(|h| h.window_id());
                let popout_window_id = coord.popout_window.map(|h| h.window_id());
                let minimize_to_tray = coord.latest_state.system.minimize_to_tray_on_close;
                let tray_available = coord.desktop_bridge.tray_available;
                let quitting = coord.quitting;
                let plan = resolve_window_closed_by_id(
                    closed_window_id,
                    active_window_id,
                    popout_window_id,
                    coord.popped_out_stream_key.clone(),
                    &mut coord.internally_closing_popouts,
                    coord.opening_window,
                    minimize_to_tray,
                    tray_available,
                    quitting,
                );
                if plan.clear_active_window {
                    coord.active_window = None;
                    coord.main_window_visible = false;
                    coord.stage_fullscreen = false;
                    if plan.publish_tray_hidden || plan.enter_tray_idle {
                        coord.in_tray = true;
                    }
                    coord
                        .viewport_aggregator
                        .set_main_visibility(None, false, Instant::now());
                }
                if plan.clear_popout_window {
                    coord.popout_window = None;
                    coord
                        .viewport_aggregator
                        .set_popout_visibility(None, false, Instant::now());
                }
                if plan.clear_popped_out_stream_key {
                    coord.popped_out_stream_key = None;
                }
                if plan.publish_tray_hidden {
                    coord.main_window_visible = false;
                    coord.in_tray = true;
                    coord.publish_tray_state();
                }
                if plan.clear_active_window
                    || plan.clear_popout_window
                    || plan.publish_tray_hidden
                {
                    coord.sync_any_window_visibility();
                    coord.maybe_emit_perf_state();
                }
                (
                    plan,
                    coord.active_window,
                    coord.ui_bridge.clone(),
                    minimize_to_tray,
                    tray_available,
                    quitting,
                )
            };

            let mut need_post_stale_main_cleanup = false;
            match plan.popout_disposition {
                PopoutCloseDisposition::NotPopout | PopoutCloseDisposition::Internal => {}
                PopoutCloseDisposition::DockBackIntoMain { key } => {
                    let docked = main_handle.is_some_and(|handle| {
                        let key_for_dock = key.clone();
                        handle
                            .update(cx, |shell, window, cx| {
                                shell.popped_out_stream_key = None;
                                if let Some(ref k) = key_for_dock {
                                    if shell.available_video_streams.contains(k) {
                                        shell.active_video_stream = Some(k.clone());
                                    }
                                }
                                shell.sync_video_viewport_visibility(window, cx);
                                cx.notify();
                            })
                            .is_ok()
                    });
                    if !docked {
                        // Main window died concurrently: stop watching instead of leaking decode.
                        if let Some((pid, tid)) = key {
                            unsubscribe_remote_stream_without_main(
                                pid,
                                tid,
                                main_handle.is_some(),
                                cx,
                            );
                        } else if main_handle.is_some() {
                            let coord = cx.global_mut::<ForegroundCoordinator>();
                            coord.active_window = None;
                            coord.main_window_visible = false;
                            coord.publish_tray_state();
                        }
                        need_post_stale_main_cleanup = true;
                    }
                }
                PopoutCloseDisposition::StopWatchingOrphaned { key } => {
                    if let Some((pid, tid)) = key {
                        unsubscribe_remote_stream_without_main(pid, tid, false, cx);
                    }
                }
            }

            if plan.clear_active_window || plan.clear_popout_window {
                schedule_remote_viewport_debounce(cx);
            }

            if plan.close_popout_for_quit {
                let _ = close_popout_window_internally(cx);
            }

            if plan.clear_active_window {
                tracing::info!(
                    minimize_to_tray,
                    tray_available,
                    quitting,
                    action = if plan.quit_app { "quit" } else { "hide_to_tray" },
                    "Main window closed"
                );
            }

            if plan.wipe_private_ram_cache {
                ui_bridge.send(CoreCommand::TrimForTray);
            }

            let should_quit = plan.quit_app
                || (need_post_stale_main_cleanup && {
                    let coord = cx.global::<ForegroundCoordinator>();
                    coord.active_window.is_none()
                        && coord.popout_window.is_none()
                        && !coord.opening_window
                        && !should_keep_alive_on_window_close(
                            coord.latest_state.system.minimize_to_tray_on_close,
                            coord.desktop_bridge.tray_available,
                            coord.quitting,
                        )
                });
            if should_quit {
                dispatch_app_quit_shutdown(cx);
            } else {
                let enter_tray_idle = plan.enter_tray_idle
                    || (need_post_stale_main_cleanup && {
                        let coord = cx.global::<ForegroundCoordinator>();
                        coord.active_window.is_none()
                            && coord.popout_window.is_none()
                            && !coord.opening_window
                            && should_keep_alive_on_window_close(
                                coord.latest_state.system.minimize_to_tray_on_close,
                                coord.desktop_bridge.tray_available,
                                coord.quitting,
                            )
                    });
                if enter_tray_idle {
                    if let Some(coord) = cx.try_global::<ForegroundCoordinator>() {
                        coord
                            .rtc_bridge
                            .send(RtcViewCommand::SetTrayVideoPaused(true));
                        coord.rtc_bridge.send(RtcViewCommand::TrimForTray);
                    }
                }
            }
        })
        .detach();

        if let Some(perf_control_rx) = perf_control_rx {
            cx.spawn(async move |cx: &mut AsyncApp| {
                while let Ok(cmd) = perf_control_rx.recv_async().await {
                    cx.update(|cx| {
                        handle_perf_control_command(cmd, cx);
                    });
                }
            })
            .detach();
        }

        open_or_focus_main_window(cx, None);
    });
}
