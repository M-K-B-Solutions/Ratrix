//! Shared cursor-anchored screenshare zoom (100%–400%), clamped drag-pan,
//! generation-guarded `100%` reset flash state machine, and monochrome Zoom HUD pill
//! used consistently across both Call Stage and Stream Pop-Out.

use std::time::Duration;

use gpui::{
    div, prelude::*, px, AnyElement, App, FontWeight, MouseButton, ScrollEvent, SharedString,
    Window,
};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    style::{mono_ghost_button, mono_rgb, mono_rgba},
    views::video_viewport::{compute_display_rect, RectF},
};

/// Minimum allowed stream zoom factor (`100%`).
pub const STREAM_MIN_ZOOM: f32 = 1.0;
/// Maximum allowed stream zoom factor (`400%`).
pub const STREAM_MAX_ZOOM: f32 = 4.0;
/// Default unzoomed stream factor (`100%`).
pub const STREAM_DEFAULT_ZOOM: f32 = 1.0;
/// Zoom increment per discrete mouse-wheel notch (`20%`).
pub const STREAM_ZOOM_STEP: f32 = 0.2;
/// Pixel delta corresponding to one discrete zoom step for smooth-scroll inputs.
pub const STREAM_WHEEL_STEP_PX: f32 = 20.0;
/// Duration of the brief `100%` HUD flash shown after resetting zoom back to `100%`.
pub const STREAM_ZOOM_RESET_FLASH_DURATION: Duration = Duration::from_secs(1);
/// Relative aspect-ratio delta threshold above which mid-stream frame changes auto-reset zoom.
/// Tolerates adaptive-bitrate scaling of the same aspect ratio (e.g. 1080p -> 720p -> 360p)
/// while catching real layout switches (`16:9` -> `4:3`, `16:10`, or portrait window resize).
pub const STREAM_ASPECT_RATIO_RESET_TOLERANCE: f32 = 0.02;

/// Event emitted by `VideoViewport` ONLY when zoom/HUD state visibly changes (never on
/// steady-state 60 FPS video frame ticks), keeping parent views at zero idle/playback overhead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamZoomEvent {
    HudChanged,
}

/// Visible state of the monochrome Zoom HUD pill rendered over the video canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamZoomHudState {
    /// Active zoom above `100%`: shows `<PCT>%` plus clickable `[RESET]`.
    Zoomed { percent: u32 },
    /// Brief `~1 s` confirmation flash after resetting back to `100%`: shows `100%` only.
    ResetFlash,
}

impl StreamZoomHudState {
    /// Formats the tabular-mono percentage readout shown in the HUD pill.
    pub fn label(&self) -> String {
        match *self {
            Self::Zoomed { percent } => format!("{percent}%"),
            Self::ResetFlash => "100%".to_owned(),
        }
    }

    /// Returns `true` when the clickable `[RESET]` button should be rendered beside the readout.
    #[inline]
    pub const fn show_reset_button(&self) -> bool {
        matches!(self, Self::Zoomed { .. })
    }
}

/// Converts a GPUI `ScrollEvent` into signed zoom steps (`+1.0` = one `+20%` step in,
/// `-1.0` = one `-20%` step out) using `ScrollDelta::pixel_delta`, matching `lightbox.rs`'s
/// exact Wayland/X11/Windows wheel-delta conversion and sign handling.
pub fn scroll_event_zoom_steps(ev: &ScrollEvent) -> f32 {
    let dy = f32::from(ev.delta.pixel_delta(px(STREAM_WHEEL_STEP_PX)).y);
    if !dy.is_finite() || dy.abs() <= f32::EPSILON {
        0.0
    } else {
        (dy / STREAM_WHEEL_STEP_PX).clamp(-5.0, 5.0)
    }
}

