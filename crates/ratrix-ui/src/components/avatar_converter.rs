//! Unified Neo-Brutalist Universal Avatar Converter mini-tool shared across
//! Account Settings, Space Settings, and Room Settings.
//!
//! Accepts any image or animated GIF/WebP/SVG, renders an instant live Square + Circular
//! preview, lets the user toggle `Cover`/`Contain` framing and `Animated`/`Static Frame`
//! output, and dispatches converted Matrix-compatible bytes while enforcing zero-leak
//! GPUI `RenderImage` atlas eviction (`cx.drop_image`).

use std::sync::Arc;

use gpui::{
    div, img, prelude::*, px, AnyElement, App, Context, FontWeight, ImageSource, ObjectFit,
    RenderImage, SharedString, Window,
};
use ratrix_core::{AvatarConvertOptions, AvatarCropMode, ConvertedAvatar};
use ratrix_theme::{palette, semantic, spacing, typography};

use crate::{
    shell::RatrixShell,
    style::{
        mono_cta_button, mono_framed_action_button, mono_ghost_button, mono_rgb,
        mono_toggle_button, semantic_rgb,
    },
    timeline_state::format_byte_size,
};

/// Identifies which settings surface owns an [`AvatarConverterState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AvatarTarget {
    Account,
    Space(String),
    Room(String),
}

impl AvatarTarget {
    #[inline]
    pub const fn id_prefix(&self) -> &'static str {
        match self {
            Self::Account => "acct",
            Self::Space(_) => "space",
            Self::Room(_) => "room",
        }
    }
}

/// Pure + GPU preview state for the inline Avatar Converter mini-tool.
pub struct AvatarConverterState {
    pub source_filename: Option<String>,
    pub source_bytes: Option<Arc<[u8]>>,
    pub options: AvatarConvertOptions,
    pub converted: Option<ConvertedAvatar>,
    pub square_preview: Option<Arc<RenderImage>>,
    pub circle_preview: Option<Arc<RenderImage>>,
    pub converting: bool,
    pub uploading: bool,
    pub error: Option<String>,
    pub notice: Option<String>,
    pub generation: u64,
}

impl Default for AvatarConverterState {
    fn default() -> Self {
        Self::new()
    }
}

impl AvatarConverterState {
    pub fn new() -> Self {
        Self {
            source_filename: None,
            source_bytes: None,
            options: AvatarConvertOptions::default(),
            converted: None,
            square_preview: None,
            circle_preview: None,
            converting: false,
            uploading: false,
            error: None,
            notice: None,
            generation: 0,
        }
    }

    /// Returns `true` when the converter panel should be visible (staged file, active work,
    /// or inline status/error message).
    #[inline]
    pub fn has_panel_content(&self) -> bool {
        self.source_bytes.is_some()
            || self.converted.is_some()
            || self.converting
            || self.uploading
            || self.error.is_some()
            || self.notice.is_some()
    }

    /// Returns `true` when `[APPLY AVATAR]` is ready to dispatch.
    #[inline]
    pub fn can_apply(&self, can_edit: bool, external_busy: bool) -> bool {
        can_edit
            && !external_busy
            && !self.converting
            && !self.uploading
            && self.converted.is_some()
    }

    /// Drops held GPUI `RenderImage` preview handles from the sprite atlas immediately.
    pub fn drop_preview_images(&mut self, mut window: Option<&mut Window>, cx: &mut App) {
        if let Some(sq) = self.square_preview.take() {
            cx.drop_image(sq, window.as_deref_mut());
        }
        if let Some(circ) = self.circle_preview.take() {
            cx.drop_image(circ, window);
        }
    }

    /// Installs newly converted avatar + preview textures, evicting any prior GPU preview handles.
    pub fn set_converted_result(
        &mut self,
        converted: ConvertedAvatar,
        square_preview: Arc<RenderImage>,
        circle_preview: Arc<RenderImage>,
        window: Option<&mut Window>,
        cx: &mut App,
    ) {
        self.drop_preview_images(window, cx);
        self.converted = Some(converted);
        self.square_preview = Some(square_preview);
        self.circle_preview = Some(circle_preview);
        self.converting = false;
        self.error = None;
        self.notice = None;
    }

    /// Records a conversion, picker, or upload failure while clearing transient busy flags.
    pub fn set_error(&mut self, message: String) {
        self.converting = false;
        self.uploading = false;
        self.notice = None;
        self.error = Some(message);
    }

