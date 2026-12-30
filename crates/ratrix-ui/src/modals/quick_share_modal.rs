//! Sharp `0px` monochrome Quick-Share Defaults configuration modal.
//!
//! Accessible from **Settings → Keybindings** (`[CONFIGURE QUICK SHARE]` next to
//! `Toggle Screenshare`) and the Encoder Rack (`[QUICK SHARE]`). Capture mode is
//! strictly locked to entire-screen (monitor-only) sharing.

use gpui::{
    div, prelude::*, px, AnyElement, App, Context, Entity, FontWeight, MouseButton, SharedString,
};
use ratrix_theme::{palette, semantic, spacing, typography};

use crate::{
    components::text_input::MonoTextInput,
    rtc_bridge::{
        parse_bitrate_input_bps, quick_share_auto_bitrate_kbps, QuickShareDefaults, RtcViewCommand,
        UiCaptureTarget, UiEncoderBackend, UiFrameRatePreset, UiHardwareCapabilities,
        UiResolutionPreset, UiVideoCodec,
    },
    shell::RatrixShell,
    style::{
        modal_scrim_bg, mono_cta_button, mono_ghost_button, mono_hairline_h, mono_modal_header,
        mono_rgb, mono_section_overline, mono_toggle_button, semantic_rgb,
    },
};

const QUICK_SHARE_MODAL_WIDTH: f32 = 560.0;
const QUICK_SHARE_MODAL_HEIGHT: f32 = 520.0;

const QUICK_SHARE_RESOLUTIONS: [UiResolutionPreset; 4] = [
    UiResolutionPreset::Native,
    UiResolutionPreset::P1440,
    UiResolutionPreset::P1080,
    UiResolutionPreset::P720,
];

const QUICK_SHARE_FPS_OPTIONS: [UiFrameRatePreset; 2] =
    [UiFrameRatePreset::Fps30, UiFrameRatePreset::Fps60];

const QUICK_SHARE_BITRATE_PRESETS_KBPS: [(&str, u32); 5] = [
    ("3.5M", 3_500),
    ("6M", 6_000),
    ("9.5M", 9_500),
    ("12M", 12_000),
    ("15M", 15_000),
];

/// Platform-aware Default Display selector mode derived from discovered capture targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickShareDisplayUiMode<'a> {
    /// X11 / Windows host with 2+ enumerated monitors: user can select Auto (Primary) or a specific monitor.
    MultiMonitor(Vec<&'a UiCaptureTarget>),
    /// Single monitor (or fallback when no portal exists): show non-editable `"Entire Desktop (Primary Monitor)"`.
    SingleMonitor(Option<&'a UiCaptureTarget>),
    /// Linux Wayland portal-only environment: manage persisted `persist_mode = 2` monitor-only restore token.
    WaylandPortal { has_saved_token: bool },
}

/// Pure classifier deciding how the Default Display row renders for the current host targets.
/// Strictly ignores `WINDOW` targets so Quick-Share can never be configured to a single window.
pub fn resolve_quick_share_display_ui_mode<'a>(
    capture_targets: &'a [UiCaptureTarget],
    saved_wayland_token: Option<&str>,
) -> QuickShareDisplayUiMode<'a> {
    let monitors: Vec<&UiCaptureTarget> = capture_targets
        .iter()
        .filter(|t| t.kind_tag == "MONITOR")
        .collect();
    if monitors.len() > 1 {
        return QuickShareDisplayUiMode::MultiMonitor(monitors);
    }
    if monitors.len() == 1 {
        return QuickShareDisplayUiMode::SingleMonitor(Some(monitors[0]));
    }
    let has_portal = capture_targets.iter().any(|t| t.kind_tag == "PORTAL");
    if has_portal {
        let has_saved_token = saved_wayland_token
            .map(str::trim)
            .is_some_and(|t| !t.is_empty());
        QuickShareDisplayUiMode::WaylandPortal { has_saved_token }
    } else {
        QuickShareDisplayUiMode::SingleMonitor(None)
    }
}

