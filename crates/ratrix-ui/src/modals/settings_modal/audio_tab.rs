//! Settings modal Audio tab: device selectors, voice processing, VAD/PTT, and mic test.

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, SharedString};
use ratrix_theme::{palette, semantic, spacing, typography};

use crate::{
    components::mono_slider::{render_mono_slider_bar, MonoSliderConfig},
    rtc_bridge::{
        dbfs_to_meter_fraction, filter_visible_audio_devices, should_warn_double_noise_suppression,
        should_warn_dummy_output, RtcViewCommand, UiAudioDeviceInfo, UiCallCuePreview, UiPttConfig,
        UiRtcState, UiVoiceInputMode, UiVoiceProfile,
    },
    shell::RatrixShell,
    style::{
        mono_cta_button, mono_framed_action_button, mono_ghost_button, mono_hairline_h, mono_rgb,
        mono_section_overline, mono_toggle_button, semantic_rgb,
    },
};

#[allow(clippy::too_many_arguments)]
fn render_audio_device_selector(
    section_title: &'static str,
    id_prefix: &'static str,
    devices: &[&UiAudioDeviceInfo],
    default_target: Option<&UiAudioDeviceInfo>,
    selected_name: Option<&str>,
    is_input: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let default_selected = selected_name.is_none();
    let default_title = match default_target {
        Some(dev) => format!("System Default ({})", dev.name),
        None => "System Default".to_owned(),
    };
    let default_subtitle = match default_target {
        Some(dev) if dev.is_virtual => Some("Follows OS default · VIRTUAL".to_owned()),
        _ => Some("Follows OS default".to_owned()),
    };

    let mut rows: Vec<AnyElement> = vec![render_audio_device_row(
        format!("{id_prefix}-default"),
        default_title,
        default_subtitle,
        default_selected,
        false,
        None,
        None,
        is_input,
        cx,
    )];

    let mut matched_saved = default_selected;
    for (idx, dev) in devices.iter().enumerate() {
        let is_selected = selected_name == Some(dev.name.as_str());
        if is_selected {
            matched_saved = true;
        }
        let subtitle = if dev.is_default {
            Some("OS Default Device".to_owned())
        } else {
            None
        };
        rows.push(render_audio_device_row(
            format!("{id_prefix}-dev-{idx}"),
            dev.name.clone(),
            subtitle,
            is_selected,
            dev.is_default,
            Some(dev.is_virtual),
            Some(dev.name.clone()),
            is_input,
            cx,
        ));
    }

    if let (false, Some(saved)) = (matched_saved, selected_name) {
        rows.push(render_audio_device_row(
            format!("{id_prefix}-saved-missing"),
            saved.to_owned(),
            Some("Saved device unavailable — falls back to System Default".to_owned()),
            true,
            false,
            None,
            Some(saved.to_owned()),
            is_input,
            cx,
        ));
    }

    div()
        .flex()
        .flex_col()
        .child(
            div()
                .pb(px(spacing::SPACE_2))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(mono_section_overline(section_title))
                .child(
                    mono_ghost_button(format!("{id_prefix}-refresh"), "Refresh").on_click(
                        cx.listener(|this, _, _, _| {
                            this.dispatch_rtc(RtcViewCommand::RefreshAudioDevices);
                        }),
                    ),
                ),
        )
        .children(rows)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_audio_device_row(
    id: String,
    title: String,
    subtitle: Option<String>,
    is_selected: bool,
    is_os_default: bool,
    is_virtual: Option<bool>,
    device_value: Option<String>,
    is_input: bool,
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
            let cmd = if is_input {
                RtcViewCommand::SetAudioInputDevice(device_value.clone())
            } else {
                RtcViewCommand::SetAudioOutputDevice(device_value.clone())
            };
            this.dispatch_rtc(cmd);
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
                        .truncate()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_SM))
                        .font_weight(if is_selected {
                            FontWeight::BOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(mono_rgb(if is_selected {
                            palette::PURE_WHITE
                        } else {
                            palette::TEXT_PRIMARY
                        }))
                        .child(SharedString::from(title)),
                )
                .child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .when_some(is_virtual, |row, virt| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BG_BASE))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .child(if virt { "[VIRTUAL]" } else { "[HARDWARE]" }),
                            )
                        })
                        .when(is_os_default && !is_selected, |row| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BG_BASE))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .child("OS Default"),
                            )
                        })
                        .child(
                            div()
                                .flex_shrink_0()
                                .whitespace_nowrap()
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
                                .child(if is_selected { "Active" } else { "Select" }),
                        ),
                ),
        )
        .when_some(subtitle, |col, sub| {
            col.child(
                div()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child(SharedString::from(sub)),
            )
        })
        .into_any_element()
}

