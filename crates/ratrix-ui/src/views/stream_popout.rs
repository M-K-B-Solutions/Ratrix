//! Standalone pop-out remote screenshare window, right-click context menu, and
//! cross-OS `Keep Always on Top` capability gating (`SPEC.md` §4.4).

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    div, prelude::*, px, App, Context, CursorStyle, Entity, FocusHandle, Focusable, FontWeight,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, ScrollEvent, SharedString, Task,
    Window,
};
use ratrix_theme::{palette, spacing, typography};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::{
    keybindings::{resolve_keybind_dispatch, KeyDispatchContext, KeybindAction, KeybindingsConfig},
    rtc_bridge::{RtcViewBridge, RtcViewCommand, UiAudioStreamKind, UiRtcState},
    style::{mono_ghost_button, mono_hairline_h, mono_rgb},
    views::{
        call_stage::clamp_context_menu_position,
        participant_mixer::render_participant_stream_control_row,
        stream_zoom::{render_stream_zoom_hud, StreamZoomEvent},
        video_viewport::{VideoViewport, ViewportBoundsReporter},
    },
};

/// Dedicated `app_id` / `WM_CLASS` so Wayland/X11 users can target pop-out windows with rules.
pub const POPOUT_WINDOW_APP_ID: &str = "dev.ratrix.Ratrix.Popout";

/// Default 16:9 size when opening a new pop-out remote screenshare window.
pub const POPOUT_DEFAULT_WIDTH: f32 = 960.0;
pub const POPOUT_DEFAULT_HEIGHT: f32 = 540.0;

/// Minimum resizable size of the pop-out remote screenshare window.
pub const POPOUT_MIN_WIDTH: f32 = 360.0;
pub const POPOUT_MIN_HEIGHT: f32 = 202.0;

pub const POPOUT_CONTEXT_MENU_WIDTH: f32 = 356.0;
pub const POPOUT_CONTEXT_MENU_HEIGHT_WITH_AUDIO: f32 = 264.0;
pub const POPOUT_CONTEXT_MENU_HEIGHT_NO_AUDIO: f32 = 204.0;

/// Duration of pointer inactivity before the pop-out `[DOCK BACK]` overlay auto-hides.
pub const POPOUT_CHROME_IDLE_TIMEOUT: Duration = Duration::from_millis(2_250);

/// Minimum spacing between idle timer task respawns during high-refresh (144 Hz+) mouse motion.
pub const POPOUT_CHROME_REARM_THROTTLE: Duration = Duration::from_millis(250);

/// Action emitted by [`PopoutChromeState`] for the GPUI view to apply.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PopoutChromeAction {
    pub needs_notify: bool,
    pub arm_timer: Option<Duration>,
    pub cancel_timer: bool,
}

/// Pure, cross-platform auto-hide state machine for the pop-out `[DOCK BACK]` overlay.
///
/// Never relies on root-div `.on_hover(...)` (which drops `MouseExited` on Wayland/X11/Win32);
/// instead gates visibility on `window.is_window_hovered()`, reveals on `.on_mouse_move(...)`,
/// pins while directly hovering the `[DOCK BACK]` button, and hides after [`POPOUT_CHROME_IDLE_TIMEOUT`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PopoutChromeState {
    visible: bool,
    hovering_dock_btn: bool,
    idle_deadline: Option<Instant>,
    last_rearm_at: Option<Instant>,
}

impl PopoutChromeState {
    #[inline]
    pub const fn is_dock_visible(&self, window_hovered: bool, context_menu_open: bool) -> bool {
        window_hovered && !context_menu_open && (self.visible || self.hovering_dock_btn)
    }

    #[inline]
    pub const fn is_hovering_dock_btn(&self) -> bool {
        self.hovering_dock_btn
    }

    #[inline]
    pub const fn idle_deadline(&self) -> Option<Instant> {
        self.idle_deadline
    }

    pub fn reset(&mut self) -> bool {
        let had_state = self.visible || self.hovering_dock_btn || self.idle_deadline.is_some();
        self.visible = false;
        self.hovering_dock_btn = false;
        self.idle_deadline = None;
        self.last_rearm_at = None;
        had_state
    }

    /// Enforces `window.is_window_hovered()` on every render.
    ///
    /// Returns `true` when `!window_hovered` cleared active state (caller must cancel any idle task).
    pub fn on_render_window_hover(&mut self, window_hovered: bool) -> bool {
        if window_hovered {
            return false;
        }
        self.reset()
    }