/// Interactive draft form state for the Quick-Share Defaults modal.
pub struct QuickShareConfigFormState {
    pub draft: QuickShareDefaults,
    pub bitrate_is_custom: bool,
    pub bitrate_input: Entity<MonoTextInput>,
    pub validation_error: Option<String>,
}

impl QuickShareConfigFormState {
    pub fn new(initial: &QuickShareDefaults, cx: &mut Context<RatrixShell>) -> Self {
        let draft = initial.sanitized();
        let bitrate_is_custom = draft.bitrate_kbps.is_some();
        let initial_text = draft
            .bitrate_kbps
            .map(|k| k.to_string())
            .unwrap_or_else(|| quick_share_auto_bitrate_kbps(draft.resolution).to_string());
        let bitrate_input = cx.new(|cx| {
            let mut input = MonoTextInput::new("kbps or M (e.g. 6000 or 12M)", false, true, cx);
            input.set_text(initial_text, cx);
            input
        });
        Self {
            draft,
            bitrate_is_custom,
            bitrate_input,
            validation_error: None,
        }
    }

    pub fn hydrate_from(&mut self, saved: &QuickShareDefaults, cx: &mut Context<RatrixShell>) {
        self.draft = saved.sanitized();
        self.bitrate_is_custom = self.draft.bitrate_kbps.is_some();
        let text = self
            .draft
            .bitrate_kbps
            .map(|k| k.to_string())
            .unwrap_or_else(|| quick_share_auto_bitrate_kbps(self.draft.resolution).to_string());
        self.bitrate_input
            .update(cx, |inp, cx| inp.set_text(text, cx));
        self.validation_error = None;
    }

    pub fn sync_wayland_token(&mut self, token: Option<String>) {
        self.draft.wayland_quick_share_restore_token = token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned);
    }

    pub fn select_resolution(&mut self, res: UiResolutionPreset, cx: &mut Context<RatrixShell>) {
        self.draft.resolution = res;
        if !self.bitrate_is_custom {
            let auto_kbps = quick_share_auto_bitrate_kbps(res);
            self.bitrate_input
                .update(cx, |inp, cx| inp.set_text(auto_kbps.to_string(), cx));
        }
        self.validation_error = None;
        cx.notify();
    }

    pub fn select_auto_bitrate(&mut self, cx: &mut Context<RatrixShell>) {
        self.bitrate_is_custom = false;
        self.draft.bitrate_kbps = None;
        let auto_kbps = quick_share_auto_bitrate_kbps(self.draft.resolution);
        self.bitrate_input
            .update(cx, |inp, cx| inp.set_text(auto_kbps.to_string(), cx));
        self.validation_error = None;
        cx.notify();
    }

    pub fn apply_bitrate_preset(&mut self, kbps: u32, cx: &mut Context<RatrixShell>) {
        self.bitrate_is_custom = true;
        self.draft.bitrate_kbps = Some(kbps);
        self.bitrate_input
            .update(cx, |inp, cx| inp.set_text(kbps.to_string(), cx));
        self.validation_error = None;
        cx.notify();
    }

    pub fn build_validated(
        &mut self,
        hardware: &UiHardwareCapabilities,
        cx: &App,
    ) -> Result<QuickShareDefaults, String> {
        let mut out = self.draft.sanitized();
        if self.bitrate_is_custom {
            let raw = self.bitrate_input.read(cx).text().to_owned();
            let bps = parse_bitrate_input_bps(&raw)?;
            out.bitrate_kbps = Some((bps / 1_000) as u32);
        } else {
            out.bitrate_kbps = None;
        }
        if let Some(codec) = out.codec {
            if !hardware.is_codec_selectable(codec) && !hardware.selectable_codecs().is_empty() {
                return Err(format!(
                    "{} is not supported by detected GPU / encoder runtime.",
                    codec.label()
                ));
            }
        }
        out.sanitize_in_place();
        self.draft = out.clone();
        self.validation_error = None;
        Ok(out)
    }
}

