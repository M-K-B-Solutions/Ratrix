//! Screenshare Encoder Rack & Per-Participant Independent Audio Mixer Drawer (`SPEC.md` §4.4).

use gpui::{
    div, prelude::*, px, AnyElement, App, Context, Entity, FontWeight, MouseButton, SharedString,
};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    components::{
        mono_slider::{render_mono_slider_bar, MonoSliderConfig},
        text_input::MonoTextInput,
    },
    rtc_bridge::{
        format_volume_percent, parse_bitrate_input_bps, recommended_bitrate_bps, RtcViewCommand,
        UiEncoderBackend, UiFrameRatePreset, UiHardwareCapabilities, UiResolutionPreset,
        UiScreenshareConfig, UiVideoCodec, MAX_PARTICIPANT_VOL, MIN_PARTICIPANT_VOL,
    },
    shell::RatrixShell,
    style::{
        modal_scrim_bg, mono_cta_button, mono_ghost_button, mono_hairline_h, mono_rgb,
        mono_screenshare_audio_badge, mono_section_overline, mono_toggle_button,
    },
    views::{
        call_stage::should_show_remote_screenshare_audio_badge,
        soundboard_panel::render_soundboard_panel,
    },
};

const BITRATE_PRESETS_BPS: [(&str, u64); 6] = [
    ("2.5M", 2_500_000),
    ("4.5M", 4_500_000),
    ("6.5M", 6_500_000),
    ("10M", 10_000_000),
    ("15M", 15_000_000),
    ("25M", 25_000_000),
];

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum EncoderRackTab {
    #[default]
    Encoder,
    Mixer,
    Soundboard,
}

/// Pure trigger predicate for lazy capture & app-audio target discovery when interacting with
/// the Encoder Rack drawer (keeps Ratrix idle on startup and while only using the Audio Mixer).
#[inline]
pub const fn should_refresh_targets_on_encoder_rack_action(
    opening_drawer: bool,
    prev_tab: EncoderRackTab,
    next_tab: EncoderRackTab,
    targets_empty: bool,
) -> bool {
    matches!(next_tab, EncoderRackTab::Encoder)
        && (opening_drawer || !matches!(prev_tab, EncoderRackTab::Encoder) || targets_empty)
}

/// Label for the pre-share system audio toggle in the Encoder Rack.
#[inline]
pub const fn pre_share_system_audio_label(include_system_audio: bool) -> &'static str {
    if include_system_audio {
        "[SYSTEM AUDIO: ON]"
    } else {
        "[SYSTEM AUDIO: OFF]"
    }
}

/// Flips `draft.include_system_audio` and returns the new state.
#[inline]
pub fn toggle_draft_system_audio(draft: &mut UiScreenshareConfig) -> bool {
    draft.include_system_audio = !draft.include_system_audio;
    draft.include_system_audio
}

/// Pure validation for a draft [`UiScreenshareConfig`] before dispatching `StartScreenshare` / `UpdateScreenshare`.
pub fn validate_screenshare_draft(
    draft: &UiScreenshareConfig,
    bitrate_raw: &str,
    hardware: &UiHardwareCapabilities,
) -> Result<UiScreenshareConfig, String> {
    let bps = parse_bitrate_input_bps(bitrate_raw)?;
    if !hardware.is_codec_selectable(draft.codec) {
        return Err(format!(
            "{} is not supported by detected GPU / encoder runtime.",
            draft.codec.label()
        ));
    }
    let mut validated = draft.clone();
    validated.max_bitrate_bps = bps;
    validated.simulcast = false;
    Ok(validated)
}

/// Interactive state for the Screenshare Encoder Rack & Per-Participant Mixer drawer.
pub struct EncoderRackFormState {
    pub tab: EncoderRackTab,
    pub draft: UiScreenshareConfig,
    pub bitrate_input: Entity<MonoTextInput>,
    pub bitrate_custom: bool,
    pub validation_error: Option<String>,
}

impl EncoderRackFormState {
    pub fn new(
        default_encoder: Option<UiEncoderBackend>,
        default_codec: Option<UiVideoCodec>,
        hardware: &UiHardwareCapabilities,
        cx: &mut Context<RatrixShell>,
    ) -> Self {
        let mut draft = UiScreenshareConfig {
            codec: default_codec.unwrap_or(UiVideoCodec::H264),
            preferred_backend: default_encoder,
            simulcast: false,
            include_system_audio: false,
            ..Default::default()
        };
        coerce_draft_for_hardware(&mut draft, hardware);

        let initial_kbps = (draft.max_bitrate_bps / 1_000).to_string();
        let bitrate_input = cx.new(|cx| {
            let mut input = MonoTextInput::new("kbps or Mbps (e.g. 6500 or 6.5M)", false, true, cx);
            input.set_text(initial_kbps, cx);
            input
        });

        Self {
            tab: EncoderRackTab::Encoder,
            draft,
            bitrate_input,
            bitrate_custom: false,
            validation_error: None,
        }
    }

