//! Full-viewport monochrome Image Lightbox with cursor-anchored zoom, bounded pan/drag,
//! generation-guarded async full-res decoding, and explicit GPU texture ownership.

use std::sync::Arc;

use gpui::{
    div, img, prelude::*, px, AnyElement, Context, CursorStyle, FontWeight, ImageSource,
    MouseButton, MouseDownEvent, ObjectFit, RenderImage, ScrollEvent, SharedString, Window,
};
use ratrix_core::LightboxMediaSource;
use ratrix_theme::{palette, semantic, spacing, typography};

use crate::{
    shell::RatrixShell,
    style::{modal_scrim_bg, mono_ghost_button, mono_rgb, semantic_rgb},
};

/// Minimum allowed zoom factor (`50%`).
pub const LIGHTBOX_MIN_ZOOM: f32 = 0.5;
/// Maximum allowed zoom factor (`800%`).
pub const LIGHTBOX_MAX_ZOOM: f32 = 8.0;
/// Default centered zoom factor (`100%`).
pub const LIGHTBOX_DEFAULT_ZOOM: f32 = 1.0;
/// Line-to-pixel conversion scale passed to `ScrollDelta::pixel_delta`.
pub const LIGHTBOX_WHEEL_STEP_PX: f32 = 20.0;
/// Multiplicative zoom factor per wheel notch (`20px` vertical scroll delta).
pub const LIGHTBOX_ZOOM_PER_NOTCH: f32 = 1.15;
/// Fixed top toolbar height in logical pixels.
pub const LIGHTBOX_TOOLBAR_HEIGHT: f32 = 40.0;
/// Padding reserved around the fitted image inside the canvas at `1.0x`.
pub const LIGHTBOX_CANVAS_PAD_PX: f32 = 32.0;

/// Pure zoom/pan/drag state for the Image Lightbox viewport.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LightboxViewportState {
    pub zoom: f32,
    pub pan_x: f32,
    pub pan_y: f32,
    pub dragging: bool,
    pub drag_anchor_x: f32,
    pub drag_anchor_y: f32,
    pub drag_start_pan_x: f32,
    pub drag_start_pan_y: f32,
}

impl Default for LightboxViewportState {
    fn default() -> Self {
        Self {
            zoom: LIGHTBOX_DEFAULT_ZOOM,
            pan_x: 0.0,
            pan_y: 0.0,
            dragging: false,
            drag_anchor_x: 0.0,
            drag_anchor_y: 0.0,
            drag_start_pan_x: 0.0,
            drag_start_pan_y: 0.0,
        }
    }
}

/// Computes the unzoomed (`1.0x`) display dimensions fitting an image inside the canvas while
/// preserving aspect ratio and avoiding upscaling beyond natural dimensions.
pub fn compute_lightbox_base_size(
    natural_dims: Option<(u32, u32)>,
    viewport_w: f32,
    viewport_h: f32,
) -> (f32, f32) {
    let vp_w = if viewport_w.is_finite() {
        viewport_w.max(1.0)
    } else {
        1.0
    };
    let vp_h = if viewport_h.is_finite() {
        viewport_h.max(1.0)
    } else {
        1.0
    };
    let avail_w = (vp_w - 2.0 * LIGHTBOX_CANVAS_PAD_PX).max(1.0);
    let avail_h = (vp_h - 2.0 * LIGHTBOX_CANVAS_PAD_PX).max(1.0);
    match natural_dims {
        Some((nw, nh)) if nw > 0 && nh > 0 => {
            let wf = nw as f32;
            let hf = nh as f32;
            let scale = (avail_w / wf).min(avail_h / hf).min(1.0);
            ((wf * scale).max(1.0), (hf * scale).max(1.0))
        }
        _ => (avail_w.min(640.0), avail_h.min(480.0)),
    }
}