    /// Marks upload as started (keeps preview visible until server confirms or rejects).
    pub fn mark_uploading(&mut self) {
        self.uploading = true;
        self.error = None;
        self.notice = Some("Uploading avatar to homeserver...".to_owned());
    }

    /// Called when the homeserver confirms the avatar update: clears staged payloads and drops
    /// temporary preview GPU textures while surfacing a crisp confirmation notice.
    pub fn mark_upload_succeeded(&mut self, window: Option<&mut Window>, cx: &mut App) {
        self.generation = self.generation.wrapping_add(1);
        self.drop_preview_images(window, cx);
        self.source_filename = None;
        self.source_bytes = None;
        self.converted = None;
        self.converting = false;
        self.uploading = false;
        self.error = None;
        self.notice = Some("Avatar updated.".to_owned());
    }

    /// Resets all staged converter state and frees GPU preview textures immediately.
    pub fn clear(&mut self, window: Option<&mut Window>, cx: &mut App) {
        self.generation = self.generation.wrapping_add(1);
        self.drop_preview_images(window, cx);
        self.source_filename = None;
        self.source_bytes = None;
        self.options = AvatarConvertOptions::default();
        self.converted = None;
        self.converting = false;
        self.uploading = false;
        self.error = None;
        self.notice = None;
    }

    /// Formats the compact `ORIGINAL -> OUTPUT` conversion metadata line.
    pub fn conversion_summary_line(&self) -> Option<String> {
        let conv = self.converted.as_ref()?;
        let src_size = format_byte_size(conv.original_size_bytes as u64);
        let out_size = format_byte_size(conv.output_size_bytes as u64);
        let out_fmt = match conv.mime_type.as_str() {
            "image/gif" => "GIF",
            "image/jpeg" => "JPEG",
            "image/webp" => "WEBP",
            _ => "PNG",
        };
        let anim_tag = if conv.is_animated {
            format!(" · {}f", conv.frame_count)
        } else {
            String::new()
        };
        Some(format!(
            "{} {}×{} ({}) → {} {}×{} ({}{})",
            conv.original_format.short_label(),
            conv.original_width,
            conv.original_height,
            src_size,
            out_fmt,
            conv.width,
            conv.height,
            out_size,
            anim_tag
        ))
    }
}