    pub fn coerce_for_hardware(&mut self, hardware: &UiHardwareCapabilities) {
        coerce_draft_for_hardware(&mut self.draft, hardware);
    }

    pub fn select_resolution(&mut self, res: UiResolutionPreset, cx: &mut Context<RatrixShell>) {
        self.draft.resolution = res;
        if !self.bitrate_custom {
            let rec = recommended_bitrate_bps(res, self.draft.fps);
            self.draft.max_bitrate_bps = rec;
            self.bitrate_input
                .update(cx, |inp, cx| inp.set_text((rec / 1_000).to_string(), cx));
        }
        self.validation_error = None;
        cx.notify();
    }

    pub fn select_fps(&mut self, fps: UiFrameRatePreset, cx: &mut Context<RatrixShell>) {
        self.draft.fps = fps;
        if !self.bitrate_custom {
            let rec = recommended_bitrate_bps(self.draft.resolution, fps);
            self.draft.max_bitrate_bps = rec;
            self.bitrate_input
                .update(cx, |inp, cx| inp.set_text((rec / 1_000).to_string(), cx));
        }
        self.validation_error = None;
        cx.notify();
    }

    pub fn apply_bitrate_preset(&mut self, bps: u64, cx: &mut Context<RatrixShell>) {
        self.bitrate_custom = true;
        self.draft.max_bitrate_bps = bps;
        self.bitrate_input
            .update(cx, |inp, cx| inp.set_text((bps / 1_000).to_string(), cx));
        self.validation_error = None;
        cx.notify();
    }

    pub fn build_validated_config(
        &mut self,
        hardware: &UiHardwareCapabilities,
        cx: &App,
    ) -> Result<UiScreenshareConfig, String> {
        let raw = self.bitrate_input.read(cx).text().to_owned();
        let validated = validate_screenshare_draft(&self.draft, &raw, hardware)?;
        self.draft = validated.clone();
        self.validation_error = None;
        Ok(validated)
    }
}

/// Pure coercion keeping a draft `UiScreenshareConfig` within verified GPU/runtime capabilities.
pub fn coerce_draft_for_hardware(
    draft: &mut UiScreenshareConfig,
    hardware: &UiHardwareCapabilities,
) {
    draft.simulcast = false;
    if !hardware.is_codec_selectable(draft.codec) {
        draft.codec = hardware
            .selectable_codecs()
            .into_iter()
            .next()
            .unwrap_or(UiVideoCodec::H264);
    }
    if let Some(pref) = draft.preferred_backend {
        let still_ok = hardware
            .available_encoders_for_codec(draft.codec)
            .iter()
            .any(|e| e.backend == pref);
        if !still_ok {
            draft.preferred_backend = None;
        }
    }
}

/// Renders the Encoder Rack, Audio Mixer, and Soundboard as a clean floating `580px x 420px`
/// centered overlay so all controls stay spacious regardless of Layout A/B/C split heights.
pub fn render_encoder_rack_overlay(
    shell: &RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let rtc = shell.rtc_state();
    let form = &shell.encoder_rack_form;
    let participant_count = rtc.participants.len();
    let is_connected = matches!(
        rtc.connection,
        crate::rtc_bridge::UiCallConnectionState::Connected
    );
    let is_sharing = rtc.active_screenshare.is_some();

    let clip_count = shell
        .state()
        .resolved_soundboard_for_active_room()
        .clips
        .len();

    let tab_bar = div()
        .flex_shrink_0()
        .px(px(spacing::SPACE_4))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(palette::BG_BASE))
        .border_b_1()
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
                    mono_toggle_button(
                        "rack-tab-encoder",
                        "Encoder Rack",
                        form.tab == EncoderRackTab::Encoder,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.select_encoder_rack_tab(EncoderRackTab::Encoder, cx);
                    })),
                )
                .child(
                    mono_toggle_button(
                        "rack-tab-mixer",
                        SharedString::from(format!("Audio Mixer ({participant_count})")),
                        form.tab == EncoderRackTab::Mixer,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.select_encoder_rack_tab(EncoderRackTab::Mixer, cx);
                    })),
                )
                .child(
                    mono_toggle_button(
                        "rack-tab-soundboard",
                        SharedString::from(format!("Soundboard ({clip_count})")),
                        form.tab == EncoderRackTab::Soundboard,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.select_encoder_rack_tab(EncoderRackTab::Soundboard, cx);
                    })),
                ),
        )
        .child(
            mono_ghost_button("rack-close-btn", "Close (Esc)").on_click(cx.listener(
                |this, _, _, cx| {
                    this.encoder_rack_open = false;
                    cx.notify();
                },
            )),
        );

    let body = match form.tab {
        EncoderRackTab::Encoder => render_encoder_tab(shell, cx),
        EncoderRackTab::Mixer => render_mixer_tab(shell, cx),
        EncoderRackTab::Soundboard => render_soundboard_panel(shell, true, cx),
    };

    let footer = (form.tab == EncoderRackTab::Encoder)
        .then(|| render_encoder_action_bar(is_connected, is_sharing, cx));

    div()
        .id("encoder-rack-backdrop")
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
                this.encoder_rack_open = false;
                cx.notify();
            }),
        )
        .child(
            div()
                .id("encoder-rack-panel")
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .w(px(580.0))
                .h(px(420.0))
                .max_w_full()
                .max_h_full()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .flex_col()
                .child(tab_bar)
                .child(
                    div()
                        .id("encoder-rack-scroll")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .p(px(spacing::SPACE_4))
                        .child(body),
                )
                .children(footer),
        )
        .into_any_element()
}

