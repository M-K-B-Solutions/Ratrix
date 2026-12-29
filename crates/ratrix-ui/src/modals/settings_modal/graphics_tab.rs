//! Settings modal Graphics & Encoding tab: GPU selection and default encoder.

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, SharedString};
use ratrix_theme::{palette, semantic, spacing, typography};

use crate::{
    rtc_bridge::{
        format_ui_gpu_display_name, RtcViewCommand, UiActiveRendererInfo, UiEncoderBackend,
    },
    shell::RatrixShell,
    style::{mono_rgb, mono_section_overline, semantic_rgb},
};

/// Pure presentation model for the active GPUI renderer row in Settings -> Graphics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveRendererRowSpec {
    pub label: &'static str,
    pub value: String,
    pub detail: Option<String>,
    pub show_software_fallback_badge: bool,
    pub warning_badge_label: Option<&'static str>,
}

/// Builds the monochrome display row spec for the actual active GPUI renderer.
/// Shows `[SOFTWARE FALLBACK]` warning badge iff `is_software_fallback == true`.
pub(crate) fn build_active_renderer_row_spec(
    info: Option<&UiActiveRendererInfo>,
) -> ActiveRendererRowSpec {
    let Some(info) = info else {
        return ActiveRendererRowSpec {
            label: "UI RENDERER",
            value: "Detecting active adapter...".to_owned(),
            detail: None,
            show_software_fallback_badge: false,
            warning_badge_label: None,
        };
    };

    let mut detail_parts = Vec::new();
    let device_type = info.device_type.trim();
    if !device_type.is_empty() {
        detail_parts.push(device_type.to_owned());
    }
    let driver = info.driver_name.trim();
    if !driver.is_empty() {
        detail_parts.push(format!("Driver: {driver}"));
    }
    let detail = (!detail_parts.is_empty()).then(|| detail_parts.join(" · "));

    ActiveRendererRowSpec {
        label: "UI RENDERER",
        value: info.display_summary(),
        detail,
        show_software_fallback_badge: info.is_software_fallback,
        warning_badge_label: info.is_software_fallback.then_some("[SOFTWARE FALLBACK]"),
    }
}

fn render_active_renderer_row(spec: ActiveRendererRowSpec) -> AnyElement {
    div()
        .id("settings-active-ui-renderer-row")
        .mb(px(spacing::SPACE_2))
        .px(px(spacing::SPACE_3))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(palette::BG_BASE))
        .border_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_MICRO))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(spec.label),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child(SharedString::from(spec.value)),
                        ),
                )
                .when_some(spec.warning_badge_label, |row, badge_label| {
                    row.child(
                        div()
                            .id("settings-software-fallback-badge")
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_MICRO))
                            .bg(semantic_rgb(semantic::WARN_BG))
                            .border_1()
                            .border_color(semantic_rgb(semantic::WARN_BORDER))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(semantic_rgb(semantic::WARN_FG))
                            .child(badge_label),
                    )
                }),
        )
        .when_some(spec.detail, |col, detail| {
            col.child(
                div()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child(SharedString::from(detail)),
            )
        })
        .into_any_element()
}