/// Renders the inline Universal Avatar Converter mini-tool panel when a file is selected,
/// converting, uploading, or reporting an error/notice.
pub fn render_avatar_converter_panel(
    target: AvatarTarget,
    converter: &AvatarConverterState,
    can_edit: bool,
    external_busy: bool,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    if !converter.has_panel_content() {
        return None;
    }

    let prefix = target.id_prefix();
    let has_source = converter.source_bytes.is_some() || converter.converted.is_some();
    let crop_mode = converter.options.crop_mode;
    let preserve_anim = converter.options.preserve_animation;
    let source_is_animated = converter
        .converted
        .as_ref()
        .is_some_and(|c| c.source_is_animated);
    let can_apply = converter.can_apply(can_edit, external_busy);
    let controls_enabled = !converter.converting && !converter.uploading && !external_busy;
    let summary_line = converter.conversion_summary_line();
    let filename_label = converter
        .source_filename
        .clone()
        .unwrap_or_else(|| "Selected image".to_owned());
    let square_preview = converter.square_preview.clone();
    let circle_preview = converter.circle_preview.clone();
    let error = converter.error.clone();
    let notice = converter.notice.clone();
    let converting = converter.converting;
    let uploading = converter.uploading;

    let target_cover = target.clone();
    let target_contain = target.clone();
    let target_anim_on = target.clone();
    let target_anim_off = target.clone();
    let target_pick = target.clone();
    let target_apply = target.clone();
    let target_clear = target.clone();

    Some(
        div()
            .id(SharedString::from(format!("{prefix}-avatar-converter-panel")))
            .p(px(spacing::SPACE_3))
            .bg(mono_rgb(palette::BG_VOID))
            .border_1()
            .border_color(mono_rgb(if error.is_some() {
                palette::BORDER_BRIGHT
            } else {
                palette::BORDER_STRONG
            }))
            .flex()
            .flex_col()
            .gap(px(spacing::SPACE_2))
            .when(has_source || converting, |panel| {
                panel
                    // Header bar: filename + quick status
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .truncate()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                    .child(SharedString::from(format!(
                                        "AVATAR CONVERTER · {filename_label}"
                                    ))),
                            )
                            .when(converting || uploading, |row| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                        .child(if uploading {
                                            "UPLOADING..."
                                        } else {
                                            "CONVERTING..."
                                        }),
                                )
                            }),
                    )
                    // Live Square + Circular previews + conversion metadata & controls
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(spacing::SPACE_3))
                            // Dual preview column
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .gap(px(spacing::SPACE_2))
                                    .child(render_preview_tile(
                                        SharedString::from(format!("{prefix}-av-prev-sq")),
                                        "SQUARE",
                                        square_preview,
                                        converting,
                                    ))
                                    .child(render_preview_tile(
                                        SharedString::from(format!("{prefix}-av-prev-circ")),
                                        "CIRCLE",
                                        circle_preview,
                                        converting,
                                    )),
                            )
                            // Metadata & toggles column
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .gap(px(spacing::SPACE_2))
                                    .when_some(summary_line, |col, summary| {
                                        col.child(
                                            div()
                                                .font_family(typography::FONT_TABULAR_MONO)
                                                .text_size(px(typography::TEXT_2XS))
                                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                                .child(SharedString::from(summary)),
                                        )
                                    })
                                    // Crop mode toggle row
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .items_center()
                                            .gap(px(spacing::SPACE_1))
                                            .child(
                                                div()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_2XS))
                                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                                    .child("FRAME:"),
                                            )
                                            .child(
                                                mono_toggle_button(
                                                    SharedString::from(format!(
                                                        "{prefix}-av-crop-cover"
                                                    )),
                                                    "COVER",
                                                    crop_mode == AvatarCropMode::Cover,
                                                )
                                                .when(controls_enabled, |btn| {
                                                    btn.on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.set_avatar_converter_crop_mode(
                                                                target_cover.clone(),
                                                                AvatarCropMode::Cover,
                                                                Some(window),
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                }),
                                            )
                                            .child(
                                                mono_toggle_button(
                                                    SharedString::from(format!(
                                                        "{prefix}-av-crop-contain"
                                                    )),
                                                    "CONTAIN",
                                                    crop_mode == AvatarCropMode::Contain,
                                                )
                                                .when(controls_enabled, |btn| {
                                                    btn.on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.set_avatar_converter_crop_mode(
                                                                target_contain.clone(),
                                                                AvatarCropMode::Contain,
                                                                Some(window),
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                }),
                                            ),
                                    )
                                    // Animation toggle row (only shown when input has multiple frames)
                                    .when(source_is_animated, |col| {
                                        col.child(
                                            div()
                                                .flex()
                                                .flex_wrap()
                                                .items_center()
                                                .gap(px(spacing::SPACE_1))
                                                .child(
                                                    div()
                                                        .font_family(typography::FONT_TABULAR_MONO)
                                                        .text_size(px(typography::TEXT_2XS))
                                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                                        .child("GIF:"),
                                                )
                                                .child(
                                                    mono_toggle_button(
                                                        SharedString::from(format!(
                                                            "{prefix}-av-anim-keep"
                                                        )),
                                                        "KEEP ANIMATION",
                                                        preserve_anim,
                                                    )
                                                    .when(controls_enabled, |btn| {
                                                        btn.on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.set_avatar_converter_preserve_animation(
                                                                    target_anim_on.clone(),
                                                                    true,
                                                                    Some(window),
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                    }),
                                                )
                                                .child(
                                                    mono_toggle_button(
                                                        SharedString::from(format!(
                                                            "{prefix}-av-anim-static"
                                                        )),
                                                        "STATIC FRAME",
                                                        !preserve_anim,
                                                    )
                                                    .when(controls_enabled, |btn| {
                                                        btn.on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.set_avatar_converter_preserve_animation(
                                                                    target_anim_off.clone(),
                                                                    false,
                                                                    Some(window),
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                    }),
                                                ),
                                        )
                                    }),
                            ),
                    )
                    // Action footer: [CHANGE FILE] / [CLEAR] / [APPLY AVATAR]
                    .child(
                        div()
                            .pt(px(spacing::SPACE_1))
                            .border_t_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(spacing::SPACE_1))
                                    .child(
                                        mono_framed_action_button(
                                            SharedString::from(format!("{prefix}-av-repick-btn")),
                                            "[CHOOSE FILE]",
                                        )
                                        .when(controls_enabled, |btn| {
                                            btn.on_click(cx.listener(move |this, _, _, cx| {
                                                this.pick_avatar_for_target(
                                                    target_pick.clone(),
                                                    cx,
                                                );
                                            }))
                                        }),
                                    )
                                    .child(
                                        mono_ghost_button(
                                            SharedString::from(format!("{prefix}-av-clear-btn")),
                                            "[CLEAR]",
                                        )
                                        .when(!uploading, |btn| {
                                            btn.on_click(cx.listener(move |this, _, window, cx| {
                                                this.clear_avatar_converter(
                                                    target_clear.clone(),
                                                    Some(window),
                                                    cx,
                                                );
                                            }))
                                        }),
                                    ),
                            )
                            .child(
                                mono_cta_button(
                                    SharedString::from(format!("{prefix}-av-apply-btn")),
                                    if uploading {
                                        "UPLOADING..."
                                    } else {
                                        "[APPLY AVATAR]"
                                    },
                                    can_apply,
                                )
                                .when(can_apply, |btn| {
                                    btn.on_click(cx.listener(move |this, _, _, cx| {
                                        this.apply_converted_avatar(target_apply.clone(), cx);
                                    }))
                                }),
                            ),
                    )
            })
            .when_some(error, |panel, err| {
                panel.child(render_converter_banner(err, true))
            })
            .when_some(notice, |panel, msg| {
                panel.child(render_converter_banner(msg, false))
            })
            .into_any_element(),
    )
}