fn render_encoder_tab(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let rtc = shell.rtc_state();
    let draft = &shell.encoder_rack_form.draft;
    let compatible_encoders = rtc.hardware.available_encoders_for_codec(draft.codec);
    let selectable_codecs = {
        let probed = rtc.hardware.selectable_codecs();
        if probed.is_empty() {
            vec![UiVideoCodec::H264, UiVideoCodec::Vp8, UiVideoCodec::Vp9]
        } else {
            probed
        }
    };
    let av1_unsupported = !rtc.hardware.has_hardware_codec(UiVideoCodec::Av1);
    let resolved_active_encoder = rtc
        .hardware
        .resolve_active_encoder(draft.preferred_backend, draft.codec);
    let active_encoder_banner = match resolved_active_encoder {
        Some(enc) => {
            let path_kind = if enc.is_hardware {
                "HW"
            } else {
                "CPU (Software)"
            };
            format!(
                "Active Path: {path_kind} · {} · {} {} @ {}",
                enc.display_name,
                draft.codec.label(),
                draft.resolution.label(),
                draft.fps.label()
            )
        }
        None => format!(
            "Active Path: CPU (Software) Fallback · {} {} @ {}",
            draft.codec.label(),
            draft.resolution.label(),
            draft.fps.label()
        ),
    };

    let codec_buttons: Vec<AnyElement> = selectable_codecs
        .into_iter()
        .map(|codec| {
            let active = draft.codec == codec;
            mono_toggle_button(
                SharedString::from(format!("rack-codec-{}", codec.label())),
                codec.label(),
                active,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.encoder_rack_form.draft.codec = codec;
                if let Some(pref) = this.encoder_rack_form.draft.preferred_backend {
                    let still_ok = this
                        .rtc_state()
                        .hardware
                        .available_encoders_for_codec(codec)
                        .iter()
                        .any(|e| e.backend == pref);
                    if !still_ok {
                        this.encoder_rack_form.draft.preferred_backend = None;
                    }
                }
                this.encoder_rack_form.validation_error = None;
                cx.notify();
            }))
            .into_any_element()
        })
        .collect();

    let res_buttons: Vec<AnyElement> = UiResolutionPreset::ALL
        .into_iter()
        .map(|res| {
            let active = draft.resolution == res;
            mono_toggle_button(
                SharedString::from(format!("rack-res-{}", res.label())),
                res.label(),
                active,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.encoder_rack_form.select_resolution(res, cx);
            }))
            .into_any_element()
        })
        .collect();

    let fps_buttons: Vec<AnyElement> = UiFrameRatePreset::ALL
        .into_iter()
        .map(|fps| {
            let active = draft.fps == fps;
            mono_toggle_button(
                SharedString::from(format!("rack-fps-{}", fps.as_u32())),
                fps.label(),
                active,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.encoder_rack_form.select_fps(fps, cx);
            }))
            .into_any_element()
        })
        .collect();

    let bitrate_buttons: Vec<AnyElement> = BITRATE_PRESETS_BPS
        .into_iter()
        .map(|(label, bps)| {
            let active = draft.max_bitrate_bps == bps;
            mono_toggle_button(SharedString::from(format!("rack-br-{bps}")), label, active)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.encoder_rack_form.apply_bitrate_preset(bps, cx);
                }))
                .into_any_element()
        })
        .collect();

    let auto_enc_selected = draft.preferred_backend.is_none();
    let encoder_rows: Vec<AnyElement> = std::iter::once(render_encoder_choice_row(
        "rack-enc-auto".to_owned(),
        "Auto · Best Available Hardware",
        "Selects the highest-priority local hardware encoder supporting the chosen codec, falling back to CPU (Software) if unavailable.",
        auto_enc_selected,
        None,
        cx,
    ))
    .chain(compatible_encoders.into_iter().map(|enc| {
        let active = draft.preferred_backend == Some(enc.backend);
        let tag = if enc.is_hardware {
            "HW"
        } else {
            "CPU (Software)"
        };
        let title = format!("{tag} · {}", enc.display_name);
        render_encoder_choice_row(
            format!("rack-enc-{:?}", enc.backend),
            title,
            enc.vram_fps_tradeoff.clone(),
            active,
            Some(enc.backend),
            cx,
        )
    }))
    .collect();

    let app_audio_on = draft.include_system_audio;
    let fallback_notice = rtc
        .active_screenshare
        .as_ref()
        .and_then(|s| s.fallback_reason.clone());

    let audio_target_chips: Vec<AnyElement> = rtc
        .audio_targets
        .iter()
        .enumerate()
        .map(|(idx, tgt)| {
            let is_sel = match draft.selected_audio_target_id.as_deref() {
                Some(sel) => sel == tgt.id,
                None => tgt.is_system_loopback,
            };
            let id_owned = tgt.id.clone();
            let label = if tgt.is_system_loopback {
                "System Loopback".to_owned()
            } else {
                tgt.display_name.clone()
            };
            mono_toggle_button(
                SharedString::from(format!("rack-aud-src-{idx}")),
                label,
                is_sel,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.encoder_rack_form.draft.selected_audio_target_id = Some(id_owned.clone());
                cx.notify();
            }))
            .into_any_element()
        })
        .collect();

    let capture_target_chips: Vec<AnyElement> = rtc
        .capture_targets
        .iter()
        .enumerate()
        .map(|(idx, tgt)| {
            let is_sel = match draft.selected_capture_target_id.as_deref() {
                Some(sel) => sel == tgt.id,
                None => idx == 0,
            };
            let id_owned = tgt.id.clone();
            let label = match tgt.resolution_label.as_deref() {
                Some(res) => format!("{} · {} ({res})", tgt.kind_tag, tgt.name),
                None => format!("{} · {}", tgt.kind_tag, tgt.name),
            };
            mono_toggle_button(
                SharedString::from(format!("rack-cap-src-{idx}")),
                label,
                is_sel,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.encoder_rack_form.draft.selected_capture_target_id = Some(id_owned.clone());
                cx.notify();
            }))
            .into_any_element()
        })
        .collect();

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_3))
        // Active path banner (HW vs CPU Software clarity)
        .child(
            div()
                .px(px(spacing::SPACE_2))
                .py(px(spacing::SPACE_1))
                .bg(mono_rgb(palette::BG_BASE))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(SharedString::from(active_encoder_banner)),
                )
                .when(av1_unsupported, |el| {
                    el.child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child("AV1 hidden — requires hardware AV1 GPU/runtime support"),
                    )
                }),
        )
        // Row 1: Codec + Resolution + FPS
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(spacing::SPACE_3))
                .child(render_labeled_group("Codec", codec_buttons))
                .child(render_labeled_group("Resolution", res_buttons))
                .child(render_labeled_group("FPS", fps_buttons)),
        )
        // Row 2: Bitrate presets + custom input + Single-Layer / App Audio options
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(spacing::SPACE_3))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_1))
                        .child(mono_section_overline("Max Bitrate (kbps / M)"))
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(spacing::SPACE_1))
                                .children(bitrate_buttons)
                                .child(
                                    div()
                                        .w(px(130.0))
                                        .child(shell.encoder_rack_form.bitrate_input.clone()),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_1))
                        .child(mono_section_overline("Stream Options"))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_1))
                                .child(
                                    div()
                                        .px(px(spacing::SPACE_2))
                                        .py(px(spacing::SPACE_1))
                                        .bg(mono_rgb(palette::BG_BASE))
                                        .border_1()
                                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                        .child("Single-Layer"),
                                )
                                .child(
                                    mono_toggle_button(
                                        "rack-app-audio-toggle",
                                        pre_share_system_audio_label(app_audio_on),
                                        app_audio_on,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            toggle_draft_system_audio(
                                                &mut this.encoder_rack_form.draft,
                                            );
                                            cx.notify();
                                        },
                                    )),
                                ),
                        ),
                ),
        )
        .child(mono_hairline_h())
        // Row 3: Capture Source & Isolated App Audio Source
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(mono_section_overline(
                            "Capture & Audio Sources (Separate from Mic)",
                        ))
                        .child(
                            mono_ghost_button("rack-refresh-sources", "Refresh").on_click(
                                cx.listener(|this, _, _, _| {
                                    this.dispatch_rtc(RtcViewCommand::RefreshCaptureTargets);
                                }),
                            ),
                        ),
                )
                .when(!capture_target_chips.is_empty(), |col| {
                    col.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(spacing::SPACE_1))
                            .children(capture_target_chips),
                    )
                })
                .when(app_audio_on && !audio_target_chips.is_empty(), |col| {
                    col.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(spacing::SPACE_1))
                            .children(audio_target_chips),
                    )
                }),
        )
        .child(mono_hairline_h())
        // Row 4: Dynamically Filtered Encoder Backends with Trade-off Notices
        .child(
            div()
                .flex()
                .flex_col()
                .child(div().pb(px(spacing::SPACE_1)).child(mono_section_overline(
                    SharedString::from(format!(
                        "Encoder Backends · {} (VRAM/FPS vs Quality)",
                        draft.codec.label()
                    )),
                )))
                .children(encoder_rows),
        )
        .when_some(fallback_notice, |col, msg| {
            col.child(
                div()
                    .pl(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_1))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_l_2()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                    .child(SharedString::from(format!("Fallback: {msg}"))),
            )
        })
        .when_some(
            shell.encoder_rack_form.validation_error.clone(),
            |col, err| {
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
            },
        )
        .into_any_element()
}