pub(super) fn render_graphics_encoding_tab(
    shell: &RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let active_renderer_row =
        render_active_renderer_row(build_active_renderer_row_spec(shell.active_renderer()));
    let rtc = shell.rtc_state();
    let prefs = &rtc.graphics_prefs;
    let available_encoders = rtc.hardware.available_encoders();
    let restart_needed = prefs.restart_required();

    let auto_gpu_selected = prefs.selected_ui_gpu_id.is_none();
    let default_enc = prefs.default_encoder_backend;
    let prompt_done = prefs.gpu_prompt_completed;

    let mut gpu_cards: Vec<AnyElement> = vec![render_gpu_choice_card(
        "settings-gpu-auto".to_owned(),
        "Auto · OS Default Adapter".to_owned(),
        "Uses your OS / Vulkan / DXGI default graphics adapter without forcing a device override."
            .to_owned(),
        None,
        auto_gpu_selected,
        prefs.active_startup_ui_gpu_id.is_none(),
        None,
        None,
        default_enc,
        prompt_done,
        cx,
    )];

    for gpu in &rtc.hardware.gpus {
        let is_selected = prefs.selected_ui_gpu_id.as_deref() == Some(gpu.id.as_str());
        let is_active_now = prefs.active_startup_ui_gpu_id.as_deref() == Some(gpu.id.as_str());
        let vram = gpu
            .dedicated_vram_mb
            .map(|mb| format!(" · {mb} MB VRAM"))
            .unwrap_or_default();
        let drv = gpu
            .driver_name
            .as_deref()
            .map(|d| format!(" · Driver: {d}"))
            .unwrap_or_default();
        let meta = Some(format!(
            "PCI {:04x}:{:04x}{vram}{drv}",
            gpu.vendor_id, gpu.device_id
        ));

        gpu_cards.push(render_gpu_choice_card(
            format!("settings-gpu-{}", gpu.id),
            format!(
                "{} · {}",
                gpu.class.tag(),
                format_ui_gpu_display_name(gpu.vendor, &gpu.name)
            ),
            gpu.tradeoff_description.clone(),
            meta,
            is_selected,
            is_active_now,
            Some(gpu.id.clone()),
            Some(gpu.device_id),
            default_enc,
            prompt_done,
            cx,
        ));
    }

    let sel_gpu_id = prefs.selected_ui_gpu_id.clone();
    let sel_gpu_dev = prefs.selected_ui_gpu_device_id;
    let auto_enc_selected = prefs.default_encoder_backend.is_none();
    let auto_codec_list = rtc
        .hardware
        .selectable_codecs()
        .into_iter()
        .map(|c| c.label())
        .collect::<Vec<_>>()
        .join(" / ");
    let auto_codec_summary = if auto_codec_list.is_empty() {
        "H.264 / VP8 / VP9".to_owned()
    } else {
        auto_codec_list
    };

    let mut encoder_cards: Vec<AnyElement> = vec![render_default_encoder_card(
        "settings-enc-auto".to_owned(),
        "Auto · Best Available Hardware".to_owned(),
        auto_codec_summary,
        "Automatically selects the highest-priority local hardware encoder compatible with each screenshare codec.".to_owned(),
        auto_enc_selected,
        sel_gpu_id.clone(),
        sel_gpu_dev,
        None,
        prompt_done,
        cx,
    )];

    for enc in available_encoders {
        let codecs = enc
            .supported_codecs
            .iter()
            .map(|c| c.label())
            .collect::<Vec<_>>()
            .join(" / ");
        let tag = if enc.is_hardware { "HW" } else { "SW" };
        encoder_cards.push(render_default_encoder_card(
            format!("settings-enc-{:?}", enc.backend),
            format!("{tag} · {}", enc.display_name),
            codecs,
            enc.vram_fps_tradeoff.clone(),
            prefs.default_encoder_backend == Some(enc.backend),
            sel_gpu_id.clone(),
            sel_gpu_dev,
            Some(enc.backend),
            prompt_done,
            cx,
        ));
    }

    let auto_watch = shell.rtc_state().auto_watch_screenshares;
    let auto_watch_row = div()
        .id("settings-auto-watch-screenshares-toggle")
        .cursor_pointer()
        .px(px(spacing::SPACE_3))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(palette::BG_BASE))
        .border_1()
        .border_color(mono_rgb(if auto_watch {
            palette::PURE_WHITE
        } else {
            palette::BORDER_SUBTLE
        }))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spacing::SPACE_3))
        .hover(|s| s.border_color(mono_rgb(palette::BORDER_BRIGHT)))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.dispatch_rtc(RtcViewCommand::SetAutoWatchScreenshares(!auto_watch));
            cx.notify();
        }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex_shrink_0()
                        .w(px(14.0))
                        .h(px(14.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .border_1()
                        .border_color(mono_rgb(if auto_watch {
                            palette::PURE_WHITE
                        } else {
                            palette::BORDER_STRONG
                        }))
                        .bg(mono_rgb(if auto_watch {
                            palette::PURE_WHITE
                        } else {
                            palette::BG_VOID
                        }))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::INVERT_FG))
                        .when(auto_watch, |box_el| box_el.child("x")),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .font_family(typography::FONT_UI_SANS)
                                .text_size(px(typography::TEXT_SM))
                                .text_color(mono_rgb(if auto_watch {
                                    palette::PURE_WHITE
                                } else {
                                    palette::TEXT_SECONDARY
                                }))
                                .child("Auto-watch incoming screenshares"),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child("When off, incoming video and stream audio stay unsubscribed until you click Watch Stream."),
                        ),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .whitespace_nowrap()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_2XS))
                .font_weight(FontWeight::BOLD)
                .text_color(mono_rgb(if auto_watch {
                    palette::PURE_WHITE
                } else {
                    palette::TEXT_MUTED
                }))
                .child(if auto_watch { "[ON]" } else { "[OFF]" }),
        );

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_4))
        .child(
            div()
                .flex()
                .flex_col()
                .child(div().pb(px(spacing::SPACE_2)).child(mono_section_overline(
                    "UI Renderer GPU (Applied on Startup)",
                )))
                .child(active_renderer_row)
                .when(restart_needed, |col| {
                    col.child(
                        div()
                            .mb(px(spacing::SPACE_2))
                            .p(px(spacing::SPACE_2))
                            .bg(mono_rgb(palette::PURE_WHITE))
                            .text_color(mono_rgb(palette::INVERT_FG))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .font_weight(FontWeight::BOLD)
                            .child("Restart Ratrix to apply the selected UI renderer GPU"),
                    )
                })
                .children(gpu_cards),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .child(div().pb(px(spacing::SPACE_2)).child(mono_section_overline(
                    "Default Screenshare Encoder (Host Probed)",
                )))
                .children(encoder_cards),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .pb(px(spacing::SPACE_2))
                        .child(mono_section_overline("Incoming Screenshares")),
                )
                .child(auto_watch_row),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_gpu_choice_card(
    id: String,
    title: String,
    description: String,
    meta: Option<String>,
    is_selected: bool,
    is_active_now: bool,
    gpu_id: Option<String>,
    gpu_device_id: Option<u32>,
    default_encoder: Option<UiEncoderBackend>,
    prompt_done: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    div()
        .id(SharedString::from(id))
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
        .on_click(cx.listener(move |this, _, _, _| {
            this.dispatch_rtc(RtcViewCommand::SaveGraphicsPreferences {
                ui_gpu_id: gpu_id.clone(),
                ui_gpu_device_id: gpu_device_id,
                default_encoder,
                mark_prompt_completed: prompt_done,
            });
        }))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_SM))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(SharedString::from(title)),
                )
                .child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .when(is_active_now, |row| {
                            row.child(
                                div()
                                    .px(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BG_BASE))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                    .child("Active"),
                            )
                        })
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
                                .child(if is_selected { "Saved" } else { "Select" }),
                        ),
                ),
        )
        .when_some(meta, |col, m| {
            col.child(
                div()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child(SharedString::from(m)),
            )
        })
        .child(
            div()
                .font_family(typography::FONT_UI_SANS)
                .text_size(px(typography::TEXT_SM))
                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                .child(SharedString::from(description)),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_default_encoder_card(
    id: String,
    title: String,
    codecs: String,
    tradeoff: String,
    is_selected: bool,
    selected_gpu_id: Option<String>,
    selected_gpu_device_id: Option<u32>,
    backend: Option<UiEncoderBackend>,
    prompt_done: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    div()
        .id(SharedString::from(id))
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
        .on_click(cx.listener(move |this, _, _, _| {
            this.encoder_rack_form.draft.preferred_backend = backend;
            this.dispatch_rtc(RtcViewCommand::SaveGraphicsPreferences {
                ui_gpu_id: selected_gpu_id.clone(),
                ui_gpu_device_id: selected_gpu_device_id,
                default_encoder: backend,
                mark_prompt_completed: prompt_done,
            });
        }))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_SM))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(SharedString::from(title)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(if is_selected {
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
                .text_size(px(typography::TEXT_SM))
                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                .child(SharedString::from(tradeoff)),
        )
        .into_any_element()
}