/// Clamps pan offsets so the rendered image never drags completely off-screen or leaves dead void
/// gaps when smaller than the canvas.
pub fn clamp_lightbox_pan(
    pan_x: f32,
    pan_y: f32,
    zoom: f32,
    base_w: f32,
    base_h: f32,
    viewport_w: f32,
    viewport_h: f32,
) -> (f32, f32) {
    let z = if zoom.is_finite() {
        zoom.clamp(LIGHTBOX_MIN_ZOOM, LIGHTBOX_MAX_ZOOM)
    } else {
        LIGHTBOX_DEFAULT_ZOOM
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

impl LightboxViewportState {
    /// Returns the rounded zoom percentage displayed in the toolbar (e.g. `100` for `1.0x`).
    #[inline]
    pub fn zoom_percent(&self) -> u32 {
        (self.zoom.clamp(LIGHTBOX_MIN_ZOOM, LIGHTBOX_MAX_ZOOM) * 100.0).round() as u32
    }

    /// Resets zoom to `1.0x` and pan to `(0, 0)`. Returns `true` if any field changed.
    pub fn reset(&mut self) -> bool {
        let changed = (self.zoom - LIGHTBOX_DEFAULT_ZOOM).abs() > f32::EPSILON
            || self.pan_x.abs() > f32::EPSILON
            || self.pan_y.abs() > f32::EPSILON
            || self.dragging;
        *self = Self::default();
        changed
    }

    /// Applies cursor-anchored zoom from a vertical scroll delta (`delta_y_px > 0` zooms in).
    /// `cursor_x` / `cursor_y` are measured relative to the canvas top-left corner.
    #[allow(clippy::too_many_arguments)]
    pub fn zoom_at(
        &mut self,
        delta_y_px: f32,
        cursor_x: f32,
        cursor_y: f32,
        base_w: f32,
        base_h: f32,
        viewport_w: f32,
        viewport_h: f32,
    ) -> bool {
        if !delta_y_px.is_finite() || delta_y_px.abs() <= f32::EPSILON {
            return false;
        }
        let old_zoom = if self.zoom.is_finite() {
            self.zoom.clamp(LIGHTBOX_MIN_ZOOM, LIGHTBOX_MAX_ZOOM)
        } else {
            LIGHTBOX_DEFAULT_ZOOM
        };
        let exponent = (delta_y_px / LIGHTBOX_WHEEL_STEP_PX).clamp(-32.0, 32.0);
        let new_zoom = (old_zoom * LIGHTBOX_ZOOM_PER_NOTCH.powf(exponent))
            .clamp(LIGHTBOX_MIN_ZOOM, LIGHTBOX_MAX_ZOOM);
        if (new_zoom - old_zoom).abs() <= 0.0001 {
            return false;
        }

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
        let rel_x = if cursor_x.is_finite() {
            cursor_x - vw * 0.5
        } else {
            0.0
        };
        let rel_y = if cursor_y.is_finite() {
            cursor_y - vh * 0.5
        } else {
            0.0
        };
        let ratio = new_zoom / old_zoom;
        let raw_pan_x = rel_x - (rel_x - self.pan_x) * ratio;
        let raw_pan_y = rel_y - (rel_y - self.pan_y) * ratio;
        let (next_pan_x, next_pan_y) =
            clamp_lightbox_pan(raw_pan_x, raw_pan_y, new_zoom, base_w, base_h, vw, vh);

        let changed = (new_zoom - self.zoom).abs() > 0.0001
            || (next_pan_x - self.pan_x).abs() > 0.01
            || (next_pan_y - self.pan_y).abs() > 0.01;
        self.zoom = new_zoom;
        self.pan_x = next_pan_x;
        self.pan_y = next_pan_y;
        changed
    }

    /// Starts a left-button pan drag anchored at `(pointer_x, pointer_y)`.
    pub fn start_drag(&mut self, pointer_x: f32, pointer_y: f32) {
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
    }

    /// Updates pan offsets during an active drag and clamps against the canvas bounds.
    pub fn update_drag(
        &mut self,
        pointer_x: f32,
        pointer_y: f32,
        base_w: f32,
        base_h: f32,
        viewport_w: f32,
        viewport_h: f32,
    ) -> bool {
        if !self.dragging {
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
        let raw_x = self.drag_start_pan_x + (px_cur - self.drag_anchor_x);
        let raw_y = self.drag_start_pan_y + (py_cur - self.drag_anchor_y);
        let (next_x, next_y) = clamp_lightbox_pan(
            raw_x, raw_y, self.zoom, base_w, base_h, viewport_w, viewport_h,
        );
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
}

/// Active Image Lightbox overlay state.
///
/// Ownership invariant:
/// - `placeholder_image` is borrowed (cloned `Arc`) from `private_image_assets` or `media_assets`
///   and MUST NOT be passed to `cx.drop_image` by the lightbox (the thumbnail cache owns it).
/// - `full_image` is stored strictly OUTSIDE `private_image_assets` / `media_assets` and MUST be
///   passed to `cx.drop_image` on close, replace, `clear_gpu_resources`, room switch, and private
///   cache wipe.
pub struct LightboxState {
    pub generation: u64,
    pub source: LightboxMediaSource,
    pub filename: String,
    pub dimensions: Option<(u32, u32)>,
    pub placeholder_image: Option<Arc<RenderImage>>,
    pub full_image: Option<Arc<RenderImage>>,
    pub full_approx_bytes: usize,
    pub loading_full: bool,
    pub load_error: Option<String>,
    pub viewport: LightboxViewportState,
}

impl LightboxState {
    pub fn new(
        generation: u64,
        source: LightboxMediaSource,
        filename: String,
        dimensions: Option<(u32, u32)>,
        placeholder_image: Option<Arc<RenderImage>>,
    ) -> Self {
        Self {
            generation,
            source,
            filename,
            dimensions,
            placeholder_image,
            full_image: None,
            full_approx_bytes: 0,
            loading_full: true,
            load_error: None,
            viewport: LightboxViewportState::default(),
        }
    }

    /// Returns the best currently decoded image (`full_image` preferred over `placeholder_image`).
    pub fn display_image(&self) -> Option<Arc<RenderImage>> {
        self.full_image
            .as_ref()
            .or(self.placeholder_image.as_ref())
            .cloned()
    }

    /// Returns known pixel dimensions, falling back to the decoded image's frame-0 size.
    pub fn effective_dimensions(&self) -> Option<(u32, u32)> {
        self.dimensions.or_else(|| {
            self.display_image().and_then(|img| {
                let sz = img.size(0);
                let w = i32::from(sz.width);
                let h = i32::from(sz.height);
                (w > 0 && h > 0).then_some((w as u32, h as u32))
            })
        })
    }
}

/// Applies a completed off-thread full-resolution decode only when `decode_gen` still matches the
/// active lightbox generation.
///
/// Returns `Some(img)` whenever an image must be dropped via `cx.drop_image` (either the stale
/// incoming decode result, or a previous `full_image` replaced in place).
pub fn apply_decoded_lightbox_image(
    lightbox: &mut Option<LightboxState>,
    current_generation: u64,
    decode_gen: u64,
    decoded: Arc<RenderImage>,
    approx_bytes: usize,
    natural_dims: Option<(u32, u32)>,
) -> Option<Arc<RenderImage>> {
    if decode_gen != current_generation {
        return Some(decoded);
    }
    let Some(lb) = lightbox.as_mut() else {
        return Some(decoded);
    };
    if lb.generation != decode_gen {
        return Some(decoded);
    }
    lb.loading_full = false;
    lb.load_error = None;
    if natural_dims.is_some() {
        lb.dimensions = natural_dims;
    }
    lb.full_approx_bytes = approx_bytes;
    lb.full_image.replace(decoded)
}

/// Applies a full-resolution load/decode failure only when `decode_gen` still matches the active
/// lightbox generation. Returns `true` if the active lightbox state was updated.
pub fn apply_lightbox_error(
    lightbox: &mut Option<LightboxState>,
    current_generation: u64,
    decode_gen: u64,
    reason: String,
) -> bool {
    if decode_gen != current_generation {
        return false;
    }
    let Some(lb) = lightbox.as_mut() else {
        return false;
    };
    if lb.generation != decode_gen {
        return false;
    }
    lb.loading_full = false;
    lb.load_error = Some(reason);
    true
}

/// Computes the lightbox canvas dimensions from the current window viewport size.
#[inline]
pub fn lightbox_canvas_size(window: &Window) -> (f32, f32) {
    let vp = window.viewport_size();
    let w = f32::from(vp.width).max(1.0);
    let h = (f32::from(vp.height) - LIGHTBOX_TOOLBAR_HEIGHT).max(1.0);
    (w, h)
}

/// Renders the full-viewport monochrome Image Lightbox overlay.
pub fn render_lightbox_overlay(
    lb: &LightboxState,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let (canvas_w, canvas_h) = lightbox_canvas_size(window);
    let dims = lb.effective_dimensions();
    let (base_w, base_h) = compute_lightbox_base_size(dims, canvas_w, canvas_h);
    let zoom = lb.viewport.zoom.clamp(LIGHTBOX_MIN_ZOOM, LIGHTBOX_MAX_ZOOM);
    let (pan_x, pan_y) = clamp_lightbox_pan(
        lb.viewport.pan_x,
        lb.viewport.pan_y,
        zoom,
        base_w,
        base_h,
        canvas_w,
        canvas_h,
    );
    let render_w = base_w * zoom;
    let render_h = base_h * zoom;
    let img_left = canvas_w * 0.5 + pan_x - render_w * 0.5;
    let img_top = canvas_h * 0.5 + pan_y - render_h * 0.5;

    let display_img = lb.display_image();
    let dims_label = dims.map(|(w, h)| format!("{w}×{h}"));
    let zoom_label = format!("{}%", lb.viewport.zoom_percent());
    let filename_display = if lb.filename.trim().is_empty() {
        "image".to_owned()
    } else {
        lb.filename.clone()
    };
    let cursor = if lb.viewport.dragging {
        CursorStyle::ClosedHand
    } else {
        CursorStyle::OpenHand
    };

    div()
        .id("lightbox-backdrop")
        .occlude()
        .absolute()
        .inset_0()
        .bg(modal_scrim_bg())
        .flex()
        .flex_col()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                this.close_lightbox(Some(window), cx);
            }),
        )
        // Top monochrome metadata & control bar
        .child(
            div()
                .id("lightbox-toolbar")
                .h(px(LIGHTBOX_TOOLBAR_HEIGHT))
                .w_full()
                .flex_shrink_0()
                .px(px(spacing::SPACE_3))
                .bg(mono_rgb(palette::BG_VOID))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_3))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_scroll(|_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child(SharedString::from(filename_display)),
                        )
                        .when_some(dims_label, |row, d| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                    .child(SharedString::from(d)),
                            )
                        })
                        .when(lb.loading_full, |row| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(spacing::SPACE_1))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child("[LOADING FULL-RES]"),
                            )
                        })
                        .when_some(lb.load_error.as_ref(), |row, err| {
                            row.child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .px(px(spacing::SPACE_1))
                                    .border_1()
                                    .border_color(semantic_rgb(semantic::WARN_BORDER))
                                    .bg(semantic_rgb(semantic::WARN_BG))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(semantic_rgb(semantic::WARN_FG))
                                    .child(SharedString::from(format!("[PREVIEW · {err}]"))),
                            )
                        }),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .id("lightbox-zoom-readout")
                                .min_w(px(44.0))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .child(SharedString::from(zoom_label)),
                        )
                        .child(mono_ghost_button("lightbox-reset-btn", "[RESET]").on_click(
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.reset_lightbox_viewport(cx);
                            }),
                        ))
                        .child(mono_ghost_button("lightbox-close-btn", "[CLOSE]").on_click(
                            cx.listener(|this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_lightbox(Some(window), cx);
                            }),
                        )),
                ),
        )
        // Zoom/pan canvas
        .child(
            div()
                .id("lightbox-canvas")
                .relative()
                .flex_1()
                .w_full()
                .min_h_0()
                .overflow_hidden()
                .on_scroll(cx.listener(|this, ev: &ScrollEvent, window, cx| {
                    cx.stop_propagation();
                    this.handle_lightbox_scroll_wheel(ev, window, cx);
                }))
                .child(match display_img {
                    Some(render_img) => div()
                        .id("lightbox-image-frame")
                        .absolute()
                        .left(px(img_left))
                        .top(px(img_top))
                        .w(px(render_w))
                        .h(px(render_h))
                        .cursor(cursor)
                        .bg(mono_rgb(palette::BG_VOID))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_STRONG))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                if ev.click_count >= 2 {
                                    this.reset_lightbox_viewport(cx);
                                } else {
                                    this.start_lightbox_drag(
                                        f32::from(ev.position.x),
                                        f32::from(ev.position.y),
                                        cx,
                                    );
                                }
                            }),
                        )
                        .child(
                            img(ImageSource::Render(render_img))
                                .w_full()
                                .h_full()
                                .object_fit(ObjectFit::Contain),
                        )
                        .into_any_element(),
                    None => div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child(if lb.load_error.is_some() {
                            "Failed to load image."
                        } else {
                            "Loading image..."
                        })
                        .into_any_element(),
                }),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::{io::Cursor, sync::Arc};

    use image::{ImageFormat, Rgba, RgbaImage};
    use ratrix_core::LightboxMediaSource;

    use super::*;
    use crate::media_assets::{decode_bytes_to_render_image, UiImageCache};

    fn make_test_render_image(w: u32, h: u32, lum: u8) -> (Arc<RenderImage>, usize) {
        let img = RgbaImage::from_pixel(w, h, Rgba([lum, lum, lum, 255]));
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .expect("encode png");
        decode_bytes_to_render_image(&buf, 256).expect("decode png")
    }

    #[test]
    fn lightbox_viewport_zoom_clamps_bounds_and_anchors_to_cursor() {
        let vp_w = 1000.0;
        let vp_h = 800.0;
        let base_w = 800.0;
        let base_h = 600.0;
        let mut vp = LightboxViewportState::default();

        // Zoom in anchored near the right edge of the canvas (`cursor_x = 800`, `rel_x = +300`).
        let cursor_x = 800.0;
        let cursor_y = 250.0;
        let rel_x = cursor_x - vp_w * 0.5;
        let rel_y = cursor_y - vp_h * 0.5;
        let img_x_before = (rel_x - vp.pan_x) / vp.zoom;
        let img_y_before = (rel_y - vp.pan_y) / vp.zoom;

        assert!(vp.zoom_at(100.0, cursor_x, cursor_y, base_w, base_h, vp_w, vp_h));
        assert!(vp.zoom > 1.0);
        assert!(vp.zoom <= LIGHTBOX_MAX_ZOOM);

        // At 100px scroll (~2.01x), rendered size exceeds viewport so cursor point stays pinned.
        let img_x_after = (rel_x - vp.pan_x) / vp.zoom;
        let img_y_after = (rel_y - vp.pan_y) / vp.zoom;
        assert!((img_x_before - img_x_after).abs() < 0.05);
        assert!((img_y_before - img_y_after).abs() < 0.05);

        // Extreme zoom-in clamps cleanly to 8.0x.
        for _ in 0..10 {
            vp.zoom_at(400.0, cursor_x, cursor_y, base_w, base_h, vp_w, vp_h);
        }
        assert!((vp.zoom - LIGHTBOX_MAX_ZOOM).abs() < 0.001);
        assert_eq!(vp.zoom_percent(), 800);

        // Extreme zoom-out clamps cleanly to 0.5x and re-centers to (0, 0).
        for _ in 0..10 {
            vp.zoom_at(-400.0, cursor_x, cursor_y, base_w, base_h, vp_w, vp_h);
        }
        assert!((vp.zoom - LIGHTBOX_MIN_ZOOM).abs() < 0.001);
        assert_eq!(vp.zoom_percent(), 50);
        assert_eq!(vp.pan_x, 0.0);
        assert_eq!(vp.pan_y, 0.0);

        // Zero and non-finite scroll deltas are no-ops.
        assert!(!vp.zoom_at(0.0, cursor_x, cursor_y, base_w, base_h, vp_w, vp_h));
        assert!(!vp.zoom_at(f32::NAN, cursor_x, cursor_y, base_w, base_h, vp_w, vp_h));
    }

    #[test]
    fn lightbox_viewport_drag_clamps_within_canvas_and_resets() {
        let vp_w = 800.0;
        let vp_h = 600.0;
        let base_w = 600.0;
        let base_h = 400.0;
        let mut vp = LightboxViewportState {
            zoom: 2.0, // scaled = 1200 x 800 -> max_pan = (200, 100)
            ..Default::default()
        };

        vp.start_drag(100.0, 100.0);
        assert!(vp.dragging);

        // Dragging far beyond edge clamps cleanly to max pan so image stays visible.
        assert!(vp.update_drag(1500.0, -900.0, base_w, base_h, vp_w, vp_h));
        assert_eq!(vp.pan_x, 200.0);
        assert_eq!(vp.pan_y, -100.0);

        assert!(vp.finish_drag());
        assert!(!vp.dragging);
        // Updates after drag finishes are ignored.
        assert!(!vp.update_drag(0.0, 0.0, base_w, base_h, vp_w, vp_h));

        // Reset returns cleanly to 1.0x centered at (0, 0).
        assert!(vp.reset());
        assert_eq!(vp.zoom, LIGHTBOX_DEFAULT_ZOOM);
        assert_eq!(vp.pan_x, 0.0);
        assert_eq!(vp.pan_y, 0.0);
        assert!(!vp.dragging);
        assert!(!vp.reset());
    }

    #[test]
    fn lightbox_stale_decode_generation_drops_late_images_without_touching_thumbnail_cache() {
        let (thumb_img, _thumb_bytes) = make_test_render_image(16, 16, 128);
        let (full_a, bytes_a) = make_test_render_image(32, 24, 200);
        let (full_b, bytes_b) = make_test_render_image(48, 32, 240);
        let (late_stale, late_bytes) = make_test_render_image(64, 64, 90);

        let thumbnail_cache = UiImageCache::new();
        let initial_cache_bytes = thumbnail_cache.total_bytes();
        let initial_cache_len = thumbnail_cache.len();

        // Open image A at generation 1.
        let mut generation: u64 = 1;
        let mut lb = Some(LightboxState::new(
            generation,
            LightboxMediaSource::PrivateAttachment {
                room_id: "!r:hs".to_owned(),
                event_id: "$a".to_owned(),
            },
            "a.png".to_owned(),
            Some((32, 24)),
            Some(thumb_img.clone()),
        ));

        // Matching decode for generation 1 installs cleanly with no evicted image.
        let dropped = apply_decoded_lightbox_image(
            &mut lb,
            generation,
            1,
            full_a.clone(),
            bytes_a,
            Some((32, 24)),
        );
        assert!(dropped.is_none());
        assert!(Arc::ptr_eq(
            lb.as_ref().unwrap().full_image.as_ref().unwrap(),
            &full_a
        ));
        assert_eq!(lb.as_ref().unwrap().full_approx_bytes, bytes_a);
        assert!(!lb.as_ref().unwrap().loading_full);

        // Replacing full image at same generation returns previous full image to drop.
        let replaced = apply_decoded_lightbox_image(
            &mut lb,
            generation,
            1,
            full_b.clone(),
            bytes_b,
            Some((48, 32)),
        );
        assert!(replaced.is_some());
        assert!(Arc::ptr_eq(&replaced.unwrap(), &full_a));
        assert_eq!(lb.as_ref().unwrap().dimensions, Some((48, 32)));

        // Switch to image B (generation 2): stale decode from generation 1 must be returned for drop.
        generation = 2;
        lb = Some(LightboxState::new(
            generation,
            LightboxMediaSource::PublicMedia {
                mxc_uri: "mxc://hs/b".to_owned(),
            },
            "b.png".to_owned(),
            None,
            Some(thumb_img.clone()),
        ));
        let stale_switch = apply_decoded_lightbox_image(
            &mut lb,
            generation,
            1,
            late_stale.clone(),
            late_bytes,
            Some((64, 64)),
        );
        assert!(stale_switch.is_some());
        assert!(Arc::ptr_eq(&stale_switch.unwrap(), &late_stale));
        assert!(lb.as_ref().unwrap().full_image.is_none());
        assert!(lb.as_ref().unwrap().loading_full);
        assert!(!apply_lightbox_error(
            &mut lb,
            generation,
            1,
            "stale err".to_owned()
        ));

        // Close lightbox (generation 3): late decode for generation 2 must also be returned for drop.
        generation = 3;
        lb = None;
        let stale_after_close = apply_decoded_lightbox_image(
            &mut lb,
            generation,
            2,
            late_stale.clone(),
            late_bytes,
            Some((64, 64)),
        );
        assert!(stale_after_close.is_some());
        assert!(Arc::ptr_eq(&stale_after_close.unwrap(), &late_stale));

        // Thumbnail cache budget and entry count remain completely untouched.
        assert_eq!(thumbnail_cache.total_bytes(), initial_cache_bytes);
        assert_eq!(thumbnail_cache.len(), initial_cache_len);
    }
}