/// Renders the Quick-Share Defaults configuration overlay (`0px` sharp monochrome).
pub fn render_quick_share_modal(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let rtc = shell.rtc_state();
    let form = &shell.quick_share_form;
    let draft = &form.draft;
    let effective_codec = draft.codec.unwrap_or(UiVideoCodec::H264);
    let selectable_codecs = {
        let probed = rtc.hardware.selectable_codecs();
        if probed.is_empty() {
            vec![UiVideoCodec::H264, UiVideoCodec::Vp8, UiVideoCodec::Vp9]
        } else {
            probed
        }
    };
    let compatible_encoders = rtc.hardware.available_encoders_for_codec(effective_codec);
    let auto_kbps = quick_share_auto_bitrate_kbps(draft.resolution);

    let display_mode = resolve_quick_share_display_ui_mode(
        &rtc.capture_targets,
        draft.wayland_quick_share_restore_token.as_deref(),
    );

    let display_section: AnyElement = match display_mode {
        QuickShareDisplayUiMode::MultiMonitor(monitors) => {
            let is_auto = draft.default_monitor_id.is_none();
            let mut chips: Vec<AnyElement> = Vec::with_capacity(monitors.len() + 1);
            chips.push(
                mono_toggle_button("qs-mon-auto", "[AUTO (PRIMARY)]", is_auto)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.quick_share_form.draft.default_monitor_id = None;
                        cx.notify();
                    }))
                    .into_any_element(),
            );
            for (idx, mon) in monitors.iter().enumerate() {
                let is_sel = draft.default_monitor_id.as_deref() == Some(mon.id.as_str());
                let mon_id = mon.id.clone();
                let label = match mon.resolution_label.as_deref() {
                    Some(res) => format!("{} ({res})", mon.name),
                    None => mon.name.clone(),
                };
                chips.push(
                    mono_toggle_button(
                        SharedString::from(format!("qs-mon-{idx}")),
                        label,
                        is_sel,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.quick_share_form.draft.default_monitor_id = Some(mon_id.clone());
                        cx.notify();
                    }))
                    .into_any_element(),
                );
            }
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(spacing::SPACE_1))
                        .children(chips),
                )
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child("Entire screen only — falls back to primary monitor if disconnected"),
                )
                .into_any_element()
        }
        QuickShareDisplayUiMode::SingleMonitor(mon_opt) => {
            let detail = mon_opt.map(|m| match m.resolution_label.as_deref() {
                Some(res) => format!("{} ({res})", m.name),
                None => m.name.clone(),
            });
            div()
                .px(px(spacing::SPACE_2))
                .py(px(spacing::SPACE_2))
                .bg(mono_rgb(palette::BG_BASE))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .child("Entire Desktop (Primary Monitor)"),
                )
                .when_some(detail, |row, d| {
                    row.child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(SharedString::from(d)),
                    )
                })
                .into_any_element()
        }
        QuickShareDisplayUiMode::WaylandPortal { has_saved_token } => div()
            .p(px(spacing::SPACE_2))
            .bg(mono_rgb(palette::BG_BASE))
            .border_1()
            .border_color(mono_rgb(palette::BORDER_SUBTLE))
            .flex()
            .flex_col()
            .gap(px(spacing::SPACE_2))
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
                            .text_color(if has_saved_token {
                                semantic_rgb(semantic::OK_FG)
                            } else {
                                mono_rgb(palette::TEXT_SECONDARY)
                            })
                            .child(if has_saved_token {
                                "SAVED DISPLAY READY (ZERO-PROMPT)"
                            } else {
                                "NO DEFAULT DISPLAY SAVED"
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(spacing::SPACE_1))
                            .flex_shrink_0()
                            .child(
                                mono_cta_button(
                                    "qs-wayland-pick-display",
                                    "[CHOOSE DEFAULT DISPLAY]",
                                    true,
                                )
                                .on_click(cx.listener(|this, _, _, _| {
                                    this.dispatch_rtc(RtcViewCommand::PickWaylandQuickShareDisplay);
                                })),
                            )
                            .when(has_saved_token, |row| {
                                row.child(
                                    mono_ghost_button(
                                        "qs-wayland-clear-display",
                                        "[CLEAR SAVED DISPLAY]",
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.quick_share_form
                                            .draft
                                            .wayland_quick_share_restore_token = None;
                                        this.dispatch_rtc(
                                            RtcViewCommand::ClearWaylandQuickShareToken,
                                        );
                                        cx.notify();
                                    })),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .font_family(typography::FONT_UI_SANS)
                    .text_size(px(typography::TEXT_XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child(if has_saved_token {
                        "Pressing Toggle Screenshare shares your saved monitor immediately via Wayland portal restore token."
                    } else {
                        "Choose a monitor now, or press Toggle Screenshare in a call to pick once and save automatically."
                    }),
            )
            .into_any_element(),
    };

    let res_buttons: Vec<AnyElement> = QUICK_SHARE_RESOLUTIONS
        .into_iter()
        .map(|res| {
            mono_toggle_button(
                SharedString::from(format!("qs-res-{}", res.label())),
                res.label(),
                draft.resolution == res,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.quick_share_form.select_resolution(res, cx);
            }))
            .into_any_element()
        })
        .collect();

    let fps_buttons: Vec<AnyElement> = QUICK_SHARE_FPS_OPTIONS
        .into_iter()
        .map(|fps| {
            mono_toggle_button(
                SharedString::from(format!("qs-fps-{}", fps.as_u32())),
                fps.label(),
                draft.fps == fps,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.quick_share_form.draft.fps = fps;
                cx.notify();
            }))
            .into_any_element()
        })
        .collect();

    let bitrate_buttons: Vec<AnyElement> = std::iter::once(
        mono_toggle_button(
            "qs-br-auto",
            SharedString::from(format!("AUTO ({auto_kbps} kbps)")),
            !form.bitrate_is_custom,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.quick_share_form.select_auto_bitrate(cx);
        }))
        .into_any_element(),
    )
    .chain(
        QUICK_SHARE_BITRATE_PRESETS_KBPS
            .into_iter()
            .map(|(label, kbps)| {
                let active = form.bitrate_is_custom && draft.bitrate_kbps == Some(kbps);
                mono_toggle_button(SharedString::from(format!("qs-br-{kbps}")), label, active)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.quick_share_form.apply_bitrate_preset(kbps, cx);
                    }))
                    .into_any_element()
            }),
    )
    .collect();

    let codec_buttons: Vec<AnyElement> = std::iter::once(
        mono_toggle_button("qs-codec-auto", "AUTO (H.264)", draft.codec.is_none())
            .on_click(cx.listener(|this, _, _, cx| {
                this.quick_share_form.draft.codec = None;
                cx.notify();
            }))
            .into_any_element(),
    )
    .chain(selectable_codecs.into_iter().map(|codec| {
        mono_toggle_button(
            SharedString::from(format!("qs-codec-{}", codec.label())),
            codec.label(),
            draft.codec == Some(codec),
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            this.quick_share_form.draft.codec = Some(codec);
            if let Some(pref) = this.quick_share_form.draft.encoder_backend {
                let still_ok = this
                    .rtc_state()
                    .hardware
                    .available_encoders_for_codec(codec)
                    .iter()
                    .any(|e| e.backend == pref);
                if !still_ok {
                    this.quick_share_form.draft.encoder_backend = None;
                }
            }
            this.quick_share_form.validation_error = None;
            cx.notify();
        }))
        .into_any_element()
    }))
    .collect();

    let encoder_buttons: Vec<AnyElement> = std::iter::once(
        mono_toggle_button(
            "qs-enc-auto",
            "Auto — Best Available",
            draft.encoder_backend.is_none(),
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.quick_share_form.draft.encoder_backend = None;
            cx.notify();
        }))
        .into_any_element(),
    )
    .chain(compatible_encoders.into_iter().map(|enc| {
        let backend: UiEncoderBackend = enc.backend;
        let tag = if enc.is_hardware { "HW" } else { "SW" };
        let label = format!("{tag} · {}", enc.display_name);
        mono_toggle_button(
            SharedString::from(format!("qs-enc-{backend:?}")),
            label,
            draft.encoder_backend == Some(backend),
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            this.quick_share_form.draft.encoder_backend = Some(backend);
            cx.notify();
        }))
        .into_any_element()
    }))
    .collect();

    let audio_on = draft.include_system_audio;
    let summary_copy = format!(
        "{} · {} · {} kbps · Audio {}",
        draft.resolution.label(),
        draft.fps.label(),
        draft.effective_bitrate_kbps(),
        if audio_on { "ON" } else { "OFF" }
    );

    div()
        .id("quick-share-modal-backdrop")
        .occlude()
        .absolute()
        .inset_0()
        .bg(modal_scrim_bg())
        .flex()
        .items_center()
        .justify_center()
        .p(px(spacing::SPACE_4))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.close_quick_share_config_modal(cx);
            }),
        )
        .child(
            div()
                .id("quick-share-modal-panel")
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .w(px(QUICK_SHARE_MODAL_WIDTH))
                .h(px(QUICK_SHARE_MODAL_HEIGHT))
                .max_w_full()
                .max_h_full()
                .overflow_hidden()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .flex_col()
                .child(div().flex_shrink_0().child(mono_modal_header(
                    "Quick-Share Defaults (Toggle Screenshare Keybind)",
                    "quick-share-close-btn",
                    cx.listener(|this, _, _, cx| {
                        this.close_quick_share_config_modal(cx);
                    }),
                )))
                .child(
                    div()
                        .id("quick-share-modal-scroll")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .p(px(spacing::SPACE_4))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_3))
                        .child(
                            div()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_BASE))
                                .border_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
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
                                        .child("CAPTURE MODE: ENTIRE SCREEN ONLY (LOCKED)"),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child("INSTANT KEYBIND START"),
                                ),
                        )
                        // Default Display
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_1))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(mono_section_overline("Default Display"))
                                        .child(
                                            mono_ghost_button(
                                                "qs-refresh-displays",
                                                "[REFRESH]",
                                            )
                                            .on_click(cx.listener(|this, _, _, _| {
                                                this.dispatch_rtc(
                                                    RtcViewCommand::RefreshCaptureTargets,
                                                );
                                            })),
                                        ),
                                )
                                .child(display_section),
                        )
                        .child(mono_hairline_h())
                        // Resolution + FPS
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_start()
                                .gap(px(spacing::SPACE_4))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(spacing::SPACE_1))
                                        .child(mono_section_overline("Resolution"))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_wrap()
                                                .gap(px(spacing::SPACE_1))
                                                .children(res_buttons),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(spacing::SPACE_1))
                                        .child(mono_section_overline("FPS"))
                                        .child(
                                            div()
                                                .flex()
                                                .gap(px(spacing::SPACE_1))
                                                .children(fps_buttons),
                                        ),
                                ),
                        )
                        // Bitrate
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_1))
                                .child(mono_section_overline("Max Bitrate (Auto Matched or Custom kbps)"))
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(spacing::SPACE_1))
                                        .children(bitrate_buttons),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(spacing::SPACE_2))
                                        .child(
                                            div()
                                                .w(px(160.0))
                                                .child(form.bitrate_input.clone()),
                                        )
                                        .child(
                                            mono_ghost_button("qs-br-use-custom", "[USE CUSTOM]")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    let raw = this
                                                        .quick_share_form
                                                        .bitrate_input
                                                        .read(cx)
                                                        .text()
                                                        .to_owned();
                                                    match parse_bitrate_input_bps(&raw) {
                                                        Ok(bps) => {
                                                            let kbps = (bps / 1_000) as u32;
                                                            this.quick_share_form
                                                                .apply_bitrate_preset(kbps, cx);
                                                        }
                                                        Err(err) => {
                                                            this.quick_share_form
                                                                .bitrate_is_custom = true;
                                                            this.quick_share_form
                                                                .validation_error = Some(err);
                                                            cx.notify();
                                                        }
                                                    }
                                                })),
                                        ),
                                ),
                        )
                        // System Audio
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .child(mono_section_overline("System Audio"))
                                        .child(
                                            div()
                                                .font_family(typography::FONT_UI_SANS)
                                                .text_size(px(typography::TEXT_XS))
                                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                                .child("All desktop audio (Ratrix & EasyEffects always excluded)"),
                                        ),
                                )
                                .child(
                                    mono_toggle_button(
                                        "qs-system-audio-toggle",
                                        if audio_on {
                                            "[SYSTEM AUDIO: ON]"
                                        } else {
                                            "[SYSTEM AUDIO: OFF]"
                                        },
                                        audio_on,
                                    )
                                    .flex_shrink_0()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.quick_share_form.draft.include_system_audio =
                                            !this.quick_share_form.draft.include_system_audio;
                                        cx.notify();
                                    })),
                                ),
                        )
                        .child(mono_hairline_h())
                        // Codec + Encoder
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(spacing::SPACE_1))
                                        .child(mono_section_overline("Codec"))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_wrap()
                                                .gap(px(spacing::SPACE_1))
                                                .children(codec_buttons),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(spacing::SPACE_1))
                                        .child(mono_section_overline("Encoder Backend"))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_wrap()
                                                .gap(px(spacing::SPACE_1))
                                                .children(encoder_buttons),
                                        ),
                                ),
                        )
                        .when_some(form.validation_error.clone(), |col, err| {
                            col.child(
                                div()
                                    .pl(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BG_VOID))
                                    .border_l_2()
                                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                    .child(SharedString::from(format!("Error: {err}"))),
                            )
                        }),
                )
                // Footer Action Bar
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px(spacing::SPACE_4))
                        .py(px(spacing::SPACE_2))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_t_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(SharedString::from(summary_copy)),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_2))
                                .flex_shrink_0()
                                .child(
                                    mono_ghost_button("qs-cancel-btn", "[CANCEL]")
                                        .flex_shrink_0()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.close_quick_share_config_modal(cx);
                                        })),
                                )
                                .child(
                                    mono_cta_button("qs-save-btn", "[SAVE DEFAULTS]", true)
                                        .flex_shrink_0()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.save_quick_share_defaults(cx);
                                        })),
                                ),
                        ),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_share_defaults_serde_auto_bitrate_and_monitor_selection() {
        // 1. Empty JSON object deserializes with full backward-compatible defaults.
        let from_empty: QuickShareDefaults = serde_json::from_str("{}").expect("parse empty json");
        assert_eq!(from_empty, QuickShareDefaults::default());
        assert_eq!(from_empty.resolution, UiResolutionPreset::Native);
        assert_eq!(from_empty.fps, UiFrameRatePreset::Fps30);
        assert_eq!(from_empty.bitrate_kbps, None);
        assert!(from_empty.include_system_audio);
        assert_eq!(from_empty.codec, None);
        assert_eq!(from_empty.encoder_backend, None);
        assert_eq!(from_empty.default_monitor_id, None);
        assert_eq!(from_empty.wayland_quick_share_restore_token, None);

        // 2. Resolution-matched Auto bitrate lookup (720p -> 3500, 1080p -> 6000, 1440p -> 9500, Native -> 12000).
        assert_eq!(
            quick_share_auto_bitrate_kbps(UiResolutionPreset::P720),
            3_500
        );
        assert_eq!(
            quick_share_auto_bitrate_kbps(UiResolutionPreset::P1080),
            6_000
        );
        assert_eq!(
            quick_share_auto_bitrate_kbps(UiResolutionPreset::P1440),
            9_500
        );
        assert_eq!(
            quick_share_auto_bitrate_kbps(UiResolutionPreset::Native),
            12_000
        );
        let mut qs = QuickShareDefaults::default();
        assert_eq!(qs.effective_bitrate_kbps(), 12_000);
        qs.resolution = UiResolutionPreset::P1080;
        assert_eq!(qs.effective_bitrate_kbps(), 6_000);
        qs.bitrate_kbps = Some(8_500);
        assert_eq!(qs.effective_bitrate_kbps(), 8_500);

        // 3. Sanitization rejects window targets (entire screen only) and clamps bitrate.
        qs.default_monitor_id = Some("window:123:Firefox".to_owned());
        qs.bitrate_kbps = Some(99_999);
        qs.sanitize_in_place();
        assert_eq!(qs.default_monitor_id, None);
        assert_eq!(qs.bitrate_kbps, Some(25_000));

        // 4. Multi-monitor vs single-monitor vs Wayland portal UI mode detection.
        let two_monitors = vec![
            UiCaptureTarget {
                id: "monitor:0:DP-1".to_owned(),
                name: "DP-1".to_owned(),
                kind_tag: "MONITOR".to_owned(),
                resolution_label: Some("2560x1440".to_owned()),
            },
            UiCaptureTarget {
                id: "monitor:1:HDMI-1".to_owned(),
                name: "HDMI-1".to_owned(),
                kind_tag: "MONITOR".to_owned(),
                resolution_label: Some("1920x1080".to_owned()),
            },
            UiCaptureTarget {
                id: "window:42:Browser".to_owned(),
                name: "Browser".to_owned(),
                kind_tag: "WINDOW".to_owned(),
                resolution_label: None,
            },
        ];
        match resolve_quick_share_display_ui_mode(&two_monitors, None) {
            QuickShareDisplayUiMode::MultiMonitor(mons) => assert_eq!(mons.len(), 2),
            other => panic!("expected MultiMonitor, got {other:?}"),
        }
        assert!(matches!(
            resolve_quick_share_display_ui_mode(&two_monitors[..1], None),
            QuickShareDisplayUiMode::SingleMonitor(Some(_))
        ));

        let wayland_only = vec![UiCaptureTarget {
            id: "xdg-portal-picker".to_owned(),
            name: "Wayland Portal Picker".to_owned(),
            kind_tag: "PORTAL".to_owned(),
            resolution_label: None,
        }];
        assert_eq!(
            resolve_quick_share_display_ui_mode(&wayland_only, None),
            QuickShareDisplayUiMode::WaylandPortal {
                has_saved_token: false
            }
        );
        assert_eq!(
            resolve_quick_share_display_ui_mode(&wayland_only, Some("tok-123")),
            QuickShareDisplayUiMode::WaylandPortal {
                has_saved_token: true
            }
        );

        // 5. Monitor target resolution selects configured monitor or falls back to primary if disconnected.
        qs.default_monitor_id = Some("monitor:1:HDMI-1".to_owned());
        assert_eq!(
            qs.resolve_monitor_target_id(&two_monitors),
            Some("monitor:1:HDMI-1")
        );
        qs.default_monitor_id = Some("monitor:9:Disconnected".to_owned());
        assert_eq!(
            qs.resolve_monitor_target_id(&two_monitors),
            Some("monitor:0:DP-1")
        );

        // 6. Built ScreenshareConfig is ALWAYS entire-screen (never dual-app, all desktop audio).
        let cfg = qs.build_screenshare_config(&UiHardwareCapabilities::default(), &two_monitors);
        assert!(!cfg.dual_share.enabled);
        assert_eq!(
            cfg.selected_capture_target_id.as_deref(),
            Some("monitor:0:DP-1")
        );
        assert!(cfg.include_system_audio);
        assert!(cfg.audio_filter.app_ids.is_empty());
    }
}