/// Clamps pan offsets strictly to the rendered video frame edges so the viewer can never drag
/// into empty letterbox/pillarbox black margin space.
pub fn clamp_stream_pan(
    pan_x: f32,
    pan_y: f32,
    zoom: f32,
    base_w: f32,
    base_h: f32,
    viewport_w: f32,
    viewport_h: f32,
) -> (f32, f32) {
    let z = if zoom.is_finite() {
        zoom.clamp(STREAM_MIN_ZOOM, STREAM_MAX_ZOOM)
    } else {
        STREAM_DEFAULT_ZOOM
    };
    let bw = if base_w.is_finite() {
        base_w.max(0.0)
    } else {
        0.0
    };
    let bh = if base_h.is_finite() {
        base_h.max(0.0)
    } else {
        0.0
    };
    let vw = if viewport_w.is_finite() {
        viewport_w.max(0.0)
    } else {
        0.0
    };
    let vh = if viewport_h.is_finite() {
        viewport_h.max(0.0)
    } else {
        0.0
    };

    let max_pan_x = ((bw * z - vw) * 0.5).max(0.0);
    let max_pan_y = ((bh * z - vh) * 0.5).max(0.0);
    let px = if pan_x.is_finite() {
        pan_x.clamp(-max_pan_x, max_pan_x)
    } else {
        0.0
    };
    let py = if pan_y.is_finite() {
        pan_y.clamp(-max_pan_y, max_pan_y)
    } else {
        0.0
    };
    (px, py)
}

/// Computes the display rectangle of a video frame inside `container` with zoom and clamped pan.
///
/// At `zoom == 1.0`, delegates directly to [`compute_display_rect`] with zero extra math.
pub fn compute_zoomed_display_rect(
    container: RectF,
    content_w: u32,
    content_h: u32,
    zoom: f32,
    pan_x: f32,
    pan_y: f32,
) -> RectF {
    let base = compute_display_rect(container, content_w, content_h);
    if !zoom.is_finite() || zoom <= STREAM_MIN_ZOOM + 0.0001 {
        return base;
    }
    let z = zoom.clamp(STREAM_MIN_ZOOM, STREAM_MAX_ZOOM);
    let (clamped_x, clamped_y) =
        clamp_stream_pan(pan_x, pan_y, z, base.w, base.h, container.w, container.h);
    let scaled_w = base.w * z;
    let scaled_h = base.h * z;
    let center_x = container.x + container.w * 0.5 + clamped_x;
    let center_y = container.y + container.h * 0.5 + clamped_y;
    RectF {
        x: center_x - scaled_w * 0.5,
        y: center_y - scaled_h * 0.5,
        w: scaled_w,
        h: scaled_h,
    }
}

/// Returns `true` when the aspect ratio changed significantly between `prev` and `next` frame
/// dimensions (exceeding [`STREAM_ASPECT_RATIO_RESET_TOLERANCE`]).
pub fn aspect_ratio_changed(prev: (u32, u32), next: (u32, u32)) -> bool {
    if prev.0 == 0 || prev.1 == 0 || next.0 == 0 || next.1 == 0 {
        return false;
    }
    if prev == next {
        return false;
    }
    let prev_ar = prev.0 as f32 / prev.1 as f32;
    let next_ar = next.0 as f32 / next.1 as f32;
    let rel_diff = (next_ar - prev_ar).abs() / prev_ar.max(f32::EPSILON);
    rel_diff > STREAM_ASPECT_RATIO_RESET_TOLERANCE
}

/// Pure zoom/pan/drag and reset-flash state machine shared by `CallStage` and `StreamPopout`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamZoomState {
    zoom: f32,
    pan_x: f32,
    pan_y: f32,
    dragging: bool,
    drag_anchor_x: f32,
    drag_anchor_y: f32,
    drag_start_pan_x: f32,
    drag_start_pan_y: f32,
    flash_generation: u64,
    reset_flash_visible: bool,
    last_content_dims: Option<(u32, u32)>,
}

impl Default for StreamZoomState {
    fn default() -> Self {
        Self {
            zoom: STREAM_DEFAULT_ZOOM,
            pan_x: 0.0,
            pan_y: 0.0,
            dragging: false,
            drag_anchor_x: 0.0,
            drag_anchor_y: 0.0,
            drag_start_pan_x: 0.0,
            drag_start_pan_y: 0.0,
            flash_generation: 0,
            reset_flash_visible: false,
            last_content_dims: None,
        }
    }
}

impl StreamZoomState {
    #[inline]
    pub const fn zoom(&self) -> f32 {
        self.zoom
    }

    #[inline]
    pub const fn pan(&self) -> (f32, f32) {
        (self.pan_x, self.pan_y)
    }

    #[inline]
    pub fn is_zoomed(&self) -> bool {
        self.zoom > STREAM_MIN_ZOOM + 0.0001
    }

    #[inline]
    pub const fn is_dragging(&self) -> bool {
        self.dragging
    }

    #[inline]
    pub const fn flash_generation(&self) -> u64 {
        self.flash_generation
    }