pub(super) fn render_audio_tab(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let rtc = shell.rtc_state();
    let meter = shell.mic_meter();
    let is_in_call = rtc.connection.is_active();
    let current_profile = rtc.voice_profile;
    let current_mode = rtc.voice_input_mode;
    let show_raw_alsa = shell.show_raw_alsa_plugins;
    let visible_inputs = filter_visible_audio_devices(
        &rtc.hardware.audio_inputs,
        rtc.selected_audio_input.as_deref(),
        show_raw_alsa,
    );
    let visible_outputs = filter_visible_audio_devices(
        &rtc.hardware.audio_outputs,
        rtc.selected_audio_output.as_deref(),
        show_raw_alsa,
    );
    let hidden_alsa_count = rtc
        .hardware
        .audio_inputs
        .len()
        .saturating_sub(visible_inputs.len())
        + rtc
            .hardware
            .audio_outputs
            .len()
            .saturating_sub(visible_outputs.len());

    let default_input_target = rtc.hardware.audio_inputs.iter().find(|d| d.is_default);
    let default_output_target = rtc.hardware.audio_outputs.iter().find(|d| d.is_default);
    let input_selector = render_audio_device_selector(
        "Input Device (Microphone)",
        "settings-audio-in",
        &visible_inputs,
        default_input_target,
        rtc.selected_audio_input.as_deref(),
        true,
        cx,
    );
    let output_selector = render_audio_device_selector(
        "Output Device (Speakers / Headset)",
        "settings-audio-out",
        &visible_outputs,
        default_output_target,
        rtc.selected_audio_output.as_deref(),
        false,
        cx,
    );
    let dummy_output_warning = should_warn_dummy_output(
        &rtc.hardware.audio_outputs,
        rtc.selected_audio_output.as_deref(),
    );
    let double_ns_mic = should_warn_double_noise_suppression(
        &rtc.hardware.audio_inputs,
        rtc.selected_audio_input.as_deref(),
        rtc.noise_suppression_enabled,
    );

    let raw_alsa_label = if hidden_alsa_count > 0 {
        format!("Show raw ALSA plugins ({hidden_alsa_count} hidden)")
    } else {
        "Show raw ALSA plugins".to_owned()
    };
    let raw_alsa_toggle = div()
        .id("settings-audio-show-raw-alsa")
        .cursor_pointer()
        .px(px(spacing::SPACE_3))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(palette::BG_ELEVATED))
        .border_1()
        .border_color(mono_rgb(if show_raw_alsa {
            palette::BORDER_BRIGHT
        } else {
            palette::BORDER_SUBTLE
        }))
        .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spacing::SPACE_2))
        .on_click(cx.listener(|this, _, _, cx| {
            this.show_raw_alsa_plugins = !this.show_raw_alsa_plugins;
            cx.notify();
        }))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .w(px(14.0))
                        .h(px(14.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .border_1()
                        .border_color(mono_rgb(if show_raw_alsa {
                            palette::PURE_WHITE
                        } else {
                            palette::BORDER_STRONG
                        }))
                        .bg(mono_rgb(if show_raw_alsa {
                            palette::PURE_WHITE
                        } else {
                            palette::BG_VOID
                        }))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::INVERT_FG))
                        .when(show_raw_alsa, |box_el| box_el.child("x")),
                )
                .child(
                    div()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_SM))
                        .text_color(mono_rgb(if show_raw_alsa {
                            palette::PURE_WHITE
                        } else {
                            palette::TEXT_SECONDARY
                        }))
                        .child(SharedString::from(raw_alsa_label)),
                ),
        )
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_2XS))
                .text_color(mono_rgb(palette::TEXT_MUTED))
                .child(if show_raw_alsa { "Shown" } else { "Filtered" }),
        );

    let profile_cards: Vec<AnyElement> = UiVoiceProfile::ALL
        .into_iter()
        .map(|prof| {
            let active = prof == current_profile;
            div()
                .id(SharedString::from(format!("settings-vp-{:?}", prof)))
                .cursor_pointer()
                .py(px(spacing::SPACE_2))
                .pr(px(spacing::SPACE_3))
                .pl(px(if active {
                    spacing::SPACE_3 - 2.0
                } else {
                    spacing::SPACE_3
                }))
                .bg(mono_rgb(if active {
                    palette::BG_HOVER
                } else {
                    palette::BG_ELEVATED
                }))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .when(active, |el| {
                    el.border_l_2()
                        .border_color(mono_rgb(palette::BORDER_BRIGHT))
                })
                .when(!active, |el| {
                    el.hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                })
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_3))
                .on_click(cx.listener(move |this, _, _, _| {
                    this.dispatch_rtc(RtcViewCommand::SetVoiceProfile(prof));
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_SM))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(if active {
                            palette::PURE_WHITE
                        } else {
                            palette::TEXT_SECONDARY
                        }))
                        .child(prof.label()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(prof.short_tag()),
                        )
                        .when(active, |g| {
                            g.child(
                                div()
                                    .px(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_MICRO))
                                    .bg(mono_rgb(palette::PURE_WHITE))
                                    .text_color(mono_rgb(palette::INVERT_FG))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .font_weight(FontWeight::BOLD)
                                    .child("[ACTIVE]"),
                            )
                        }),
                )
                .into_any_element()
        })
        .collect();

    let is_vad = matches!(current_mode, UiVoiceInputMode::VoiceActivity { .. });
    let is_open = matches!(current_mode, UiVoiceInputMode::OpenMic);
    let is_ptt = matches!(current_mode, UiVoiceInputMode::PushToTalk { .. });

    let meter_frac = dbfs_to_meter_fraction(meter.rms_dbfs);
    let vad_threshold_opt = match current_mode {
        UiVoiceInputMode::VoiceActivity {
            threshold_dbfs,
            auto_sensitivity: false,
            ..
        } => Some(threshold_dbfs),
        _ => None,
    };
    let threshold_frac = vad_threshold_opt.map(dbfs_to_meter_fraction);
    let rms_text = if meter.rms_dbfs <= -119.0 {
        "RMS: Silence".to_owned()
    } else {
        format!("RMS: {:.1} dBFS", meter.rms_dbfs)
    };

    let meter_block = div()
        .py(px(spacing::SPACE_2))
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
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .child(SharedString::from(rms_text)),
                        )
                        .child(
                            div()
                                .px(px(spacing::SPACE_1))
                                .bg(mono_rgb(if meter.gate_open {
                                    palette::PURE_WHITE
                                } else {
                                    palette::BG_BASE
                                }))
                                .text_color(mono_rgb(if meter.gate_open {
                                    palette::INVERT_FG
                                } else {
                                    palette::TEXT_MUTED
                                }))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .child(if meter.gate_open {
                                    "TX Open"
                                } else {
                                    "TX Gated"
                                }),
                        ),
                )
                .child({
                    let testing = if is_in_call {
                        rtc.local_testing_mic
                    } else {
                        meter.testing_idle_mic
                    };
                    let loopback = rtc.mic_test_loopback;
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .child(
                            mono_toggle_button(
                                "settings-audio-mic-loopback",
                                if loopback {
                                    "Hear Yourself: ON"
                                } else {
                                    "Hear Yourself: OFF"
                                },
                                loopback,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, _| {
                                    let next = !loopback;
                                    this.dispatch_rtc(RtcViewCommand::SetMicTestLoopback(next));
                                    if next && !testing {
                                        this.dispatch_rtc(RtcViewCommand::SetIdleMicTest(true));
                                    }
                                },
                            )),
                        )
                        .child(
                            mono_toggle_button(
                                "settings-audio-test-mic",
                                if testing { "Stop Mic Test" } else { "Test Mic" },
                                testing,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, _| {
                                    this.dispatch_rtc(RtcViewCommand::SetIdleMicTest(!testing));
                                },
                            )),
                        )
                }),
        )
        .child(
            div()
                .relative()
                .w_full()
                .h(px(14.0))
                .bg(mono_rgb(palette::BG_VOID))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .child(div().h_full().w(gpui::relative(meter_frac)).bg(mono_rgb(
                    if meter.gate_open {
                        palette::PURE_WHITE
                    } else {
                        palette::TEXT_SECONDARY
                    },
                )))
                .when_some(threshold_frac, |bar, tf| {
                    bar.child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left(gpui::relative(tf))
                            .w(px(2.0))
                            .bg(mono_rgb(palette::PURE_WHITE)),
                    )
                }),
        );

    let mode_detail = match current_mode {
        UiVoiceInputMode::VoiceActivity {
            threshold_dbfs,
            holdover_ms,
            auto_sensitivity,
        } => {
            let bridge_thresh = shell.rtc_bridge();
            let holdover_buttons: Vec<AnyElement> = [150u32, 250, 400, 600]
                .into_iter()
                .map(|ms| {
                    mono_toggle_button(
                        SharedString::from(format!("settings-vad-hold-{ms}")),
                        SharedString::from(format!("{ms} ms")),
                        holdover_ms == ms,
                    )
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.dispatch_rtc(RtcViewCommand::SetVoiceInputMode(
                            UiVoiceInputMode::VoiceActivity {
                                threshold_dbfs,
                                holdover_ms: ms,
                                auto_sensitivity,
                            },
                        ));
                    }))
                    .into_any_element()
                })
                .collect();

            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(meter_block)
                .child(mono_hairline_h())
                .child(
                    div()
                        .pt(px(spacing::SPACE_1))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(spacing::SPACE_2))
                                .child(mono_section_overline(if auto_sensitivity {
                                    "VAD Sensitivity (Auto Noise-Floor Tracking)"
                                } else {
                                    "VAD Activation Threshold (-80..-6.0 dBFS)"
                                }))
                                .child(
                                    mono_toggle_button(
                                        "settings-vad-auto-sensitivity",
                                        if auto_sensitivity {
                                            "AUTO SENSITIVITY: ON"
                                        } else {
                                            "AUTO SENSITIVITY: OFF"
                                        },
                                        auto_sensitivity,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, _| {
                                            this.dispatch_rtc(RtcViewCommand::SetVoiceInputMode(
                                                UiVoiceInputMode::VoiceActivity {
                                                    threshold_dbfs,
                                                    holdover_ms,
                                                    auto_sensitivity: !auto_sensitivity,
                                                },
                                            ));
                                        },
                                    )),
                                ),
                        )
                        .child(render_mono_slider_bar(
                            MonoSliderConfig {
                                id: "settings-vad-thresh",
                                value: threshold_dbfs,
                                min: -80.0,
                                max: -6.0,
                                step: 2.0,
                                segments: 24,
                                unity_fraction: Some((-42.0 - (-80.0)) / (-6.0 - (-80.0))),
                                value_label: if auto_sensitivity {
                                    "AUTO".to_owned()
                                } else {
                                    format!("{threshold_dbfs:.0} dB")
                                },
                                unity_label: Some("-42 dB"),
                                disabled: auto_sensitivity,
                            },
                            move |new_db, _, _| {
                                bridge_thresh.send(RtcViewCommand::SetVoiceInputMode(
                                    UiVoiceInputMode::VoiceActivity {
                                        threshold_dbfs: new_db.round(),
                                        holdover_ms,
                                        auto_sensitivity: false,
                                    },
                                ));
                            },
                        ))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child("Release holdover"),
                                )
                                .children(holdover_buttons),
                        ),
                )
                .into_any_element()
        }
        UiVoiceInputMode::OpenMic => div()
            .flex()
            .flex_col()
            .gap(px(spacing::SPACE_2))
            .child(meter_block)
            .child(
                div()
                    .pt(px(spacing::SPACE_1))
                    .font_family(typography::FONT_UI_SANS)
                    .text_size(px(typography::TEXT_SM))
                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                    .child("Open Mic transmits continuously whenever your microphone is unmuted and not deafened."),
            )
            .into_any_element(),
        UiVoiceInputMode::PushToTalk { release_delay_ms } => {
            #[cfg(target_os = "linux")]
            let presets: &[&str] = &["Control+Alt+v", "Super+v", "Control+Shift+m"];
            #[cfg(target_os = "windows")]
            let presets: &[&str] = &["F13", "V", "CapsLock", "XButton1"];

            let preset_btns: Vec<AnyElement> = presets
                .iter()
                .map(|&trig| {
                    mono_toggle_button(
                        SharedString::from(format!("settings-ptt-pre-{trig}")),
                        trig,
                        rtc.ptt_config.preferred_trigger == trig,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.ptt_shortcut_input
                            .update(cx, |inp, cx| inp.set_text(trig.to_owned(), cx));
                        this.dispatch_rtc(RtcViewCommand::SetPttShortcut(trig.to_owned()));
                    }))
                    .into_any_element()
                })
                .collect();

            let release_btns: Vec<AnyElement> = [0u32, 120, 250, 500]
                .into_iter()
                .map(|ms| {
                    mono_toggle_button(
                        SharedString::from(format!("settings-ptt-rel-{ms}")),
                        SharedString::from(format!("{ms} ms")),
                        release_delay_ms == ms,
                    )
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.dispatch_rtc(RtcViewCommand::SetVoiceInputMode(
                            UiVoiceInputMode::PushToTalk {
                                release_delay_ms: ms,
                            },
                        ));
                    }))
                    .into_any_element()
                })
                .collect();

            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(meter_block)
                .child(mono_hairline_h())
                .child(
                    div()
                        .pt(px(spacing::SPACE_1))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child(SharedString::from(format!(
                            "Global shortcut status: {} · Bound: {}",
                            rtc.ptt_config.backend_status,
                            rtc.ptt_config.bound_trigger.as_deref().unwrap_or("Unbound")
                        ))),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(div().flex_1().child(shell.ptt_shortcut_input.clone()))
                        .child(
                            mono_cta_button("settings-ptt-apply-btn", "Apply", true).on_click(
                                cx.listener(|this, _, _, cx| {
                                    let trig = this
                                        .ptt_shortcut_input
                                        .read(cx)
                                        .text()
                                        .trim()
                                        .to_owned();
                                    if !trig.is_empty() {
                                        this.dispatch_rtc(RtcViewCommand::SetPttShortcut(trig));
                                    }
                                }),
                            ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .children(preset_btns),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child("Release tail delay"),
                        )
                        .children(release_btns),
                )
                .into_any_element()
        }
    };

    let ns_enabled = shell.rtc_state().noise_suppression_enabled;
    let mic_gain = shell.rtc_state().mic_input_gain.clamp(0.5, 4.0);

    let noise_suppression_row = div()
        .id("settings-noise-suppression-toggle")
        .cursor_pointer()
        .px(px(spacing::SPACE_3))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(palette::BG_BASE))
        .border_1()
        .border_color(mono_rgb(if ns_enabled {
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
            this.dispatch_rtc(RtcViewCommand::SetNoiseSuppressionEnabled(!ns_enabled));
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
                        .border_color(mono_rgb(if ns_enabled {
                            palette::PURE_WHITE
                        } else {
                            palette::BORDER_STRONG
                        }))
                        .bg(mono_rgb(if ns_enabled {
                            palette::PURE_WHITE
                        } else {
                            palette::BG_VOID
                        }))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::INVERT_FG))
                        .when(ns_enabled, |box_el| box_el.child("x")),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_SM))
                        .text_color(mono_rgb(if ns_enabled {
                            palette::PURE_WHITE
                        } else {
                            palette::TEXT_SECONDARY
                        }))
                        .child("Background Noise Filter"),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .whitespace_nowrap()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child("[RNNOISE]"),
                )
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(if ns_enabled {
                            palette::PURE_WHITE
                        } else {
                            palette::TEXT_MUTED
                        }))
                        .child(if ns_enabled { "[ON]" } else { "[OFF]" }),
                ),
        );

    let gain_steps: Vec<AnyElement> = (0usize..=14)
        .map(|idx| {
            let step_val = 0.5 + (idx as f32) * 0.25;
            let active = mic_gain + 0.01 >= step_val;
            div()
                .id(("settings-mic-gain-step", idx))
                .cursor_pointer()
                .flex_1()
                .h(px(14.0))
                .bg(mono_rgb(if active {
                    palette::PURE_WHITE
                } else {
                    palette::BG_BASE
                }))
                .border_1()
                .border_color(mono_rgb(if active {
                    palette::PURE_WHITE
                } else {
                    palette::BORDER_SUBTLE
                }))
                .hover(|s| s.border_color(mono_rgb(palette::BORDER_BRIGHT)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.dispatch_rtc(RtcViewCommand::SetMicInputGain(step_val));
                    cx.notify();
                }))
                .into_any_element()
        })
        .collect();

    let mic_gain_row = div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_2))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(mono_section_overline("Microphone Input Gain"))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .child(format!("{:.0}% ({:.2}x)", mic_gain * 100.0, mic_gain)),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .child(
                    div()
                        .id("settings-mic-gain-dec")
                        .cursor_pointer()
                        .px(px(spacing::SPACE_2))
                        .py(px(spacing::SPACE_1))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .hover(|s| s.border_color(mono_rgb(palette::BORDER_BRIGHT)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let next = (((mic_gain - 0.25) * 4.0).round() / 4.0).clamp(0.5, 4.0);
                            this.dispatch_rtc(RtcViewCommand::SetMicInputGain(next));
                            cx.notify();
                        }))
                        .child("-"),
                )
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap(px(2.0))
                        .children(gain_steps),
                )
                .child(
                    div()
                        .id("settings-mic-gain-inc")
                        .cursor_pointer()
                        .px(px(spacing::SPACE_2))
                        .py(px(spacing::SPACE_1))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .hover(|s| s.border_color(mono_rgb(palette::BORDER_BRIGHT)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let next = (((mic_gain + 0.25) * 4.0).round() / 4.0).clamp(0.5, 4.0);
                            this.dispatch_rtc(RtcViewCommand::SetMicInputGain(next));
                            cx.notify();
                        }))
                        .child("+"),
                ),
        );

    let cue_sounds_volume = rtc.cue_sounds_volume.clamp(0.0, 1.0);
    let cue_join_leave_enabled = rtc.cue_join_leave_enabled;
    let cue_mute_deafen_enabled = rtc.cue_mute_deafen_enabled;
    let cue_ringtone_enabled = rtc.cue_ringtone_enabled;
    let bridge_cue_vol = shell.rtc_bridge();

    let call_ui_sounds_section = div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_3))
        .child(mono_section_overline("Call & UI Sounds"))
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
                        .child(
                            div()
                                .font_family(typography::FONT_UI_SANS)
                                .text_size(px(typography::TEXT_SM))
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .child("Cue Sounds Volume"),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .child(format!("{:.0}%", cue_sounds_volume * 100.0)),
                        ),
                )
                .child(render_mono_slider_bar(
                    MonoSliderConfig {
                        id: "settings-cue-sounds-volume",
                        value: cue_sounds_volume,
                        min: 0.0,
                        max: 1.0,
                        step: 0.05,
                        segments: 20,
                        unity_fraction: Some(0.8),
                        value_label: format!("{:.0}%", cue_sounds_volume * 100.0),
                        unity_label: Some("80%"),
                        disabled: false,
                    },
                    move |new_vol, _, _| {
                        bridge_cue_vol.send(RtcViewCommand::SetCueSoundsVolume(new_vol));
                    },
                )),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .p(px(spacing::SPACE_2))
                        .bg(mono_rgb(palette::BG_ELEVATED))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_MICRO))
                                .child(
                                    div()
                                        .font_family(typography::FONT_UI_SANS)
                                        .text_size(px(typography::TEXT_SM))
                                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                        .child("Join / Leave Chimes"),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child("Play local chimes when participants join or leave a call"),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_shrink_0()
                                .items_center()
                                .gap(px(spacing::SPACE_1))
                                .child(
                                    mono_ghost_button("settings-cue-test-join-leave", "[TEST]")
                                        .on_click(cx.listener(|this, _, _, _| {
                                            this.dispatch_rtc(RtcViewCommand::PreviewCallCue(
                                                UiCallCuePreview::JoinLeave,
                                            ));
                                        })),
                                )
                                .child(
                                    mono_toggle_button(
                                        "settings-cue-join-leave-toggle",
                                        if cue_join_leave_enabled { "ON" } else { "OFF" },
                                        cue_join_leave_enabled,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, _| {
                                            this.dispatch_rtc(
                                                RtcViewCommand::SetCueJoinLeaveEnabled(
                                                    !cue_join_leave_enabled,
                                                ),
                                            );
                                        },
                                    )),
                                ),
                        ),
                )
                .child(
                    div()
                        .p(px(spacing::SPACE_2))
                        .bg(mono_rgb(palette::BG_ELEVATED))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_MICRO))
                                .child(
                                    div()
                                        .font_family(typography::FONT_UI_SANS)
                                        .text_size(px(typography::TEXT_SM))
                                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                        .child("Mute / Deafen Feedback"),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child("Local tactile audio cues for mic mute, PTT, and deafen"),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_shrink_0()
                                .items_center()
                                .gap(px(spacing::SPACE_1))
                                .child(
                                    mono_ghost_button("settings-cue-test-mute-unmute", "[TEST]")
                                        .on_click(cx.listener(|this, _, _, _| {
                                            this.dispatch_rtc(RtcViewCommand::PreviewCallCue(
                                                UiCallCuePreview::MuteUnmute,
                                            ));
                                        })),
                                )
                                .child(
                                    mono_toggle_button(
                                        "settings-cue-mute-deafen-toggle",
                                        if cue_mute_deafen_enabled { "ON" } else { "OFF" },
                                        cue_mute_deafen_enabled,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, _| {
                                            this.dispatch_rtc(
                                                RtcViewCommand::SetCueMuteDeafenEnabled(
                                                    !cue_mute_deafen_enabled,
                                                ),
                                            );
                                        },
                                    )),
                                ),
                        ),
                )
                .child(
                    div()
                        .p(px(spacing::SPACE_2))
                        .bg(mono_rgb(palette::BG_ELEVATED))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_MICRO))
                                .child(
                                    div()
                                        .font_family(typography::FONT_UI_SANS)
                                        .text_size(px(typography::TEXT_SM))
                                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                        .child("Call Ringtones"),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child("Harmonic incoming ring and soft outgoing ringback"),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_shrink_0()
                                .items_center()
                                .gap(px(spacing::SPACE_1))
                                .child(
                                    mono_ghost_button("settings-cue-test-ringtone", "[TEST]")
                                        .on_click(cx.listener(|this, _, _, _| {
                                            this.dispatch_rtc(RtcViewCommand::PreviewCallCue(
                                                UiCallCuePreview::Ringtone,
                                            ));
                                        })),
                                )
                                .child(
                                    mono_toggle_button(
                                        "settings-cue-ringtone-toggle",
                                        if cue_ringtone_enabled { "ON" } else { "OFF" },
                                        cue_ringtone_enabled,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, _| {
                                            this.dispatch_rtc(
                                                RtcViewCommand::SetCueRingtoneEnabled(
                                                    !cue_ringtone_enabled,
                                                ),
                                            );
                                        },
                                    )),
                                ),
                        ),
                ),
        );

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_4))
        .child(input_selector)
        .when_some(rtc.mic_unavailable_warning.clone(), |col, msg| {
            col.child(
                div()
                    .px(px(spacing::SPACE_3))
                    .py(px(spacing::SPACE_2))
                    .bg(semantic_rgb(semantic::WARN_BG))
                    .border_1()
                    .border_color(semantic_rgb(semantic::WARN_BORDER))
                    .flex()
                    .items_center()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(semantic_rgb(semantic::WARN_FG))
                            .child("[NO MIC]"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_PRIMARY))
                            .child(SharedString::from(msg)),
                    ),
            )
        })
        .child(output_selector)
        .when(dummy_output_warning, |col| {
            col.child(
                div()
                    .px(px(spacing::SPACE_3))
                    .py(px(spacing::SPACE_2))
                    .bg(semantic_rgb(semantic::WARN_BG))
                    .border_1()
                    .border_color(semantic_rgb(semantic::WARN_BORDER))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(semantic_rgb(semantic::WARN_FG))
                    .child("Dummy Output / null sink detected — check PipeWire or audio driver."),
            )
        })
        .child(raw_alsa_toggle)
        .child(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .pb(px(spacing::SPACE_2))
                        .child(mono_section_overline("Voice Mode")),
                )
                .children(profile_cards),
        )
        .child(noise_suppression_row)
        .when_some(double_ns_mic, |col, mic_name| {
            col.child(
                div()
                    .px(px(spacing::SPACE_3))
                    .py(px(spacing::SPACE_2))
                    .bg(semantic_rgb(semantic::WARN_BG))
                    .border_1()
                    .border_color(semantic_rgb(semantic::WARN_BORDER))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(spacing::SPACE_3))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(semantic_rgb(semantic::WARN_FG))
                            .child(format!(
                                "Virtual mic detected ({mic_name}) — built-in RNNoise may double-process voice."
                            )),
                    )
                    .child(
                        mono_ghost_button("settings-audio-disable-double-ns", "TURN OFF")
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .on_click(cx.listener(|this, _, _, _| {
                                this.dispatch_rtc(RtcViewCommand::SetNoiseSuppressionEnabled(
                                    false,
                                ));
                            })),
                    ),
            )
        })
        .child(mic_gain_row)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(mono_section_overline("Microphone Input Mode"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .child(
                            mono_toggle_button("settings-mode-vad", "VAD", is_vad).on_click(
                                cx.listener(|this, _, _, _| {
                                    if !matches!(
                                        this.rtc_state().voice_input_mode,
                                        UiVoiceInputMode::VoiceActivity { .. }
                                    ) {
                                        let mode = vad_mode_for_toggle(this.rtc_state());
                                        this.dispatch_rtc(RtcViewCommand::SetVoiceInputMode(mode));
                                    }
                                }),
                            ),
                        )
                        .child(
                            mono_toggle_button("settings-mode-open", "Open Mic", is_open).on_click(
                                cx.listener(|this, _, _, _| {
                                    this.dispatch_rtc(RtcViewCommand::SetVoiceInputMode(
                                        UiVoiceInputMode::OpenMic,
                                    ));
                                }),
                            ),
                        )
                        .child(
                            mono_toggle_button("settings-mode-ptt", "Push-to-Talk", is_ptt)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.dispatch_rtc(RtcViewCommand::SetVoiceInputMode(
                                        UiVoiceInputMode::PushToTalk {
                                            release_delay_ms: 120,
                                        },
                                    ));
                                    this.ptt_shortcut_input
                                        .update(cx, |input, cx| input.focus(window, cx));
                                })),
                        ),
                )
                .child(mode_detail),
        )
        .child(mono_hairline_h())
        .child(call_ui_sounds_section)
        .child(mono_hairline_h())
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_3))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_SM))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child("Restore audio devices, voice profile, VAD/PTT mode, soundboard volume, and call cues to defaults."),
                )
                .child(
                    mono_framed_action_button(
                        "settings-audio-reset-defaults",
                        "[RESET AUDIO DEFAULTS]",
                    )
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .on_click(cx.listener(|this, _, _, cx| {
                        let default_trigger = UiPttConfig::default().preferred_trigger;
                        this.ptt_shortcut_input
                            .update(cx, |inp, cx| inp.set_text(default_trigger, cx));
                        this.dispatch_rtc(RtcViewCommand::ResetAudioDefaults);
                    })),
                ),
        )
        .into_any_element()
}

/// Returns the VAD [`UiVoiceInputMode`] to activate when clicking the `VAD` mode toggle,
/// preserving the user's configured threshold and holdover instead of resetting to defaults.
pub(crate) fn vad_mode_for_toggle(rtc: &UiRtcState) -> UiVoiceInputMode {
    match rtc.voice_input_mode {
        vad @ UiVoiceInputMode::VoiceActivity { .. } => vad,
        _ => UiVoiceInputMode::VoiceActivity {
            threshold_dbfs: rtc.last_vad_threshold_dbfs,
            holdover_ms: rtc.last_vad_holdover_ms,
            auto_sensitivity: rtc.last_vad_auto_sensitivity,
        },
    }
}