fn render_preview_tile(
    id: SharedString,
    caption: &'static str,
    image: Option<Arc<RenderImage>>,
    converting: bool,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(spacing::SPACE_MICRO))
        .child(
            div()
                .w(px(64.0))
                .h(px(64.0))
                .bg(mono_rgb(palette::BG_BASE))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .items_center()
                .justify_center()
                .child(match image {
                    Some(render_img) => img(ImageSource::Render(render_img))
                        .id(id)
                        .w(px(62.0))
                        .h(px(62.0))
                        .object_fit(ObjectFit::Contain)
                        .into_any_element(),
                    None => div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child(if converting { "..." } else { "NONE" })
                        .into_any_element(),
                }),
        )
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_2XS))
                .text_color(mono_rgb(palette::TEXT_MUTED))
                .child(caption),
        )
        .into_any_element()
}

fn render_converter_banner(message: String, is_error: bool) -> AnyElement {
    let (bg, border, fg) = if is_error {
        (
            semantic_rgb(semantic::DANGER_BG),
            semantic_rgb(semantic::DANGER_BORDER),
            semantic_rgb(semantic::DANGER_FG),
        )
    } else {
        (
            mono_rgb(palette::BG_BASE),
            mono_rgb(palette::BORDER_SUBTLE),
            mono_rgb(palette::TEXT_PRIMARY),
        )
    };
    div()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .bg(bg)
        .border_1()
        .border_color(border)
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_2XS))
        .text_color(fg)
        .child(SharedString::from(message))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use ratrix_core::{convert_avatar_bytes, AvatarConvertOptions, AvatarCropMode};

    use super::*;

    #[test]
    fn avatar_converter_state_transitions_and_summary_formatting() {
        let mut state = AvatarConverterState::new();
        assert!(!state.has_panel_content());
        assert!(!state.can_apply(true, false));

        let img = image::RgbaImage::from_pixel(120, 60, image::Rgba([200, 100, 50, 255]));
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("encode png");

        let converted = convert_avatar_bytes(
            &png,
            AvatarConvertOptions {
                crop_mode: AvatarCropMode::Cover,
                static_size: 256,
                ..AvatarConvertOptions::default()
            },
        )
        .expect("convert");

        state.source_filename = Some("banner.png".to_owned());
        state.source_bytes = Some(Arc::from(png));
        state.converted = Some(converted);
        assert!(state.has_panel_content());
        assert!(state.can_apply(true, false));
        assert!(!state.can_apply(false, false));
        assert!(!state.can_apply(true, true));

        let summary = state.conversion_summary_line().expect("summary");
        assert!(summary.contains("PNG 120×60"), "summary: {summary}");
        assert!(summary.contains("PNG 256×256"), "summary: {summary}");

        state.mark_uploading();
        assert!(state.uploading);
        assert!(!state.can_apply(true, false));

        state.set_error("M_TOO_LARGE".to_owned());
        assert!(!state.uploading);
        assert_eq!(state.error.as_deref(), Some("M_TOO_LARGE"));
        assert!(state.can_apply(true, false));
    }
}