    #[inline]
    pub const fn is_reset_flash_visible(&self) -> bool {
        self.reset_flash_visible
    }

    #[inline]
    pub fn zoom_percent(&self) -> u32 {
        (self.zoom.clamp(STREAM_MIN_ZOOM, STREAM_MAX_ZOOM) * 100.0).round() as u32
    }

    /// Returns the HUD pill state to display, or `None` when idle at `100%`.
    #[inline]
    pub fn hud_state(&self) -> Option<StreamZoomHudState> {
        if self.is_zoomed() {
            Some(StreamZoomHudState::Zoomed {
                percent: self.zoom_percent(),
            })
        } else if self.reset_flash_visible {
            Some(StreamZoomHudState::ResetFlash)
        } else {
            None
        }
    }

    /// Applies cursor-anchored zoom in signed `STREAM_ZOOM_STEP` (`0.2` / `20%`) steps.
    /// `cursor_x` / `cursor_y` are measured relative to the video canvas top-left corner.
    pub fn zoom_at_steps(
        &mut self,
        steps: f32,
        cursor_x: f32,
        cursor_y: f32,
        content_dims: (u32, u32),
        canvas_w: f32,
        canvas_h: f32,
    ) -> bool {
        if !steps.is_finite() || steps.abs() <= f32::EPSILON {
            return false;
        }
        if content_dims.0 == 0 || content_dims.1 == 0 || canvas_w <= 0.0 || canvas_h <= 0.0 {
            return false;
        }

        let old_zoom = if self.zoom.is_finite() {
            self.zoom.clamp(STREAM_MIN_ZOOM, STREAM_MAX_ZOOM)
        } else {
            STREAM_DEFAULT_ZOOM
        };
        let raw_next =
            (old_zoom + steps * STREAM_ZOOM_STEP).clamp(STREAM_MIN_ZOOM, STREAM_MAX_ZOOM);
        // Snap discrete integer-step wheel notches cleanly to exact 20% increments (no float drift),
        // while allowing small smooth-scroll pixel increments to leave 100% cleanly without
        // snapping back to `STREAM_MIN_ZOOM`.
        let new_zoom = if (steps - steps.round()).abs() < 0.001 {
            ((raw_next / STREAM_ZOOM_STEP).round() * STREAM_ZOOM_STEP)
                .clamp(STREAM_MIN_ZOOM, STREAM_MAX_ZOOM)
        } else if steps < 0.0 && raw_next <= STREAM_MIN_ZOOM + 0.001 {
            STREAM_MIN_ZOOM
        } else if steps > 0.0 && raw_next >= STREAM_MAX_ZOOM - 0.001 {
            STREAM_MAX_ZOOM
        } else {
            raw_next
        };

        if (new_zoom - old_zoom).abs() <= 0.0001 {
            return false;
        }

        let (next_pan_x, next_pan_y) = if new_zoom <= STREAM_MIN_ZOOM + 0.0001 {
            self.dragging = false;
            (0.0, 0.0)
        } else {
            let base = compute_display_rect(
                RectF {
                    x: 0.0,
                    y: 0.0,
                    w: canvas_w,
                    h: canvas_h,
                },
                content_dims.0,
                content_dims.1,
            );
            let rel_x = if cursor_x.is_finite() {
                cursor_x - canvas_w * 0.5
            } else {
                0.0
            };
            let rel_y = if cursor_y.is_finite() {
                cursor_y - canvas_h * 0.5
            } else {
                0.0
            };
            let ratio = new_zoom / old_zoom;
            let raw_pan_x = rel_x - (rel_x - self.pan_x) * ratio;
            let raw_pan_y = rel_y - (rel_y - self.pan_y) * ratio;
            clamp_stream_pan(
                raw_pan_x, raw_pan_y, new_zoom, base.w, base.h, canvas_w, canvas_h,
            )
        };

        let had_flash = self.reset_flash_visible;
        if had_flash {
            self.reset_flash_visible = false;
            self.flash_generation = self.flash_generation.wrapping_add(1);
        }

        let changed = (new_zoom - self.zoom).abs() > 0.0001
            || (next_pan_x - self.pan_x).abs() > 0.01
            || (next_pan_y - self.pan_y).abs() > 0.01
            || had_flash;
        self.zoom = new_zoom;
        self.pan_x = next_pan_x;
        self.pan_y = next_pan_y;
        changed
    }