    /// Handles pointer motion over the pop-out canvas with 250 ms re-arm throttling.
    pub fn on_mouse_move(
        &mut self,
        now: Instant,
        window_hovered: bool,
        context_menu_open: bool,
    ) -> PopoutChromeAction {
        if !window_hovered || context_menu_open {
            let was_visible = self.visible || self.hovering_dock_btn;
            self.reset();
            return PopoutChromeAction {
                needs_notify: was_visible,
                arm_timer: None,
                cancel_timer: true,
            };
        }

        let was_visible = self.visible;
        self.visible = true;
        if self.hovering_dock_btn {
            self.idle_deadline = None;
            return PopoutChromeAction {
                needs_notify: !was_visible,
                arm_timer: None,
                cancel_timer: true,
            };
        }

        let should_rearm = !was_visible
            || self.idle_deadline.is_none()
            || self.last_rearm_at.is_none_or(|prev| {
                now.saturating_duration_since(prev) >= POPOUT_CHROME_REARM_THROTTLE
            });
        if should_rearm {
            self.last_rearm_at = Some(now);
            self.idle_deadline = Some(now + POPOUT_CHROME_IDLE_TIMEOUT);
            PopoutChromeAction {
                needs_notify: !was_visible,
                arm_timer: Some(POPOUT_CHROME_IDLE_TIMEOUT),
                cancel_timer: false,
            }
        } else {
            PopoutChromeAction {
                needs_notify: false,
                arm_timer: None,
                cancel_timer: false,
            }
        }
    }

    /// Tracks hover exclusively on the small `[DOCK BACK]` button container.
    pub fn on_dock_btn_hover(
        &mut self,
        hovered: bool,
        now: Instant,
        window_hovered: bool,
        context_menu_open: bool,
    ) -> PopoutChromeAction {
        if !window_hovered || context_menu_open {
            let was_visible = self.visible || self.hovering_dock_btn;
            self.reset();
            return PopoutChromeAction {
                needs_notify: was_visible,
                arm_timer: None,
                cancel_timer: true,
            };
        }
        if self.hovering_dock_btn == hovered {
            return PopoutChromeAction::default();
        }
        self.hovering_dock_btn = hovered;
        if hovered {
            let was_visible = self.visible;
            self.visible = true;
            self.idle_deadline = None;
            PopoutChromeAction {
                needs_notify: !was_visible,
                arm_timer: None,
                cancel_timer: true,
            }
        } else {
            self.last_rearm_at = Some(now);
            self.idle_deadline = Some(now + POPOUT_CHROME_IDLE_TIMEOUT);
            PopoutChromeAction {
                needs_notify: false,
                arm_timer: Some(POPOUT_CHROME_IDLE_TIMEOUT),
                cancel_timer: false,
            }
        }
    }

    /// Invoked when the single-owner idle timer expires; returns `true` if visibility changed.
    pub fn on_idle_timeout(&mut self, now: Instant, window_hovered: bool) -> bool {
        if !window_hovered {
            let was_visible = self.visible || self.hovering_dock_btn;
            self.reset();
            return was_visible;
        }
        if self.hovering_dock_btn {
            self.idle_deadline = None;
            return false;
        }
        if self.idle_deadline.is_some_and(|deadline| now < deadline) {
            return false;
        }
        let was_visible = self.visible;
        self.visible = false;
        self.idle_deadline = None;
        was_visible
    }
}

/// Platform-neutral native window handle extracted safely via `raw-window-handle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativePopoutHandle {
    X11 { window_id: u32 },
    Win32 { hwnd: isize },
}

/// Host-injected callback toggling live OS always-on-top state without pulling OS crates into `ratrix-ui`.
pub type WindowAlwaysOnTopFn =
    Arc<dyn Fn(NativePopoutHandle, bool) -> Result<(), String> + Send + Sync>;

/// Per-platform live `Keep Always on Top` support reported to the pop-out context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlwaysOnTopSupport {
    Native,
    WaylandCompositorRule { app_id: &'static str },
    Unsupported,
}

/// Resolves `Keep Always on Top` capability for the active OS and display server.
#[inline]
pub const fn resolve_always_on_top_support(
    is_windows: bool,
    is_linux: bool,
    compositor_name: &str,
) -> AlwaysOnTopSupport {
    if is_windows {
        AlwaysOnTopSupport::Native
    } else if is_linux {
        match compositor_name.as_bytes() {
            b"X11" => AlwaysOnTopSupport::Native,
            b"Wayland" => AlwaysOnTopSupport::WaylandCompositorRule {
                app_id: POPOUT_WINDOW_APP_ID,
            },
            _ => AlwaysOnTopSupport::Unsupported,
        }
    } else {
        AlwaysOnTopSupport::Unsupported
    }
}

/// Returns `true` when the `Keep Always on Top` checkbox can invoke a live native toggle.
#[inline]
pub const fn can_toggle_always_on_top(support: AlwaysOnTopSupport, has_callback: bool) -> bool {
    matches!(support, AlwaysOnTopSupport::Native) && has_callback
}