fn render_encoder_action_bar(
    is_connected: bool,
    is_sharing: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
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
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_XS))
                .text_color(mono_rgb(palette::TEXT_MUTED))
                .child(if !is_connected {
                    "Join a voice call to start screenshare"
                } else if is_sharing {
                    "Screenshare live · Apply to restart with updated settings"
                } else {
                    "Ready to publish E2EE screenshare + isolated audio"
                }),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .when(is_sharing, |row| {
                    row.child(
                        mono_ghost_button("rack-stop-share-btn", "Stop Share").on_click(
                            cx.listener(|this, _, window, cx| {
                                this.stop_screenshare(window, cx);
                            }),
                        ),
                    )
                })
                .child(
                    mono_cta_button(
                        "rack-apply-share-btn",
                        if is_sharing {
                            "Apply Changes"
                        } else {
                            "Start Share"
                        },
                        is_connected,
                    )
                    .when(is_connected, |btn| {
                        btn.on_click(cx.listener(move |this, _, _, cx| {
                            this.submit_screenshare_config(is_sharing, cx);
                        }))
                    }),
                ),
        )
        .into_any_element()
}

fn render_labeled_group(label: &'static str, buttons: Vec<AnyElement>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_1))
        .child(mono_section_overline(label))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .children(buttons),
        )
        .into_any_element()
}