    /// Convenience wrapper accepting a vertical scroll pixel delta (`+20.0` = one `+20%` notch).
    pub fn zoom_at_delta_px(
        &mut self,
        delta_y_px: f32,
        cursor_x: f32,
        cursor_y: f32,
        content_dims: (u32, u32),
        canvas_w: f32,
        canvas_h: f32,
    ) -> bool {
        if !delta_y_px.is_finite() || delta_y_px.abs() <= f32::EPSILON {
            return false;
        }
        self.zoom_at_steps(
            delta_y_px / STREAM_WHEEL_STEP_PX,
            cursor_x,
            cursor_y,
            content_dims,
            canvas_w,
            canvas_h,
        )
    }

    /// Starts a left-button pan drag only when zoomed (`zoom > 1.0`).
    pub fn start_drag(&mut self, pointer_x: f32, pointer_y: f32) -> bool {
        if !self.is_zoomed() {
            return false;
        }
        self.dragging = true;
        self.drag_anchor_x = if pointer_x.is_finite() {
            pointer_x
        } else {
            0.0
        };
        self.drag_anchor_y = if pointer_y.is_finite() {
            pointer_y
        } else {
            0.0
        };
        self.drag_start_pan_x = self.pan_x;
        self.drag_start_pan_y = self.pan_y;
        true
    }

    /// Updates pan offsets during an active drag, clamped strictly to the rendered video bounds.
    pub fn update_drag(
        &mut self,
        pointer_x: f32,
        pointer_y: f32,
        content_dims: (u32, u32),
        canvas_w: f32,
        canvas_h: f32,
    ) -> bool {
        if !self.dragging || !self.is_zoomed() {
            return false;
        }
        if content_dims.0 == 0 || content_dims.1 == 0 || canvas_w <= 0.0 || canvas_h <= 0.0 {
            return false;
        }
        let px_cur = if pointer_x.is_finite() {
            pointer_x
        } else {
            self.drag_anchor_x
        };
        let py_cur = if pointer_y.is_finite() {
            pointer_y
        } else {
            self.drag_anchor_y
        };
        let base = compute_display_rect(
            RectF {
                x: 0.0,
                y: 0.0,
                w: canvas_w,
                h: canvas_h,
            },
            content_dims.0,
            content_dims.1,
        );
        let raw_x = self.drag_start_pan_x + (px_cur - self.drag_anchor_x);
        let raw_y = self.drag_start_pan_y + (py_cur - self.drag_anchor_y);
        let (next_x, next_y) =
            clamp_stream_pan(raw_x, raw_y, self.zoom, base.w, base.h, canvas_w, canvas_h);
        let changed = (next_x - self.pan_x).abs() > 0.01 || (next_y - self.pan_y).abs() > 0.01;
        self.pan_x = next_x;
        self.pan_y = next_y;
        changed
    }

    /// Ends any active pan drag. Returns `true` if a drag was active.
    pub fn finish_drag(&mut self) -> bool {
        if self.dragging {
            self.dragging = false;
            true
        } else {
            false
        }
    }

    /// Resets zoom to `100%` and pan to `(0, 0)`, activating the brief `100%` HUD flash.
    ///
    /// Returns `Some(generation)` when state changed and the caller should arm a single-owner
    /// one-shot [`STREAM_ZOOM_RESET_FLASH_DURATION`] timer guarded by `generation`.
    /// Returns `None` when already at `100%` centered (zero timer / zero wakeup).
    pub fn reset_zoom(&mut self) -> Option<u64> {
        let was_active =
            self.is_zoomed() || self.pan_x.abs() > 0.01 || self.pan_y.abs() > 0.01 || self.dragging;
        if !was_active {
            return None;
        }
        self.zoom = STREAM_DEFAULT_ZOOM;
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        self.dragging = false;
        self.flash_generation = self.flash_generation.wrapping_add(1);
        self.reset_flash_visible = true;
        Some(self.flash_generation)
    }

    /// Completes the one-shot `100%` HUD flash only when `generation` matches the active flash.
    /// Returns `true` if the HUD transitioned from visible to hidden.
    pub fn expire_reset_flash(&mut self, generation: u64) -> bool {
        if self.reset_flash_visible && self.flash_generation == generation {
            self.reset_flash_visible = false;
            true
        } else {
            false
        }
    }