/// Formats the pop-out OS window title for a remote sharer display name.
pub fn format_popout_window_title(display_name: &str) -> String {
    let trimmed = display_name.trim();
    if trimmed.is_empty() {
        "Ratrix — Stream".to_owned()
    } else {
        format!("Ratrix — Stream: {trimmed}")
    }
}

/// Returns `true` when the main Call Stage should show the docked placeholder instead of
/// mounting `VideoViewport` (avoiding double-decode / double-upload of the popped-out stream).
#[inline]
pub fn should_show_popout_placeholder(
    active_video_stream: Option<&(String, String)>,
    popped_out_stream_key: Option<&(String, String)>,
) -> bool {
    matches!((active_video_stream, popped_out_stream_key), (Some(a), Some(p)) if a == p)
}

/// Safely extracts an X11 window ID or Win32 `HWND` from `gpui::Window`.
pub fn extract_native_popout_handle(window: &Window) -> Option<NativePopoutHandle> {
    let raw = HasWindowHandle::window_handle(window).ok()?.as_raw();
    match raw {
        RawWindowHandle::Xcb(h) => Some(NativePopoutHandle::X11 {
            window_id: h.window.get(),
        }),
        // `c_ulong` is `u64` on Linux x86_64 and `u32` on Windows MSVC.
        #[allow(clippy::useless_conversion)]
        RawWindowHandle::Xlib(h) => u32::try_from(h.window)
            .ok()
            .filter(|&id| id != 0)
            .map(|window_id| NativePopoutHandle::X11 { window_id }),
        RawWindowHandle::Win32(h) => Some(NativePopoutHandle::Win32 { hwnd: h.hwnd.get() }),
        _ => None,
    }
}

/// Standalone GPUI view owning the popped-out remote screenshare `VideoViewport`.
pub struct StreamPopoutView {
    pub stream_key: (String, String),
    pub display_name: String,
    pub video_viewport: Entity<VideoViewport>,
    rtc_state: Arc<UiRtcState>,
    rtc_bridge: RtcViewBridge,
    keybindings: KeybindingsConfig,
    always_on_top: bool,
    always_on_top_support: AlwaysOnTopSupport,
    always_on_top_fn: Option<WindowAlwaysOnTopFn>,
    always_on_top_error: Option<String>,
    context_menu_pos: Option<(f32, f32)>,
    chrome: PopoutChromeState,
    chrome_idle_task: Option<Task<()>>,
    focus_handle: FocusHandle,
    pub(crate) _subscriptions: Vec<gpui::Subscription>,
}

impl Drop for StreamPopoutView {
    fn drop(&mut self) {
        self.chrome_idle_task = None;
    }
}