fn render_encoder_choice_row(
    id: String,
    title: impl Into<SharedString>,
    tradeoff: impl Into<SharedString>,
    selected: bool,
    backend: Option<UiEncoderBackend>,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let title_str: SharedString = title.into();
    let tradeoff_str: SharedString = tradeoff.into();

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
            this.encoder_rack_form.draft.preferred_backend = backend;
            cx.notify();
        }))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .font_weight(if selected {
                            FontWeight::BOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(mono_rgb(if selected {
                            palette::PURE_WHITE
                        } else {
                            palette::TEXT_PRIMARY
                        }))
                        .child(title_str),
                )
                .child(
                    div()
                        .px(px(spacing::SPACE_1))
                        .bg(mono_rgb(if selected {
                            palette::PURE_WHITE
                        } else {
                            palette::BG_BASE
                        }))
                        .text_color(mono_rgb(if selected {
                            palette::INVERT_FG
                        } else {
                            palette::TEXT_MUTED
                        }))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .child(if selected { "Selected" } else { "Use" }),
                ),
        )
        .child(
            div()
                .font_family(typography::FONT_UI_SANS)
                .text_size(px(typography::TEXT_XS))
                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                .child(tradeoff_str),
        )
        .into_any_element()
}

fn render_mixer_tab(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let rtc = shell.rtc_state();
    if rtc.participants.is_empty() {
        return div()
            .py(px(spacing::SPACE_3))
            .font_family(typography::FONT_TABULAR_MONO)
            .text_size(px(typography::TEXT_XS))
            .text_color(mono_rgb(palette::TEXT_MUTED))
            .child("No remote participants in call — independent voice and stream sliders appear here when peers join.")
            .into_any_element();
    }

    let rows: Vec<AnyElement> = rtc
        .participants
        .values()
        .map(|p| {
            let pid_v_mute = p.participant_id.clone();
            let pid_v_vol = p.participant_id.clone();
            let pid_s_mute = p.participant_id.clone();
            let pid_s_vol = p.participant_id.clone();
            let voice_muted = p.audio.voice_muted;
            let stream_muted = p.audio.stream_muted;
            let sfx_muted =
                p.audio.soundboard_muted || rtc.soundboard_muted_users.contains(&p.user_id);
            let uid_sfx = p.user_id.clone();
            let glyph = if p.is_speaking { "●" } else { "○" };

            let bridge_v = shell.rtc_bridge();
            let bridge_s = shell.rtc_bridge();

            div()
                .py(px(spacing::SPACE_2))
                .pr(px(spacing::SPACE_2))
                .pl(px(if p.is_speaking {
                    spacing::SPACE_2 - 2.0
                } else {
                    0.0
                }))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .when(p.is_speaking, |row| {
                    row.border_l_2()
                        .border_color(mono_rgb(palette::BORDER_BRIGHT))
                })
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child(SharedString::from(format!(
                                    "{glyph} {} · {}",
                                    p.display_name, p.user_id
                                ))),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_2))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .when(p.mic_muted_remotely, |row| {
                                    row.child(
                                        div()
                                            .text_color(mono_rgb(palette::TEXT_MUTED))
                                            .child("Remote Muted"),
                                    )
                                })
                                .when(should_show_remote_screenshare_audio_badge(p), |row| {
                                    row.child(mono_screenshare_audio_badge())
                                })
                                .child(
                                    div()
                                        .text_color(mono_rgb(if p.e2ee_key_installed {
                                            palette::TEXT_PRIMARY
                                        } else {
                                            palette::TEXT_MUTED
                                        }))
                                        .child(if p.e2ee_key_installed {
                                            "E2EE"
                                        } else {
                                            "Syncing"
                                        }),
                                )
                                .child(
                                    mono_toggle_button(
                                        SharedString::from(format!(
                                            "mix-sfx-mute-{}",
                                            p.participant_id
                                        )),
                                        if sfx_muted { "SFX Muted" } else { "SFX On" },
                                        sfx_muted,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, _| {
                                            this.dispatch_rtc(
                                                RtcViewCommand::SetParticipantSoundboardMuted {
                                                    user_id: uid_sfx.clone(),
                                                    muted: !sfx_muted,
                                                },
                                            );
                                        },
                                    )),
                                ),
                        ),
                )
                // Voice Channel Slider + Mute
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .w(px(64.0))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child("Voice"),
                        )
                        .child(
                            mono_toggle_button(
                                SharedString::from(format!("mix-v-mute-{}", p.participant_id)),
                                if voice_muted { "Muted" } else { "On" },
                                voice_muted,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, _| {
                                    this.dispatch_rtc(RtcViewCommand::SetParticipantVoiceMuted {
                                        participant_id: pid_v_mute.clone(),
                                        muted: !voice_muted,
                                    });
                                },
                            )),
                        )
                        .child(div().flex_1().child(render_mono_slider_bar(
                            MonoSliderConfig {
                                id: &format!("mix-v-{}", p.participant_id),
                                value: p.audio.voice_volume,
                                min: MIN_PARTICIPANT_VOL,
                                max: MAX_PARTICIPANT_VOL,
                                step: 0.1,
                                segments: 20,
                                unity_fraction: Some(0.5),
                                value_label: format_volume_percent(p.audio.voice_volume),
                                unity_label: Some("100%"),
                                disabled: rtc.deafened,
                            },
                            move |vol, _, _| {
                                bridge_v.send(RtcViewCommand::SetParticipantVoiceVolume {
                                    participant_id: pid_v_vol.clone(),
                                    volume: vol,
                                });
                            },
                        ))),
                )
                // Stream Audio Slider + Mute
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .w(px(64.0))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child("Stream"),
                        )
                        .child(
                            mono_toggle_button(
                                SharedString::from(format!("mix-s-mute-{}", p.participant_id)),
                                if stream_muted { "Muted" } else { "On" },
                                stream_muted,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, _| {
                                    this.dispatch_rtc(RtcViewCommand::SetParticipantStreamMuted {
                                        participant_id: pid_s_mute.clone(),
                                        muted: !stream_muted,
                                    });
                                },
                            )),
                        )
                        .child(div().flex_1().child(render_mono_slider_bar(
                            MonoSliderConfig {
                                id: &format!("mix-s-{}", p.participant_id),
                                value: p.audio.stream_volume,
                                min: MIN_PARTICIPANT_VOL,
                                max: MAX_PARTICIPANT_VOL,
                                step: 0.1,
                                segments: 20,
                                unity_fraction: Some(0.5),
                                value_label: format_volume_percent(p.audio.stream_volume),
                                unity_label: Some("100%"),
                                disabled: rtc.deafened,
                            },
                            move |vol, _, _| {
                                bridge_s.send(RtcViewCommand::SetParticipantStreamVolume {
                                    participant_id: pid_s_vol.clone(),
                                    volume: vol,
                                });
                            },
                        ))),
                )
                .into_any_element()
        })
        .collect();

    div()
        .flex()
        .flex_col()
        .when(rtc.deafened, |col| {
            col.child(
                div()
                    .pb(px(spacing::SPACE_2))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .text_color(mono_rgb(palette::PURE_WHITE))
                    .child("Local deafen active — all participant playback silenced"),
            )
        })
        .children(rows)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lazy_target_refresh_triggers_for_encoder_rack_only() {
        // Opening directly on Encoder tab always refreshes sources.
        assert!(should_refresh_targets_on_encoder_rack_action(
            true,
            EncoderRackTab::Encoder,
            EncoderRackTab::Encoder,
            true,
        ));
        assert!(should_refresh_targets_on_encoder_rack_action(
            true,
            EncoderRackTab::Mixer,
            EncoderRackTab::Encoder,
            false,
        ));

        // Opening or switching to Mixer never triggers PipeWire/WGC capture enumeration.
        assert!(!should_refresh_targets_on_encoder_rack_action(
            true,
            EncoderRackTab::Encoder,
            EncoderRackTab::Mixer,
            true,
        ));
        assert!(!should_refresh_targets_on_encoder_rack_action(
            false,
            EncoderRackTab::Encoder,
            EncoderRackTab::Mixer,
            true,
        ));

        // Switching from Mixer -> Encoder triggers refresh; clicking already-active Encoder tab
        // only refreshes if targets are still empty.
        assert!(should_refresh_targets_on_encoder_rack_action(
            false,
            EncoderRackTab::Mixer,
            EncoderRackTab::Encoder,
            false,
        ));
        assert!(!should_refresh_targets_on_encoder_rack_action(
            false,
            EncoderRackTab::Encoder,
            EncoderRackTab::Encoder,
            false,
        ));
        assert!(should_refresh_targets_on_encoder_rack_action(
            false,
            EncoderRackTab::Encoder,
            EncoderRackTab::Encoder,
            true,
        ));
    }

    #[test]
    fn gtx_1650_super_selectable_codecs_exclude_av1_and_detect_active_path() {
        use crate::rtc_bridge::{UiEncoderCapability, UiGpuClass};

        let gtx_1650_caps = UiHardwareCapabilities {
            encoders: vec![
                UiEncoderCapability {
                    backend: UiEncoderBackend::Nvenc,
                    display_name: "NVIDIA NVENC (GTX 1650 SUPER)".to_owned(),
                    gpu_id: Some("dgpu".to_owned()),
                    gpu_class: Some(UiGpuClass::Discrete),
                    supported_codecs: vec![UiVideoCodec::H264],
                    vram_fps_tradeoff: "NVENC".to_owned(),
                    is_hardware: true,
                    available: false,
                },
                UiEncoderCapability {
                    backend: UiEncoderBackend::Software,
                    display_name: "CPU Software Fallback (OpenH264 / libvpx / SVT)".to_owned(),
                    gpu_id: None,
                    gpu_class: None,
                    supported_codecs: vec![
                        UiVideoCodec::H264,
                        UiVideoCodec::Vp8,
                        UiVideoCodec::Vp9,
                    ],
                    vram_fps_tradeoff: "CPU".to_owned(),
                    is_hardware: false,
                    available: true,
                },
            ],
            ..Default::default()
        };

        assert!(!gtx_1650_caps.has_hardware_codec(UiVideoCodec::Av1));
        assert!(!gtx_1650_caps.is_codec_selectable(UiVideoCodec::Av1));
        assert_eq!(
            gtx_1650_caps.selectable_codecs(),
            vec![UiVideoCodec::H264, UiVideoCodec::Vp8, UiVideoCodec::Vp9]
        );

        let active = gtx_1650_caps
            .resolve_active_encoder(None, UiVideoCodec::H264)
            .expect("software fallback present");
        assert!(!active.is_hardware);
        assert_eq!(active.backend, UiEncoderBackend::Software);

        let mut draft = UiScreenshareConfig {
            codec: UiVideoCodec::Av1,
            preferred_backend: Some(UiEncoderBackend::Nvenc),
            simulcast: true,
            ..Default::default()
        };
        coerce_draft_for_hardware(&mut draft, &gtx_1650_caps);
        assert_eq!(draft.codec, UiVideoCodec::H264);
        assert_eq!(draft.preferred_backend, None);
        assert!(!draft.simulcast);
    }

    #[test]
    fn av1_capable_gpu_allows_av1_codec_selection() {
        use crate::rtc_bridge::{UiEncoderCapability, UiGpuClass};

        let rtx_40_caps = UiHardwareCapabilities {
            encoders: vec![
                UiEncoderCapability {
                    backend: UiEncoderBackend::Nvenc,
                    display_name: "NVIDIA NVENC (RTX 4070)".to_owned(),
                    gpu_id: Some("dgpu".to_owned()),
                    gpu_class: Some(UiGpuClass::Discrete),
                    supported_codecs: vec![UiVideoCodec::H264, UiVideoCodec::Av1],
                    vram_fps_tradeoff: "NVENC".to_owned(),
                    is_hardware: true,
                    available: true,
                },
                UiEncoderCapability {
                    backend: UiEncoderBackend::Software,
                    display_name: "CPU Software Fallback (OpenH264 / libvpx / SVT)".to_owned(),
                    gpu_id: None,
                    gpu_class: None,
                    supported_codecs: vec![
                        UiVideoCodec::H264,
                        UiVideoCodec::Vp8,
                        UiVideoCodec::Vp9,
                    ],
                    vram_fps_tradeoff: "CPU".to_owned(),
                    is_hardware: false,
                    available: true,
                },
            ],
            ..Default::default()
        };

        assert!(rtx_40_caps.has_hardware_codec(UiVideoCodec::Av1));
        assert!(rtx_40_caps.is_codec_selectable(UiVideoCodec::Av1));
        assert_eq!(
            rtx_40_caps.selectable_codecs(),
            vec![
                UiVideoCodec::H264,
                UiVideoCodec::Vp8,
                UiVideoCodec::Vp9,
                UiVideoCodec::Av1,
            ]
        );
        let active = rtx_40_caps
            .resolve_active_encoder(None, UiVideoCodec::Av1)
            .expect("hw av1 encoder present");
        assert!(active.is_hardware);
        assert_eq!(active.backend, UiEncoderBackend::Nvenc);
    }

    #[test]
    fn pre_share_system_audio_toggle_wires_into_validated_start_screenshare_config() {
        use crate::rtc_bridge::UiEncoderCapability;

        let caps = UiHardwareCapabilities {
            encoders: vec![UiEncoderCapability {
                backend: UiEncoderBackend::Software,
                display_name: "CPU Software Fallback".to_owned(),
                gpu_id: None,
                gpu_class: None,
                supported_codecs: vec![UiVideoCodec::H264],
                vram_fps_tradeoff: "CPU".to_owned(),
                is_hardware: false,
                available: true,
            }],
            ..Default::default()
        };

        let mut draft = UiScreenshareConfig {
            include_system_audio: false,
            ..Default::default()
        };
        assert_eq!(
            pre_share_system_audio_label(draft.include_system_audio),
            "[SYSTEM AUDIO: OFF]"
        );

        let cfg_off = validate_screenshare_draft(&draft, "4500", &caps).unwrap();
        assert!(!cfg_off.include_system_audio);
        assert_eq!(
            RtcViewCommand::StartScreenshare(cfg_off.clone()),
            RtcViewCommand::StartScreenshare(UiScreenshareConfig {
                include_system_audio: false,
                ..cfg_off
            })
        );

        assert!(toggle_draft_system_audio(&mut draft));
        assert_eq!(
            pre_share_system_audio_label(draft.include_system_audio),
            "[SYSTEM AUDIO: ON]"
        );

        let cfg_on = validate_screenshare_draft(&draft, "6000", &caps).unwrap();
        assert!(cfg_on.include_system_audio);
        assert_eq!(cfg_on.max_bitrate_bps, 6_000_000);
        match RtcViewCommand::StartScreenshare(cfg_on) {
            RtcViewCommand::StartScreenshare(started) => assert!(started.include_system_audio),
            _ => unreachable!("expected StartScreenshare"),
        }
    }
}
