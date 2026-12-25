//! Standalone pop-out remote screenshare window, right-click context menu, and
//! cross-OS `Keep Always on Top` capability gating (`SPEC.md` §4.4).

use std::sync::Arc;

use gpui::{
    div, prelude::*, px, App, Context, Entity, FocusHandle, Focusable, FontWeight, KeyDownEvent,
    MouseButton, MouseDownEvent, SharedString, Window,
};
use ratrix_theme::{palette, spacing, typography};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::{
    rtc_bridge::{RtcViewBridge, UiAudioStreamKind, UiRtcState},
    style::{mono_ghost_button, mono_hairline_h, mono_rgb},
    views::{
        call_stage::clamp_context_menu_position,
        participant_mixer::render_participant_stream_control_row,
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
    always_on_top: bool,
    always_on_top_support: AlwaysOnTopSupport,
    always_on_top_fn: Option<WindowAlwaysOnTopFn>,
    always_on_top_error: Option<String>,
    context_menu_pos: Option<(f32, f32)>,
    hovering_canvas: bool,
    focus_handle: FocusHandle,
    pub(crate) _subscriptions: Vec<gpui::Subscription>,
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
        Self {
            stream_key,
            display_name,
            video_viewport,
            rtc_state,
            rtc_bridge,
            // Always starts OFF per pop-out window.
            always_on_top: false,
            always_on_top_support,
            always_on_top_fn,
            always_on_top_error: None,
            context_menu_pos: None,
            hovering_canvas: false,
            focus_handle: cx.focus_handle(),
            _subscriptions: Vec::new(),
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
        self.video_viewport.update(cx, |vp, cx| {
            vp.clear_stream(window, cx);
        });
    }

    pub fn open_context_menu(&mut self, x: f32, y: f32, cx: &mut Context<Self>) {
        self.context_menu_pos = Some((x, y));
        cx.notify();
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
                                        .on_click(|_, _, cx| {
                                            // GPUI cannot update (or close) a window while it is
                                            // dispatching an event to it, so wait until it is done.
                                            cx.defer(crate::shell::dock_back_popout_window);
                                        }),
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
        let menu_overlay = self.render_context_menu(window, cx);
        let show_hover_dock = self.hovering_canvas && self.context_menu_pos.is_none();

        div()
            .id("stream-popout-root")
            .key_context("StreamPopout")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .bg(mono_rgb(palette::BG_VOID))
            .overflow_hidden()
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if this.hovering_canvas != *hovered {
                    this.hovering_canvas = *hovered;
                    cx.notify();
                }
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" && this.close_context_menu(cx) {
                    cx.stop_propagation();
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
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                    cx.defer(crate::shell::dock_back_popout_window);
                                }),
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
}