impl Focusable for StreamPopoutView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl StreamPopoutView {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        stream_key: (String, String),
        display_name: String,
        frames: crate::rtc_bridge::UiVideoFrameReceiver,
        rtc_state: Arc<UiRtcState>,
        rtc_bridge: RtcViewBridge,
        keybindings: KeybindingsConfig,
        always_on_top_support: AlwaysOnTopSupport,
        always_on_top_fn: Option<WindowAlwaysOnTopFn>,
        bounds_reporter: Option<ViewportBoundsReporter>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let video_viewport = cx.new(|_| match bounds_reporter {
            Some(reporter) => VideoViewport::new().with_bounds_reporter(reporter),
            None => VideoViewport::new(),
        });
        let attach_key = stream_key.clone();
        video_viewport.update(cx, |vp, cx| {
            vp.attach_stream(attach_key, frames, Some(window), cx);
        });
        let zoom_sub = cx.subscribe(&video_viewport, |_this, _, _ev: &StreamZoomEvent, cx| {
            cx.notify();
        });
        Self {
            stream_key,
            display_name,
            video_viewport,
            rtc_state,
            rtc_bridge,
            keybindings,
            // Always starts OFF per pop-out window.
            always_on_top: false,
            always_on_top_support,
            always_on_top_fn,
            always_on_top_error: None,
            context_menu_pos: None,
            chrome: PopoutChromeState::default(),
            chrome_idle_task: None,
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![zoom_sub],
        }
    }

    fn apply_chrome_action(&mut self, action: PopoutChromeAction, cx: &mut Context<Self>) {
        if action.cancel_timer {
            self.chrome_idle_task = None;
        }
        if let Some(wait) = action.arm_timer {
            let bg = cx.background_executor().clone();
            self.chrome_idle_task = Some(cx.spawn(async move |this, cx| {
                bg.timer(wait).await;
                let _ = this.update(cx, |view, cx| {
                    view.chrome_idle_task = None;
                    if view.chrome.on_idle_timeout(Instant::now(), true) {
                        cx.notify();
                    }
                });
            }));
        }
        if action.needs_notify {
            cx.notify();
        }
    }

    #[inline]
    pub const fn always_on_top(&self) -> bool {
        self.always_on_top
    }

    pub fn apply_rtc_state(
        &mut self,
        next_rtc: Arc<UiRtcState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(p) = next_rtc.participants.get(&self.stream_key.0) {
            let trimmed = p.display_name.trim();
            let candidate = if trimmed.is_empty() {
                p.user_id.trim()
            } else {
                trimmed
            };
            if !candidate.is_empty() && candidate != self.display_name {
                self.display_name = candidate.to_owned();
                let title = format_popout_window_title(&self.display_name);
                window.set_window_title(&title);
            }
        }
        self.rtc_state = next_rtc;
        cx.notify();
    }

    pub fn apply_keybindings(&mut self, next: KeybindingsConfig, cx: &mut Context<Self>) {
        if self.keybindings != next {
            self.keybindings = next;
            cx.notify();
        }
    }

    /// Swaps in a new receiver for the same popped-out stream (reconnect / re-subscribe).
    /// `VideoViewport::attach_stream` clears and `drop_image`s the previous frame first.
    pub fn reattach_stream(
        &mut self,
        frames: crate::rtc_bridge::UiVideoFrameReceiver,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = self.stream_key.clone();
        self.video_viewport.update(cx, |vp, cx| {
            vp.attach_stream(key, frames, Some(window), cx);
        });
        cx.notify();
    }

    pub fn clear_gpu_resources(&mut self, window: Option<&mut Window>, cx: &mut App) {
        self.chrome.reset();
        self.chrome_idle_task = None;
        self.video_viewport.update(cx, |vp, cx| {
            vp.clear_stream(window, cx);
        });
    }

    pub fn open_context_menu(&mut self, x: f32, y: f32, cx: &mut Context<Self>) {
        self.chrome.reset();
        self.chrome_idle_task = None;
        self.finish_zoom_drag(cx);
        self.context_menu_pos = Some((x, y));
        cx.notify();
    }

    /// Resets the pop-out stream zoom to `100%` and pan to `(0, 0)`.
    /// Exposed directly for mouse controls, HUD `[RESET]`, and M3 keybindings.
    pub fn reset_zoom(&mut self, cx: &mut Context<Self>) -> bool {
        let changed = self.video_viewport.update(cx, |vp, cx| vp.reset_zoom(cx));
        if changed {
            cx.notify();
        }
        changed
    }

    fn finish_zoom_drag(&mut self, cx: &mut Context<Self>) {
        if self.video_viewport.read(cx).is_zoom_dragging() {
            let changed = self
                .video_viewport
                .update(cx, |vp, cx| vp.finish_zoom_drag(cx));
            if changed {
                cx.notify();
            }
        }
    }

    pub fn close_context_menu(&mut self, cx: &mut Context<Self>) -> bool {
        if self.context_menu_pos.take().is_some() {
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn toggle_always_on_top(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !can_toggle_always_on_top(self.always_on_top_support, self.always_on_top_fn.is_some()) {
            return;
        }
        let Some(handle) = extract_native_popout_handle(window) else {
            let msg = "Native window handle unavailable for always-on-top toggle.".to_owned();
            tracing::warn!("{msg}");
            self.always_on_top_error = Some(msg);
            cx.notify();
            return;
        };
        let target = !self.always_on_top;
        let Some(cb) = self.always_on_top_fn.as_ref() else {
            return;
        };
        match cb(handle, target) {
            Ok(()) => {
                self.always_on_top = target;
                self.always_on_top_error = None;
                tracing::info!(
                    participant_id = %self.stream_key.0,
                    track_id = %self.stream_key.1,
                    always_on_top = target,
                    "Pop-out always-on-top updated"
                );
            }
            Err(err) => {
                tracing::warn!(
                    participant_id = %self.stream_key.0,
                    track_id = %self.stream_key.1,
                    target,
                    %err,
                    "Failed updating pop-out always-on-top state"
                );
                self.always_on_top_error = Some(err);
            }
        }
        cx.notify();
    }

    fn render_context_menu(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let (raw_x, raw_y) = self.context_menu_pos?;
        let participant = self.rtc_state.participants.get(&self.stream_key.0);
        let has_audio =
            participant.is_some_and(|p| p.has_screenshare_audio && p.screenshare_audio_subscribed);
        let menu_h = if has_audio {
            POPOUT_CONTEXT_MENU_HEIGHT_WITH_AUDIO
        } else {
            POPOUT_CONTEXT_MENU_HEIGHT_NO_AUDIO
        };
        let viewport = window.viewport_size();
        let (x, y) = clamp_context_menu_position(
            raw_x,
            raw_y,
            POPOUT_CONTEXT_MENU_WIDTH,
            menu_h,
            f32::from(viewport.width),
            f32::from(viewport.height),
        );

        let audio_section: gpui::AnyElement = if let Some(p) =
            participant.filter(|p| p.has_screenshare_audio && p.screenshare_audio_subscribed)
        {
            render_participant_stream_control_row(
                "popout-ctx",
                p,
                UiAudioStreamKind::ScreenshareAudio,
                false,
                self.rtc_bridge.clone(),
            )
        } else {
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_2XS))
                .text_color(mono_rgb(palette::TEXT_MUTED))
                .child("No screenshare audio track")
                .into_any_element()
        };

        let aot_can_toggle =
            can_toggle_always_on_top(self.always_on_top_support, self.always_on_top_fn.is_some());
        let aot_label = if self.always_on_top {
            "[x] Keep Always on Top"
        } else {
            "[ ] Keep Always on Top"
        };
        let aot_section = match self.always_on_top_support {
            AlwaysOnTopSupport::Native => div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_MICRO))
                .child(
                    div()
                        .id("popout-ctx-always-on-top")
                        .w_full()
                        .px(px(spacing::SPACE_2))
                        .py(px(spacing::SPACE_1))
                        .bg(mono_rgb(palette::BG_ELEVATED))
                        .when(aot_can_toggle, |row| {
                            row.cursor_pointer()
                                .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.toggle_always_on_top(window, cx);
                                }))
                        })
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(if aot_can_toggle {
                            palette::PURE_WHITE
                        } else {
                            palette::TEXT_MUTED
                        }))
                        .child(aot_label),
                )
                .when_some(self.always_on_top_error.clone(), |col, err| {
                    col.child(
                        div()
                            .px(px(spacing::SPACE_2))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child(SharedString::from(err)),
                    )
                }),
            AlwaysOnTopSupport::WaylandCompositorRule { app_id } => div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_MICRO))
                .child(
                    div()
                        .id("popout-ctx-always-on-top-disabled")
                        .w_full()
                        .px(px(spacing::SPACE_2))
                        .py(px(spacing::SPACE_1))
                        .bg(mono_rgb(palette::BG_BASE))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child("[ ] Keep Always on Top (compositor-managed)"),
                )
                .child(
                    div()
                        .px(px(spacing::SPACE_2))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child(SharedString::from(format!(
                            "Wayland: add a window rule for app_id: {app_id} (KWin / Hyprland / Sway)"
                        ))),
                ),
            AlwaysOnTopSupport::Unsupported => div().child(
                div()
                    .id("popout-ctx-always-on-top-unsupported")
                    .w_full()
                    .px(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_1))
                    .bg(mono_rgb(palette::BG_BASE))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child("[ ] Keep Always on Top (unsupported)"),
            ),
        };

        Some(
            div()
                .id("popout-ctx-backdrop")
                .occlude()
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.close_context_menu(cx);
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, _, cx| {
                        this.close_context_menu(cx);
                    }),
                )
                .on_scroll(|_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    div()
                        .id("popout-ctx-menu")
                        .absolute()
                        .left(px(x))
                        .top(px(y))
                        .w(px(POPOUT_CONTEXT_MENU_WIDTH))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_BRIGHT))
                        .p(px(spacing::SPACE_2))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_2))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_mouse_down(MouseButton::Right, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            div()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child(SharedString::from(format!(
                                    "STREAM · {}",
                                    self.display_name
                                ))),
                        )
                        .child(mono_hairline_h())
                        .child(audio_section)
                        .child(mono_hairline_h())
                        .child(aot_section)
                        .child(mono_hairline_h())
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(spacing::SPACE_1))
                                .child(
                                    mono_ghost_button("popout-ctx-dock-back", "[DOCK BACK]")
                                        .flex_shrink_0()
                                        .whitespace_nowrap()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.chrome.reset();
                                            this.chrome_idle_task = None;
                                            // GPUI cannot update (or close) a window while it is
                                            // dispatching an event to it, so wait until it is done.
                                            cx.defer(crate::shell::dock_back_popout_window);
                                        })),
                                )
                                .child({
                                    let stop_key = self.stream_key.clone();
                                    mono_ghost_button("popout-ctx-stop-watching", "[STOP WATCHING]")
                                        .flex_shrink_0()
                                        .whitespace_nowrap()
                                        .on_click(move |_, _, cx| {
                                            let key = stop_key.clone();
                                            cx.defer(move |cx| {
                                                crate::shell::stop_watching_popout_stream(
                                                    Some(key),
                                                    cx,
                                                );
                                            });
                                        })
                                }),
                        ),
                )
                .into_any_element(),
        )
    }
}

