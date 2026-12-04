//! Conditional First-Launch Dual-GPU Selection Modal (`SPEC.md` §4.3).
//!
//! Shown ONLY when `HardwareProbe::should_prompt_gpu_selection() == true` (both an iGPU and
//! a dGPU are detected) and no UI GPU preference has been persisted yet.

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, MouseButton, SharedString};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    rtc_bridge::{
        format_ui_gpu_display_name, UiEncoderBackend, UiGpuClass, UiHardwareCapabilities,
    },
    shell::RatrixShell,
    style::{modal_scrim_bg, mono_cta_button, mono_hairline_h, mono_rgb, mono_section_overline},
};

/// Draft selections inside the conditional First-Launch Dual-GPU modal.
#[derive(Debug, Default, Clone)]
pub struct GpuSetupFormState {
    pub selected_ui_gpu_id: Option<String>,
    pub selected_encoder: Option<UiEncoderBackend>,
}

impl GpuSetupFormState {
    pub fn from_hardware(hardware: &UiHardwareCapabilities) -> Self {
        Self {
            selected_ui_gpu_id: hardware.recommended_ui_gpu_id.clone(),
            selected_encoder: None,
        }
    }
}

/// Renders the sharp `0px` monochrome First-Launch Dual-GPU Selection modal.
pub fn render_gpu_setup_modal(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let rtc = shell.rtc_state();
    let form = &shell.gpu_setup_form;
    let available_encoders = rtc.hardware.available_encoders();

    let gpu_cards: Vec<AnyElement> = rtc
        .hardware
        .gpus
        .iter()
        .map(|gpu| {
            let is_selected = form.selected_ui_gpu_id.as_deref() == Some(gpu.id.as_str());
            let gpu_id = gpu.id.clone();
            let vram_note = gpu
                .dedicated_vram_mb
                .map(|mb| format!(" · {mb} MB VRAM"))
                .unwrap_or_default();
            let driver_note = gpu
                .driver_name
                .as_deref()
                .map(|d| format!(" · Driver: {d}"))
                .unwrap_or_default();
            let role_tag = match gpu.class {
                UiGpuClass::Integrated => "Recommended for Gaming",
                UiGpuClass::Discrete => "Discrete GPU",
                UiGpuClass::Other => "Adapter",
            };

            div()
                .id(SharedString::from(format!("dual-gpu-choice-{}", gpu.id)))
                .cursor_pointer()
                .py(px(spacing::SPACE_2))
                .pr(px(spacing::SPACE_3))
                .pl(px(if is_selected {
                    spacing::SPACE_3 - 2.0
                } else {
                    spacing::SPACE_3
                }))
                .bg(mono_rgb(if is_selected {
                    palette::BG_HOVER
                } else {
                    palette::BG_ELEVATED
                }))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .when(is_selected, |el| {
                    el.border_l_2()
                        .border_color(mono_rgb(palette::BORDER_BRIGHT))
                })
                .when(!is_selected, |el| {
                    el.hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                })
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_MICRO))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.gpu_setup_form.selected_ui_gpu_id = Some(gpu_id.clone());
                    cx.notify();
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_SM))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child(SharedString::from(format!(
                                    "{} · {}",
                                    gpu.class.tag(),
                                    format_ui_gpu_display_name(gpu.vendor, &gpu.name)
                                ))),
                        )
                        .child(
                            div()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_MICRO))
                                .bg(mono_rgb(if is_selected {
                                    palette::PURE_WHITE
                                } else {
                                    palette::BG_BASE
                                }))
                                .text_color(mono_rgb(if is_selected {
                                    palette::INVERT_FG
                                } else {
                                    palette::TEXT_SECONDARY
                                }))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .child(if is_selected { "Selected" } else { role_tag }),
                        ),
                )
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child(SharedString::from(format!(
                            "PCI {:04x}:{:04x}{vram_note}{driver_note}",
                            gpu.vendor_id, gpu.device_id
                        ))),
                )
                .child(
                    div()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_SM))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child(gpu.tradeoff_description.clone()),
                )
                .into_any_element()
        })
        .collect();

    let auto_enc_selected = form.selected_encoder.is_none();
    let auto_codec_list = rtc
        .hardware
        .selectable_codecs()
        .into_iter()
        .map(|c| c.label())
        .collect::<Vec<_>>()
        .join(" / ");
    let auto_codec_summary = if auto_codec_list.is_empty() {
        "H.264 / VP8 / VP9 (per codec)".to_owned()
    } else {
        format!("{auto_codec_list} (per codec)")
    };
    let encoder_cards: Vec<AnyElement> = std::iter::once(
        render_setup_encoder_card(
            "dual-gpu-enc-auto".to_owned(),
            "Auto · Best Available Hardware",
            auto_codec_summary,
            "Automatically picks the best hardware encoder supported for your chosen screenshare codec, falling back to CPU software when needed.".to_owned(),
            auto_enc_selected,
            None,
            cx,
        ),
    )
    .chain(available_encoders.into_iter().map(|enc| {
        let codecs = enc
            .supported_codecs
            .iter()
            .map(|c| c.label())
            .collect::<Vec<_>>()
            .join(" / ");
        render_setup_encoder_card(
            format!("dual-gpu-enc-{:?}", enc.backend),
            enc.display_name.clone(),
            codecs,
            enc.vram_fps_tradeoff.clone(),
            form.selected_encoder == Some(enc.backend),
            Some(enc.backend),
            cx,
        )
    }))
    .collect();

    div()
        .id("dual-gpu-modal-backdrop")
        .occlude()
        .absolute()
        .inset_0()
        .bg(modal_scrim_bg())
        .flex()
        .items_center()
        .justify_center()
        .p(px(spacing::SPACE_6))
        .child(
            div()
                .id("dual-gpu-modal-panel")
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .w(px(spacing::SETTINGS_MODAL_WIDTH))
                .max_h_full()
                .overflow_y_scroll()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .flex_col()
                .child(
                    div()
                        .px(px(spacing::SPACE_4))
                        .py(px(spacing::SPACE_3))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_b_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_MD))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child("Dual-GPU Hardware Setup"),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child("iGPU + dGPU Detected"),
                        ),
                )
                .child(
                    div()
                        .p(px(spacing::SPACE_4))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_4))
                        .child(
                            div()
                                .font_family(typography::FONT_UI_SANS)
                                .text_size(px(typography::TEXT_SM))
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .child("Ratrix detected both an integrated GPU (iGPU) and a discrete GPU (dGPU). Choose which adapter renders the UI (applied on startup) and your default screenshare encoder. Both remain editable anytime in Settings → Graphics & Encoding."),
                        )
                        .child(mono_hairline_h())
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .pb(px(spacing::SPACE_2))
                                        .child(mono_section_overline("UI Renderer GPU (Applied on Startup)")),
                                )
                                .children(gpu_cards),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .pb(px(spacing::SPACE_2))
                                        .child(mono_section_overline("Default Screenshare Encoder")),
                                )
                                .children(encoder_cards),
                        )
                        .child(
                            div()
                                .pt(px(spacing::SPACE_2))
                                .border_t_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child("Editable anytime in Settings → Graphics & Encoding"),
                                )
                                .child(
                                    mono_cta_button(
                                        "dual-gpu-save-btn",
                                        "Save & Continue",
                                        true,
                                    )
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.confirm_dual_gpu_setup(window, cx);
                                    })),
                                ),
                        ),
                ),
        )
        .into_any_element()
}