    /// Silently resets zoom, pan, drag, and cancels any `100%` flash (used for auto-reset
    /// hygiene on stream switch, stream end, pop-out/dock-back, and aspect-ratio changes).
    /// Returns `true` if any visible zoom or flash state changed.
    pub fn reset_silent(&mut self) -> bool {
        let changed = self.is_zoomed()
            || self.pan_x.abs() > 0.01
            || self.pan_y.abs() > 0.01
            || self.dragging
            || self.reset_flash_visible;
        self.zoom = STREAM_DEFAULT_ZOOM;
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        self.dragging = false;
        self.reset_flash_visible = false;
        self.flash_generation = self.flash_generation.wrapping_add(1);
        changed
    }

    /// Auto-reset hook for stream attach/switch/clear/end/handoff. Clears tracked frame
    /// dimensions and silently resets zoom/pan/flash.
    pub fn on_stream_reset(&mut self) -> bool {
        self.last_content_dims = None;
        self.reset_silent()
    }

    /// Tracks incoming video frame dimensions and silently resets zoom/pan/flash when the
    /// stream's aspect ratio changes mid-stream (e.g. `16:9` -> `4:3` or portrait resize).
    pub fn on_frame_dimensions(&mut self, width: u32, height: u32) -> bool {
        if width == 0 || height == 0 {
            return false;
        }
        let next = (width, height);
        let prev = self.last_content_dims.replace(next);
        if let Some(prev_dims) = prev {
            if aspect_ratio_changed(prev_dims, next) {
                return self.reset_silent();
            }
        }
        false
    }
}