impl Render for StreamPopoutView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let window_hovered = window.is_window_hovered();
        if !window_hovered {
            self.chrome.on_render_window_hover(false);
            self.chrome_idle_task = None;
        }
        let menu_overlay = self.render_context_menu(window, cx);
        let show_hover_dock = self
            .chrome
            .is_dock_visible(window_hovered, self.context_menu_pos.is_some());
        let (zoom_hud_state, is_zoomed, is_zoom_dragging) = {
            let vp = self.video_viewport.read(cx);
            (vp.zoom_hud_state(), vp.is_zoomed(), vp.is_zoom_dragging())
        };
        let zoom_viewport_for_reset = self.video_viewport.clone();

        div()
            .id("stream-popout-root")
            .key_context("StreamPopout")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .bg(mono_rgb(palette::BG_VOID))
            .overflow_hidden()
            .when(is_zoom_dragging, |root| {
                root.cursor(CursorStyle::ClosedHand)
            })
            .when(is_zoomed && !is_zoom_dragging, |root| {
                root.cursor(CursorStyle::OpenHand)
            })
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, window, cx| {
                if this.context_menu_pos.is_some() {
                    return;
                }
                cx.stop_propagation();
                let vp_size = window.viewport_size();
                let fallback = crate::views::video_viewport::RectF {
                    x: 0.0,
                    y: 0.0,
                    w: f32::from(vp_size.width),
                    h: f32::from(vp_size.height),
                };
                let changed = this.video_viewport.update(cx, |vp, cx| {
                    vp.handle_scroll_wheel_with_fallback(ev, Some(fallback), cx)
                });
                if changed {
                    cx.notify();
                }
            }))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                if this.video_viewport.read(cx).is_zoom_dragging() {
                    this.video_viewport.update(cx, |vp, cx| {
                        vp.update_zoom_drag(f32::from(ev.position.x), f32::from(ev.position.y), cx);
                    });
                }
                let action = this.chrome.on_mouse_move(
                    Instant::now(),
                    window.is_window_hovered(),
                    this.context_menu_pos.is_some(),
                );
                this.apply_chrome_action(action, cx);
            }))
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(|this, _, _, cx| {
                    if this.context_menu_pos.is_some() {
                        return;
                    }
                    cx.stop_propagation();
                    this.reset_zoom(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                    if this.context_menu_pos.is_some() {
                        return;
                    }
                    if ev.click_count >= 2 {
                        if this.video_viewport.read(cx).is_zoomed() {
                            cx.stop_propagation();
                            this.reset_zoom(cx);
                        }
                    } else if this.video_viewport.read(cx).is_zoomed() {
                        cx.stop_propagation();
                        let started = this.video_viewport.update(cx, |vp, cx| {
                            vp.start_zoom_drag(
                                f32::from(ev.position.x),
                                f32::from(ev.position.y),
                                cx,
                            )
                        });
                        if started {
                            cx.notify();
                        }
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.finish_zoom_drag(cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.finish_zoom_drag(cx);
                }),
            )
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" && this.close_context_menu(cx) {
                    cx.stop_propagation();
                    return;
                }
                let ctx = KeyDispatchContext {
                    text_input_focused: false,
                    recorder_active: false,
                    modal_open: this.context_menu_pos.is_some(),
                    quick_switcher_open: false,
                    logged_in: true,
                    in_call: this.rtc_state.connection.is_active(),
                    in_popout: true,
                };
                if let Some(action) =
                    resolve_keybind_dispatch(&this.keybindings, &ev.keystroke, ctx)
                {
                    cx.stop_propagation();
                    if action.is_global_eligible()
                        && (this
                            .rtc_state
                            .global_hotkeys_status
                            .owns_action_via_os_grab(&this.keybindings, action)
                            || !crate::shell::accept_in_app_keybind_trigger_from_view(action, cx))
                    {
                        return;
                    }
                    match action {
                        KeybindAction::ResetStreamZoom => {
                            this.reset_zoom(cx);
                        }
                        KeybindAction::ToggleStreamFullscreen => {
                            window.toggle_fullscreen();
                        }
                        KeybindAction::ToggleMute if this.rtc_state.connection.is_active() => {
                            this.rtc_bridge.send(RtcViewCommand::TriggerKeybindAction(
                                KeybindAction::ToggleMute,
                            ));
                        }
                        KeybindAction::ToggleDeafen if this.rtc_state.connection.is_active() => {
                            this.rtc_bridge.send(RtcViewCommand::TriggerKeybindAction(
                                KeybindAction::ToggleDeafen,
                            ));
                        }
                        KeybindAction::DisconnectCall if this.rtc_state.connection.is_active() => {
                            this.rtc_bridge.send(RtcViewCommand::TriggerKeybindAction(
                                KeybindAction::DisconnectCall,
                            ));
                        }
                        _ => {}
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &crate::shell::CloseModal, _, cx| {
                if this.close_context_menu(cx) {
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.open_context_menu(f32::from(ev.position.x), f32::from(ev.position.y), cx);
                }),
            )
            .child(self.video_viewport.clone())
            .when_some(zoom_hud_state, |root, hud| {
                let vp_reset = zoom_viewport_for_reset.clone();
                root.child(render_stream_zoom_hud(
                    "popout-stream",
                    hud,
                    spacing::SPACE_2,
                    move |_, cx| {
                        vp_reset.update(cx, |vp, cx| {
                            vp.reset_zoom(cx);
                        });
                    },
                ))
            })
            .when(show_hover_dock, |root| {
                root.child(
                    div()
                        .absolute()
                        .top(px(spacing::SPACE_2))
                        .right(px(spacing::SPACE_2))
                        .child(
                            mono_ghost_button("popout-hover-dock-btn", "[DOCK BACK]")
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                                    let action = this.chrome.on_dock_btn_hover(
                                        *hovered,
                                        Instant::now(),
                                        window.is_window_hovered(),
                                        this.context_menu_pos.is_some(),
                                    );
                                    this.apply_chrome_action(action, cx);
                                }))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.chrome.reset();
                                        this.chrome_idle_task = None;
                                        cx.defer(crate::shell::dock_back_popout_window);
                                    }),
                                ),
                        ),
                )
            })
            .children(menu_overlay)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        can_toggle_always_on_top, format_popout_window_title, resolve_always_on_top_support,
        should_show_popout_placeholder, AlwaysOnTopSupport, POPOUT_WINDOW_APP_ID,
    };

    #[test]
    fn always_on_top_support_maps_os_and_compositor_accurately() {
        assert_eq!(
            resolve_always_on_top_support(true, false, ""),
            AlwaysOnTopSupport::Native
        );
        assert_eq!(
            resolve_always_on_top_support(false, true, "X11"),
            AlwaysOnTopSupport::Native
        );
        assert_eq!(
            resolve_always_on_top_support(false, true, "Wayland"),
            AlwaysOnTopSupport::WaylandCompositorRule {
                app_id: POPOUT_WINDOW_APP_ID,
            }
        );
        assert_eq!(
            resolve_always_on_top_support(false, true, "headless"),
            AlwaysOnTopSupport::Unsupported
        );
        assert_eq!(
            resolve_always_on_top_support(false, false, ""),
            AlwaysOnTopSupport::Unsupported
        );
    }

    #[test]
    fn popout_title_app_id_and_toggle_gating() {
        assert_eq!(POPOUT_WINDOW_APP_ID, "dev.ratrix.Ratrix.Popout");
        assert_eq!(format_popout_window_title("Bob"), "Ratrix — Stream: Bob");
        assert_eq!(format_popout_window_title("   "), "Ratrix — Stream");

        assert!(can_toggle_always_on_top(AlwaysOnTopSupport::Native, true));
        assert!(!can_toggle_always_on_top(AlwaysOnTopSupport::Native, false));
        assert!(!can_toggle_always_on_top(
            AlwaysOnTopSupport::WaylandCompositorRule {
                app_id: POPOUT_WINDOW_APP_ID
            },
            true
        ));
        assert!(!can_toggle_always_on_top(
            AlwaysOnTopSupport::Unsupported,
            true
        ));
    }

    #[test]
    fn popout_placeholder_gates_on_exact_active_stream_key() {
        let k1 = ("p-bob".to_owned(), "TR_1".to_owned());
        let k2 = ("p-alice".to_owned(), "TR_2".to_owned());
        assert!(should_show_popout_placeholder(Some(&k1), Some(&k1)));
        assert!(!should_show_popout_placeholder(Some(&k2), Some(&k1)));
        assert!(!should_show_popout_placeholder(Some(&k1), None));
        assert!(!should_show_popout_placeholder(None, Some(&k1)));
    }

    #[test]
    fn popout_chrome_state_machine_auto_hides_pins_on_button_and_gates_on_window_hover() {
        use super::{PopoutChromeState, POPOUT_CHROME_IDLE_TIMEOUT, POPOUT_CHROME_REARM_THROTTLE};
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let mut st = PopoutChromeState::default();

        // Starts hidden.
        assert!(!st.is_dock_visible(true, false));

        // Mouse move inside hovered window reveals overlay and arms idle timer.
        let mv1 = st.on_mouse_move(t0, true, false);
        assert!(mv1.needs_notify);
        assert_eq!(mv1.arm_timer, Some(POPOUT_CHROME_IDLE_TIMEOUT));
        assert!(st.is_dock_visible(true, false));
        assert!(st.idle_deadline().is_some());

        // High-refresh motion within 250 ms throttle window does not respawn or notify.
        let mv_fast = st.on_mouse_move(t0 + Duration::from_millis(16), true, false);
        assert!(!mv_fast.needs_notify && mv_fast.arm_timer.is_none());

        // Motion after throttle window refreshes deadline without redundant notify.
        let t_rearm = t0 + POPOUT_CHROME_REARM_THROTTLE;
        let mv_rearm = st.on_mouse_move(t_rearm, true, false);
        assert!(!mv_rearm.needs_notify);
        assert_eq!(mv_rearm.arm_timer, Some(POPOUT_CHROME_IDLE_TIMEOUT));

        // Idle timeout expiry hides overlay cleanly.
        assert!(!st.on_idle_timeout(t_rearm + Duration::from_millis(500), true));
        assert!(st.is_dock_visible(true, false));
        assert!(st.on_idle_timeout(t_rearm + POPOUT_CHROME_IDLE_TIMEOUT, true));
        assert!(!st.is_dock_visible(true, false));

        // Hovering [DOCK BACK] button pins visible and cancels timer.
        let t_btn = t_rearm + POPOUT_CHROME_IDLE_TIMEOUT + Duration::from_millis(100);
        let _ = st.on_mouse_move(t_btn, true, false);
        let hover_on = st.on_dock_btn_hover(true, t_btn + Duration::from_millis(20), true, false);
        assert!(hover_on.cancel_timer);
        assert!(st.is_hovering_dock_btn());
        assert!(st.is_dock_visible(true, false));
        assert!(!st.on_idle_timeout(t_btn + Duration::from_secs(10), true));
        assert!(st.is_dock_visible(true, false));

        // Context menu suppresses overlay even while hovered.
        assert!(!st.is_dock_visible(true, true));

        // `!window.is_window_hovered()` immediately hides & clears button hover.
        assert!(!st.is_dock_visible(false, false));
        assert!(st.on_render_window_hover(false));
        assert!(!st.is_hovering_dock_btn());
        assert!(!st.is_dock_visible(true, false));
    }

    #[test]
    fn call_stage_and_popout_share_zoom_controller_hud_and_non_overlapping_offsets() {
        use crate::views::{
            call_stage::call_stage_zoom_hud_bottom_offset,
            stream_zoom::{StreamZoomHudState, StreamZoomState},
            video_viewport::VideoViewport,
        };
        use ratrix_theme::spacing;

        // Both CallStage (RatrixShell::video_viewport) and StreamPopoutView::video_viewport
        // own VideoViewport which embeds the exact same StreamZoomState controller.
        let stage_vp = VideoViewport::new();
        let popout_vp = VideoViewport::new();
        assert_eq!(stage_vp.zoom_state(), popout_vp.zoom_state());
        assert_eq!(stage_vp.zoom_hud_state(), None);
        assert_eq!(popout_vp.zoom_hud_state(), None);

        // Shared HUD formatting parity across both surfaces.
        let mut stage_zoom = StreamZoomState::default();
        let mut popout_zoom = StreamZoomState::default();
        assert!(stage_zoom.zoom_at_steps(4.0, 500.0, 400.0, (1920, 1080), 1000.0, 800.0));
        assert!(popout_zoom.zoom_at_steps(4.0, 500.0, 400.0, (1920, 1080), 1000.0, 800.0));
        assert_eq!(stage_zoom.hud_state(), popout_zoom.hud_state());
        assert_eq!(
            stage_zoom
                .hud_state()
                .map(|h| (h.label(), h.show_reset_button())),
            Some(("180%".to_owned(), true))
        );
        let stage_gen = stage_zoom.reset_zoom().unwrap();
        let popout_gen = popout_zoom.reset_zoom().unwrap();
        assert_eq!(stage_zoom.hud_state(), Some(StreamZoomHudState::ResetFlash));
        assert_eq!(
            popout_zoom.hud_state(),
            Some(StreamZoomHudState::ResetFlash)
        );
        assert_eq!(stage_zoom.hud_state().unwrap().label(), "100%");
        assert!(!stage_zoom.hud_state().unwrap().show_reset_button());
        assert!(stage_zoom.expire_reset_flash(stage_gen));
        assert!(popout_zoom.expire_reset_flash(popout_gen));
        assert_eq!(stage_zoom.hud_state(), None);
        assert_eq!(popout_zoom.hud_state(), None);

        // CallStage offsets HUD above fullscreen bottom chrome when visible, and sits at SPACE_2 otherwise.
        assert_eq!(
            call_stage_zoom_hud_bottom_offset(false, false),
            spacing::SPACE_2
        );
        assert_eq!(
            call_stage_zoom_hud_bottom_offset(true, false),
            spacing::SPACE_2
        );
        assert!(call_stage_zoom_hud_bottom_offset(true, true) > 44.0);
    }
}