fn render_setup_encoder_card(
    id: String,
    title: impl Into<SharedString>,
    codecs: String,
    tradeoff: String,
    selected: bool,
    backend: Option<UiEncoderBackend>,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let title_str: SharedString = title.into();
    div()
        .id(SharedString::from(id))
        .cursor_pointer()
        .py(px(spacing::SPACE_2))
        .pr(px(spacing::SPACE_2))
        .pl(px(if selected {
            spacing::SPACE_2 - 2.0
        } else {
            spacing::SPACE_2
        }))
        .bg(mono_rgb(if selected {
            palette::BG_HOVER
        } else {
            palette::BG_ELEVATED
        }))
        .border_b_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .when(selected, |el| {
            el.border_l_2()
                .border_color(mono_rgb(palette::BORDER_BRIGHT))
        })
        .when(!selected, |el| {
            el.hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
        })
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_MICRO))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.gpu_setup_form.selected_encoder = backend;
            cx.notify();
        }))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(title_str),
                )
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(if selected {
                            palette::PURE_WHITE
                        } else {
                            palette::TEXT_MUTED
                        }))
                        .child(SharedString::from(codecs)),
                ),
        )
        .child(
            div()
                .font_family(typography::FONT_UI_SANS)
                .text_size(px(typography::TEXT_XS))
                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                .child(tradeoff),
        )
        .into_any_element()
}