/// Renders the sharp-edged (`0px` radius) monochrome Zoom HUD pill in the bottom-right corner
/// of a video canvas.
///
/// `bottom_offset_px` keeps the pill clear of fullscreen bottom auto-hide chrome in `CallStage`
/// while sitting cleanly at `SPACE_2` in normal Call Stage and `StreamPopout` (where `[DOCK BACK]`
/// sits top-right).
pub fn render_stream_zoom_hud(
    id_prefix: &'static str,
    hud: StreamZoomHudState,
    bottom_offset_px: f32,
    on_reset: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let pill_id = SharedString::from(format!("{id_prefix}-zoom-hud"));
    let reset_id = SharedString::from(format!("{id_prefix}-zoom-reset-btn"));
    let label = hud.label();

    div()
        .id(pill_id)
        .absolute()
        .bottom(px(bottom_offset_px))
        .right(px(spacing::SPACE_2))
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_MICRO))
        .bg(mono_rgba(palette::BG_VOID, 0xD8))
        .border_1()
        .border_color(mono_rgb(palette::BORDER_STRONG))
        .flex()
        .items_center()
        .gap(px(spacing::SPACE_2))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Middle, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_2XS))
                .line_height(px(typography::TEXT_XS))
                .font_weight(FontWeight::BOLD)
                .text_color(mono_rgb(palette::PURE_WHITE))
                .child(SharedString::from(label)),
        )
        .when(hud.show_reset_button(), |pill| {
            pill.child(
                mono_ghost_button(reset_id, "[RESET]")
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .px(px(4.0))
                    .py(px(1.0))
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        cx.stop_propagation();
                        on_reset(window, cx);
                    }),
            )
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_anchored_scroll_zoom_clamps_100_to_400_in_20_percent_steps() {
        let canvas_w = 1000.0;
        let canvas_h = 800.0;
        let dims = (1920, 1080); // 16:9 -> base = 1000 x 562.5
        let mut state = StreamZoomState::default();
        assert_eq!(state.zoom_percent(), 100);
        assert!(!state.is_zoomed());
        assert_eq!(state.hud_state(), None);

        // Scrolling out at 100% is a no-op (clamped at 1.0).
        assert!(!state.zoom_at_steps(-1.0, 500.0, 400.0, dims, canvas_w, canvas_h));
        assert_eq!(state.zoom_percent(), 100);

        // Single notch in -> exact 120% (1.2x), anchored at off-center cursor.
        let cursor_x = 800.0;
        let cursor_y = 300.0;
        let rel_x = cursor_x - canvas_w * 0.5;
        let frame_x_before = (rel_x - state.pan().0) / state.zoom();
        assert!(state.zoom_at_steps(1.0, cursor_x, cursor_y, dims, canvas_w, canvas_h));
        assert_eq!(state.zoom_percent(), 120);
        assert_eq!(
            state.hud_state(),
            Some(StreamZoomHudState::Zoomed { percent: 120 })
        );
        // Horizontal axis already fills canvas at 1.0x, so cursor X stays pinned cleanly.
        let frame_x_after = (rel_x - state.pan().0) / state.zoom();
        assert!((frame_x_before - frame_x_after).abs() < 0.05);

        // Zoom in step-by-step all the way to 400%: 140, 160, ..., 400.
        for expected_pct in (140..=400).step_by(20) {
            assert!(state.zoom_at_steps(1.0, cursor_x, cursor_y, dims, canvas_w, canvas_h));
            assert_eq!(state.zoom_percent(), expected_pct);
        }

        // Beyond 400% clamps cleanly as a no-op.
        assert!(!state.zoom_at_steps(1.0, cursor_x, cursor_y, dims, canvas_w, canvas_h));
        assert_eq!(state.zoom_percent(), 400);

        // Zoom out back to 100% snaps pan cleanly to (0, 0).
        for _ in 0..15 {
            state.zoom_at_steps(-1.0, cursor_x, cursor_y, dims, canvas_w, canvas_h);
        }
        assert_eq!(state.zoom_percent(), 100);
        assert_eq!(state.pan(), (0.0, 0.0));
        assert!(!state.is_zoomed());

        // Zero / non-finite deltas are no-ops.
        assert!(!state.zoom_at_delta_px(0.0, cursor_x, cursor_y, dims, canvas_w, canvas_h));
        assert!(!state.zoom_at_delta_px(f32::NAN, cursor_x, cursor_y, dims, canvas_w, canvas_h));
    }

    #[test]
    fn drag_pan_clamps_to_rendered_frame_edges_across_16_9_ultrawide_and_portrait() {
        let canvas = RectF {
            x: 0.0,
            y: 0.0,
            w: 1000.0,
            h: 800.0,
        };

        // 1. 16:9 (1920x1080) inside 1000x800 -> base = 1000 x 562.5.
        //    At 2.0x -> scaled = 2000 x 1125 -> max_pan = (500.0, 162.5).
        let mut s16_9 = StreamZoomState::default();
        assert!(!s16_9.start_drag(100.0, 100.0)); // cannot drag at 100%
        assert!(s16_9.zoom_at_steps(5.0, 500.0, 400.0, (1920, 1080), canvas.w, canvas.h));
        assert_eq!(s16_9.zoom_percent(), 200);
        assert!(s16_9.start_drag(100.0, 100.0));
        assert!(s16_9.update_drag(5000.0, -5000.0, (1920, 1080), canvas.w, canvas.h));
        assert!((s16_9.pan().0 - 500.0).abs() < 0.01);
        assert!((s16_9.pan().1 - (-162.5)).abs() < 0.01);
        let disp = compute_zoomed_display_rect(
            canvas,
            1920,
            1080,
            s16_9.zoom(),
            s16_9.pan().0,
            s16_9.pan().1,
        );
        // Left edge flush with canvas left (no left black margin leak); bottom edge flush with canvas bottom.
        assert!((disp.x - canvas.x).abs() < 0.01);
        assert!((disp.y + disp.h - (canvas.y + canvas.h)).abs() < 0.01);

        // 2. Ultrawide 21:9 (2560x1080) inside 1000x800 -> base = 1000 x 421.875.
        //    At 1.6x -> scaled = 1600 x 675 (< 800h) -> vertical pan MUST stay 0.0 (zero letterbox leak).
        let mut s21_9 = StreamZoomState::default();
        assert!(s21_9.zoom_at_steps(3.0, 500.0, 400.0, (2560, 1080), canvas.w, canvas.h));
        assert_eq!(s21_9.zoom_percent(), 160);
        assert!(s21_9.start_drag(0.0, 0.0));
        assert!(s21_9.update_drag(-2000.0, 2000.0, (2560, 1080), canvas.w, canvas.h));
        assert!((s21_9.pan().0 - (-300.0)).abs() < 0.01);
        assert_eq!(s21_9.pan().1, 0.0);

        // 3. Portrait 9:16 (720x1280) inside 1000x800 -> base = 450 x 800.
        //    At 1.6x -> scaled = 720 (< 1000w) x 1280 -> horizontal pan MUST stay 0.0 (zero pillarbox leak).
        let mut s_portrait = StreamZoomState::default();
        assert!(s_portrait.zoom_at_steps(3.0, 500.0, 400.0, (720, 1280), canvas.w, canvas.h));
        assert_eq!(s_portrait.zoom_percent(), 160);
        assert!(s_portrait.start_drag(0.0, 0.0));
        assert!(s_portrait.update_drag(2000.0, -2000.0, (720, 1280), canvas.w, canvas.h));
        assert_eq!(s_portrait.pan().0, 0.0);
        assert!((s_portrait.pan().1 - (-240.0)).abs() < 0.01);
        assert!(s_portrait.finish_drag());
        assert!(!s_portrait.is_dragging());
    }

    #[test]
    fn reset_zoom_and_generation_guarded_100_percent_flash_state_machine() {
        let mut state = StreamZoomState::default();

        // Reset at 100% is a no-op and spawns no flash timer.
        assert_eq!(state.reset_zoom(), None);
        assert_eq!(state.hud_state(), None);

        // Zoom in to 180%, drag slightly, then reset -> 100%, (0, 0), ResetFlash with generation.
        assert!(state.zoom_at_steps(4.0, 700.0, 300.0, (1920, 1080), 1000.0, 800.0));
        assert_eq!(state.zoom_percent(), 180);
        let gen1 = state.reset_zoom().expect("reset should arm flash timer");
        assert_eq!(state.zoom_percent(), 100);
        assert_eq!(state.pan(), (0.0, 0.0));
        assert!(!state.is_dragging());
        assert_eq!(state.hud_state(), Some(StreamZoomHudState::ResetFlash));
        assert_eq!(state.hud_state().unwrap().label(), "100%");
        assert!(!state.hud_state().unwrap().show_reset_button());

        // Stale timer generation cannot clear the active flash.
        assert!(!state.expire_reset_flash(gen1.wrapping_sub(1)));
        assert_eq!(state.hud_state(), Some(StreamZoomHudState::ResetFlash));

        // Zooming again before flash expires cancels flash and bumps generation.
        assert!(state.zoom_at_steps(1.0, 500.0, 400.0, (1920, 1080), 1000.0, 800.0));
        assert_eq!(
            state.hud_state(),
            Some(StreamZoomHudState::Zoomed { percent: 120 })
        );
        assert!(!state.expire_reset_flash(gen1));

        // Reset again -> new generation gen2 -> matching expiry clears HUD cleanly.
        let gen2 = state.reset_zoom().expect("second reset should arm flash");
        assert_ne!(gen1, gen2);
        assert_eq!(state.hud_state(), Some(StreamZoomHudState::ResetFlash));
        assert!(state.expire_reset_flash(gen2));
        assert_eq!(state.hud_state(), None);
    }

    #[test]
    fn auto_reset_triggers_on_stream_reset_and_aspect_ratio_change_only() {
        let mut state = StreamZoomState::default();
        assert!(!state.on_frame_dimensions(1920, 1080));
        assert!(state.zoom_at_steps(5.0, 600.0, 350.0, (1920, 1080), 1000.0, 800.0));
        assert_eq!(state.zoom_percent(), 200);

        // Adaptive bitrate scaling within same 16:9 aspect ratio (1080p -> 720p -> 360p) preserves zoom!
        assert!(!state.on_frame_dimensions(1280, 720));
        assert_eq!(state.zoom_percent(), 200);
        assert!(!state.on_frame_dimensions(640, 360));
        assert_eq!(state.zoom_percent(), 200);

        // Real aspect-ratio change (16:9 -> 4:3) auto-resets zoom/pan silently with no flash.
        assert!(state.on_frame_dimensions(1024, 768));
        assert_eq!(state.zoom_percent(), 100);
        assert_eq!(state.pan(), (0.0, 0.0));
        assert_eq!(state.hud_state(), None);

        // Portrait window resize (4:3 -> 9:16) also auto-resets zoom/pan.
        assert!(state.zoom_at_steps(3.0, 500.0, 400.0, (1024, 768), 1000.0, 800.0));
        assert!(state.on_frame_dimensions(720, 1280));
        assert_eq!(state.zoom_percent(), 100);
        assert_eq!(state.hud_state(), None);

        // Stream switch/end cancels an active 100% reset flash as well.
        assert!(state.zoom_at_steps(2.0, 500.0, 400.0, (720, 1280), 1000.0, 800.0));
        let gen = state.reset_zoom().unwrap();
        assert_eq!(state.hud_state(), Some(StreamZoomHudState::ResetFlash));
        assert!(state.on_stream_reset());
        assert_eq!(state.hud_state(), None);
        assert!(!state.expire_reset_flash(gen));
    }

    #[test]
    fn zoomed_display_rect_at_100_percent_matches_exact_fit_geometry() {
        let container = RectF {
            x: 120.0,
            y: 44.0,
            w: 1280.0,
            h: 720.0,
        };
        let base = compute_display_rect(container, 1920, 1080);
        let zoomed_1x = compute_zoomed_display_rect(container, 1920, 1080, 1.0, 99.0, -55.0);
        assert_eq!(zoomed_1x, base);
    }

    #[test]
    fn scroll_event_zoom_steps_matches_lightbox_lines_and_pixels_and_smooth_scroll_leaves_100() {
        use gpui::{point, ScrollDelta};

        // Discrete mouse-wheel notch (Wayland/X11/Windows: +3.0 lines up, -3.0 lines down).
        let up_lines = ScrollEvent {
            delta: ScrollDelta::Lines(point(0.0, 3.0)),
            ..Default::default()
        };
        let down_lines = ScrollEvent {
            delta: ScrollDelta::Lines(point(0.0, -3.0)),
            ..Default::default()
        };
        assert!((scroll_event_zoom_steps(&up_lines) - 3.0).abs() < 0.001);
        assert!((scroll_event_zoom_steps(&down_lines) + 3.0).abs() < 0.001);

        // Single-line discrete delta -> exact +1.0 step.
        let one_line = ScrollEvent {
            delta: ScrollDelta::Lines(point(0.0, 1.0)),
            ..Default::default()
        };
        assert!((scroll_event_zoom_steps(&one_line) - 1.0).abs() < 0.001);

        // High-res Wayland AxisValue120 fractional line delta -> proportional fractional step.
        let hires_line = ScrollEvent {
            delta: ScrollDelta::Lines(point(0.0, 0.375)),
            ..Default::default()
        };
        assert!((scroll_event_zoom_steps(&hires_line) - 0.375).abs() < 0.001);

        // Continuous pixel scroll (touchpad / Wayland smooth wheel) scales by STREAM_WHEEL_STEP_PX.
        let px_up = ScrollEvent {
            delta: ScrollDelta::Pixels(point(px(0.0), px(20.0))),
            ..Default::default()
        };
        let px_down = ScrollEvent {
            delta: ScrollDelta::Pixels(point(px(0.0), px(-10.0))),
            ..Default::default()
        };
        assert!((scroll_event_zoom_steps(&px_up) - 1.0).abs() < 0.001);
        assert!((scroll_event_zoom_steps(&px_down) + 0.5).abs() < 0.001);

        // Zero / non-finite deltas yield 0.0; extreme deltas clamp to [-5.0, 5.0].
        let zero_px = ScrollEvent {
            delta: ScrollDelta::Pixels(point(px(0.0), px(0.0))),
            ..Default::default()
        };
        let nan_lines = ScrollEvent {
            delta: ScrollDelta::Lines(point(0.0, f32::NAN)),
            ..Default::default()
        };
        let huge_px = ScrollEvent {
            delta: ScrollDelta::Pixels(point(px(0.0), px(999.0))),
            ..Default::default()
        };
        assert_eq!(scroll_event_zoom_steps(&zero_px), 0.0);
        assert_eq!(scroll_event_zoom_steps(&nan_lines), 0.0);
        assert_eq!(scroll_event_zoom_steps(&huge_px), 5.0);

        // Regression: tiny positive smooth-scroll pixel deltas at 100% (raw_next <= 1.001) must
        // advance zoom instead of snapping back to 1.0 and trapping the user at 100%.
        let tiny_px = ScrollEvent {
            delta: ScrollDelta::Pixels(point(px(0.0), px(0.08))),
            ..Default::default()
        };
        let tiny_steps = scroll_event_zoom_steps(&tiny_px);
        assert!(tiny_steps > 0.0 && tiny_steps < 0.01);
        let mut state = StreamZoomState::default();
        assert!(state.zoom_at_steps(tiny_steps, 500.0, 400.0, (1920, 1080), 1000.0, 800.0));
        assert!(state.is_zoomed());
        assert!(state.hud_state().is_some());

        // Scrolling back out with a tiny negative delta near 100% still snaps cleanly to 100%.
        assert!(state.zoom_at_steps(-tiny_steps, 500.0, 400.0, (1920, 1080), 1000.0, 800.0));
        assert!(!state.is_zoomed());
        assert_eq!(state.zoom_percent(), 100);
        assert_eq!(state.hud_state(), None);
    }
}
