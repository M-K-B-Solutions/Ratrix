//! Full-bleed `#000000` Call Stage, Live Telemetry HUD, and Call Control Strip (`SPEC.md` §4.4 & §5.4).

use std::collections::HashSet;

use gpui::{
    div, prelude::*, px, AnyElement, Context, FontWeight, MouseButton, MouseDownEvent,
    SharedString, Window,
};
use ratrix_core::{mxid_localpart, LayoutMode};
use ratrix_theme::{borders, palette, spacing, typography};

use crate::{
    layouts::shared::resolve_call_room_display_name,
    rtc_bridge::{
        is_local_preview_stream_key, RtcViewCommand, UiCallConnectionState, UiRtcState,
        UiVoiceInputMode,
    },
    shell::RatrixShell,
    style::{
        mono_call_e2ee_badge, mono_cta_button, mono_framed_action_button, mono_ghost_button,
        mono_rgb, mono_toggle_button,
    },
    timeline_state::derive_monogram_initials,
    views::encoder_rack::EncoderRackTab,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallStagePresentation {
    Hidden,
    CompactAudioBar,
    ExpandedVideoStage,
}

pub fn has_active_call_video(
    rtc: &UiRtcState,
    active_video_stream: Option<&(String, String)>,
    available_video_streams: &[(String, String)],
) -> bool {
    rtc.active_screenshare.is_some()
        || active_video_stream.is_some()
        || !available_video_streams.is_empty()
        || rtc.participants.values().any(|p| p.has_screenshare_video)
}

pub fn resolve_call_stage_presentation(
    layout: LayoutMode,
    call_active: bool,
    viewing_call_room: bool,
    has_active_video_or_screenshare: bool,
    manually_expanded: bool,
) -> CallStagePresentation {
    match layout {
        LayoutMode::LayoutB => CallStagePresentation::ExpandedVideoStage,
        LayoutMode::LayoutA => {
            if !call_active || !viewing_call_room {
                CallStagePresentation::Hidden
            } else if has_active_video_or_screenshare || manually_expanded {
                CallStagePresentation::ExpandedVideoStage
            } else {
                CallStagePresentation::CompactAudioBar
            }
        }
        LayoutMode::LayoutC => {
            if !call_active || !viewing_call_room {
                CallStagePresentation::Hidden
            } else if has_active_video_or_screenshare || manually_expanded {
                CallStagePresentation::ExpandedVideoStage
            } else {
                CallStagePresentation::Hidden
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallParticipantBadge {
    pub key: String,
    pub display_name: String,
    pub initials: String,
    pub is_local: bool,
    pub is_speaking: bool,
    pub is_muted: bool,
    pub is_sharing_screen: bool,
}

pub fn collect_call_participants(
    room_id: &str,
    rtc: &UiRtcState,
    local_user_id: Option<&str>,
    local_display_name: &str,
    local_speaking: bool,
) -> Vec<CallParticipantBadge> {
    if !rtc.connection.is_active() || rtc.active_room_id.as_deref() != Some(room_id) {
        return Vec::new();
    }

    let local_name = {
        let trimmed = local_display_name.trim();
        if trimmed.is_empty() {
            "You".to_owned()
        } else {
            trimmed.to_owned()
        }
    };
    let local_key = rtc
        .local_participant_id
        .clone()
        .or_else(|| local_user_id.map(str::to_owned))
        .unwrap_or_else(|| "__local__".to_owned());

    let mut out = Vec::with_capacity(rtc.participants.len() + 1);
    let mut seen_ids = HashSet::new();
    seen_ids.insert(local_key.clone());

    out.push(CallParticipantBadge {
        key: local_key,
        initials: derive_monogram_initials(&local_name),
        display_name: local_name,
        is_local: true,
        is_speaking: local_speaking && !rtc.mic_muted,
        is_muted: rtc.mic_muted || rtc.deafened,
        is_sharing_screen: rtc.active_screenshare.is_some(),
    });

    for p in rtc.participants.values() {
        if rtc.local_participant_id.as_deref() == Some(p.participant_id.as_str()) {
            continue;
        }
        if let Some(uid) = local_user_id {
            if !p.user_id.is_empty() && p.user_id == uid {
                continue;
            }
        }
        if !seen_ids.insert(p.participant_id.clone()) {
            continue;
        }

        let name = {
            let trimmed = p.display_name.trim();
            if trimmed.is_empty() {
                p.user_id.clone()
            } else {
                trimmed.to_owned()
            }
        };
        out.push(CallParticipantBadge {
            key: p.participant_id.clone(),
            initials: derive_monogram_initials(&name),
            display_name: name,
            is_local: false,
            is_speaking: p.is_speaking,
            is_muted: p.mic_muted_remotely || p.audio.voice_muted,
            is_sharing_screen: p.has_screenshare_video,
        });
    }

    out
}

/// Renders a slim horizontal monochrome participant strip for audio-only calls in Layout A.
pub fn render_compact_audio_call_bar(
    shell: &RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let rtc = shell.rtc_state();
    let app_state = shell.state();
    let active_room_id = app_state.active_room_id.as_str();
    let own_mxid = app_state.auth.user_id();
    let local_display_name = own_mxid
        .and_then(|uid| {
            app_state
                .known_display_name_for_sender(active_room_id, uid)
                .or_else(|| Some(mxid_localpart(uid).to_owned()))
        })
        .unwrap_or_else(|| "You".to_owned());
    let participants = collect_call_participants(
        active_room_id,
        rtc,
        own_mxid,
        &local_display_name,
        shell.mic_meter().gate_open,
    );
    let status_label = match rtc.connection {
        UiCallConnectionState::Connected => "● LIVE",
        UiCallConnectionState::Reconnecting => "● RECONN",
        _ => "● JOINING",
    };

    let participant_chips: Vec<AnyElement> = participants
        .into_iter()
        .map(|p| {
            let dot = if p.is_speaking { "●" } else { "○" };
            let border_color = if p.is_speaking {
                palette::BORDER_BRIGHT
            } else {
                palette::BORDER_SUBTLE
            };
            let bg_color = if p.is_speaking {
                palette::BG_HOVER
            } else {
                palette::BG_ELEVATED
            };
            let text_color = if p.is_speaking {
                palette::PURE_WHITE
            } else {
                palette::TEXT_PRIMARY
            };
            div()
                .px(px(spacing::SPACE_2))
                .py(px(2.0))
                .bg(mono_rgb(bg_color))
                .border_1()
                .border_color(mono_rgb(border_color))
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .max_w(px(180.0))
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(text_color))
                        .child(dot),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .when(p.is_speaking, |el| el.font_weight(FontWeight::BOLD))
                        .text_color(mono_rgb(text_color))
                        .child(SharedString::from(p.display_name)),
                )
                .when(p.is_muted, |chip| {
                    chip.child(
                        div()
                            .flex_shrink_0()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child("MUTED"),
                    )
                })
                .into_any_element()
        })
        .collect();

    div()
        .id("compact-audio-call-bar")
        .flex_shrink_0()
        .w_full()
        .px(px(spacing::SPACE_4))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(palette::BG_VOID))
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
                .gap(px(spacing::SPACE_2))
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(status_label),
                )
                .child(mono_call_e2ee_badge(rtc.telemetry.e2ee_status.clone()).flex_shrink_0())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .min_w_0()
                        .overflow_hidden()
                        .children(participant_chips),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .flex_shrink_0()
                .child(
                    mono_ghost_button("stage-expand-btn", "[EXPAND]").on_click(cx.listener(
                        |this, _, window, cx| {
                            this.set_call_stage_expanded(true, window, cx);
                        },
                    )),
                ),
        )
        .into_any_element()
}

const PREVIEW_CONTEXT_MENU_WIDTH: f32 = 188.0;
const PREVIEW_CONTEXT_MENU_HEIGHT: f32 = 74.0;
const PREVIEW_CONTEXT_MENU_MARGIN: f32 = 8.0;

/// Clamps a right-click context menu coordinate so it never overflows `viewport_size`.
#[inline]
pub fn clamp_context_menu_position(
    raw_x: f32,
    raw_y: f32,
    menu_w: f32,
    menu_h: f32,
    viewport_w: f32,
    viewport_h: f32,
) -> (f32, f32) {
    let max_x =
        (viewport_w - menu_w - PREVIEW_CONTEXT_MENU_MARGIN).max(PREVIEW_CONTEXT_MENU_MARGIN);
    let max_y =
        (viewport_h - menu_h - PREVIEW_CONTEXT_MENU_MARGIN).max(PREVIEW_CONTEXT_MENU_MARGIN);
    (
        raw_x.clamp(PREVIEW_CONTEXT_MENU_MARGIN, max_x),
        raw_y.clamp(PREVIEW_CONTEXT_MENU_MARGIN, max_y),
    )
}

/// Renders the primary Call Stage (used directly in Layout B and as an expandable stage in Layouts A & C).
pub fn render_call_stage(
    shell: &mut RatrixShell,
    right_hud_control: Option<AnyElement>,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let rtc = shell.rtc_state().clone();
    let app_state = shell.state();
    let is_active = rtc.connection.is_active();
    let is_connected = matches!(rtc.connection, UiCallConnectionState::Connected);
    let is_sharing = rtc.active_screenshare.is_some();
    let active_room_id = app_state.active_room_id.clone();
    let call_room_label = resolve_call_room_display_name(
        app_state,
        rtc.active_room_id.as_deref().filter(|_| is_active),
    );
    let standby_room_label = resolve_call_room_display_name(app_state, None);

    let compact_summary = rtc.telemetry.format_compact_summary();
    let hud_line = rtc.telemetry.format_hud_line();
    let hud_expanded = shell.telemetry_hud_expanded;
    let has_video = shell.active_video_stream.is_some();
    let is_local_preview = shell
        .active_video_stream
        .as_ref()
        .is_some_and(is_local_preview_stream_key);
    let is_watching_preview = shell.is_watching_local_preview();
    let multi_streams = shell.available_video_streams.clone();

    let stage_canvas: AnyElement = if has_video {
        div()
            .id("stage-video-canvas")
            .relative()
            .flex_1()
            .min_h(px(120.0))
            .w_full()
            .overflow_hidden()
            .bg(mono_rgb(palette::BG_VOID))
            .child(shell.video_viewport.clone())
            .when(is_local_preview, |canvas| {
                canvas
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.open_local_preview_context_menu(
                                f32::from(ev.position.x),
                                f32::from(ev.position.y),
                                cx,
                            );
                        }),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(spacing::SPACE_2))
                            .left(px(spacing::SPACE_2))
                            .px(px(spacing::SPACE_2))
                            .py(px(2.0))
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .border_1()
                            .border_color(mono_rgb(palette::BORDER_STRONG))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .child("LOCAL PREVIEW · Right-click to hide"),
                    )
            })
            .into_any_element()
    } else if is_active {
        let participant_cards: Vec<AnyElement> = rtc
            .participants
            .values()
            .map(|p| {
                let glyph = if p.is_speaking { "●" } else { "○" };
                let mut tags: Vec<&'static str> = Vec::with_capacity(4);
                tags.push(if p.mic_muted_remotely || p.audio.voice_muted {
                    "Muted"
                } else {
                    "Voice"
                });
                if p.has_screenshare_video {
                    tags.push("Screen");
                }
                if p.has_screenshare_audio {
                    tags.push("Audio");
                }
                tags.push(if p.e2ee_key_installed { "E2EE" } else { "Sync" });
                div()
                    .py(px(spacing::SPACE_2))
                    .pr(px(spacing::SPACE_3))
                    .pl(px(if p.is_speaking {
                        spacing::SPACE_3 - 2.0
                    } else {
                        spacing::SPACE_3
                    }))
                    .w(px(210.0))
                    .bg(mono_rgb(if p.is_speaking {
                        palette::BG_HOVER
                    } else {
                        palette::BG_ELEVATED
                    }))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .when(p.is_speaking, |c| {
                        c.border_l_2()
                            .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    })
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_MICRO))
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_SM))
                            .font_weight(if p.is_speaking {
                                FontWeight::BOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .overflow_hidden()
                            .child(SharedString::from(format!("{glyph} {}", p.display_name))),
                    )
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child(SharedString::from(tags.join(" · "))),
                    )
                    .into_any_element()
            })
            .collect();

        div()
            .id("stage-active-canvas")
            .flex_1()
            .min_h(px(120.0))
            .w_full()
            .overflow_y_scroll()
            .p(px(spacing::SPACE_4))
            .bg(mono_rgb(palette::BG_VOID))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(spacing::SPACE_3))
            .child(
                div()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_MD))
                    .font_weight(FontWeight::BOLD)
                    .text_color(mono_rgb(palette::PURE_WHITE))
                    .child(SharedString::from(format!(
                        "● {} · {}",
                        rtc.connection.tag(),
                        call_room_label
                    ))),
            )
            .when_some(rtc.active_screenshare.as_ref(), |col, share| {
                col.child(
                    div()
                        .id("stage-local-preview-standby-card")
                        .cursor_pointer()
                        .px(px(spacing::SPACE_3))
                        .py(px(spacing::SPACE_2))
                        .bg(mono_rgb(palette::BG_ELEVATED))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_STRONG))
                        .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(spacing::SPACE_MICRO))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_local_preview_watching(true, window, cx);
                        }))
                        .child(
                            div()
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .child(SharedString::from(format!(
                                    "Broadcasting · {} {} {} · {}",
                                    share.config.codec.label(),
                                    share.config.resolution.label(),
                                    share.config.fps.label(),
                                    share.selected_encoder_backend.short_tag(),
                                ))),
                        )
                        .child(
                            div()
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .child("Local preview hidden — click to watch"),
                        ),
                )
            })
            .when(participant_cards.is_empty(), |col| {
                col.child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child("Waiting for peers to join or publish video"),
                )
            })
            .when(!participant_cards.is_empty(), |col| {
                col.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .justify_center()
                        .gap(px(spacing::SPACE_2))
                        .children(participant_cards),
                )
            })
            .into_any_element()
    } else {
        let join_room_id = active_room_id.clone();
        let can_join = !join_room_id.is_empty();
        div()
            .flex_1()
            .min_h(px(136.0))
            .w_full()
            .overflow_hidden()
            .px(px(spacing::SPACE_4))
            .py(px(spacing::SPACE_3))
            .bg(mono_rgb(palette::BG_VOID))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(spacing::SPACE_2))
            .child(
                div()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_MD))
                    .font_weight(FontWeight::BOLD)
                    .text_color(mono_rgb(palette::PURE_WHITE))
                    .child("Call Stage · Standby"),
            )
            .child(
                div()
                    .w_full()
                    .text_center()
                    .font_family(typography::FONT_UI_SANS)
                    .text_size(px(typography::TEXT_SM))
                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                    .child("48 kHz Opus voice, hardware screenshare, and per-participant AES-GCM E2EE."),
            )
            .when(can_join, |col| {
                col.child(
                    mono_cta_button(
                        "stage-idle-join-btn",
                        SharedString::from(format!("Join {standby_room_label}")),
                        true,
                    )
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.join_call_in_room(join_room_id.clone());
                    })),
                )
            })
            .into_any_element()
    };

    let is_ptt = matches!(rtc.voice_input_mode, UiVoiceInputMode::PushToTalk { .. });
    let show_primary_call_controls = !matches!(app_state.layout, LayoutMode::LayoutA);
    let rack_enc_active =
        shell.encoder_rack_open && shell.encoder_rack_form.tab == EncoderRackTab::Encoder;
    let rack_mix_active =
        shell.encoder_rack_open && shell.encoder_rack_form.tab == EncoderRackTab::Mixer;
    let rack_sb_active =
        shell.encoder_rack_open && shell.encoder_rack_form.tab == EncoderRackTab::Soundboard;
    let join_room_for_bar = active_room_id;

    let header_room_label = if is_active {
        format!("● {} · {call_room_label}", rtc.connection.tag())
    } else {
        format!("Standby · {standby_room_label}")
    };

    div()
        .flex_1()
        .w_full()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .bg(mono_rgb(palette::BG_VOID))
        .flex()
        .flex_col()
        // 1. Compact single-line Call Stage header
        .child(
            div()
                .h(px(spacing::ROOM_HEADER_HEIGHT))
                .flex_shrink_0()
                .px(px(spacing::SPACE_3))
                .bg(mono_rgb(palette::BG_VOID))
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
                        .gap(px(spacing::SPACE_2))
                        .min_w_0()
                        .flex_1()
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_SM))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(if is_active {
                                    palette::PURE_WHITE
                                } else {
                                    palette::TEXT_PRIMARY
                                }))
                                .child(SharedString::from(header_room_label)),
                        )
                        .when(!compact_summary.is_empty(), |row| {
                            row.child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                    .child(SharedString::from(compact_summary)),
                            )
                        })
                        .when(is_active, |row| {
                            row.child(
                                mono_call_e2ee_badge(rtc.telemetry.e2ee_status.clone())
                                    .flex_shrink_0(),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .flex_shrink_0()
                        .when(is_sharing, |row| {
                            row.child(
                                mono_toggle_button(
                                    "stage-preview-toggle-btn",
                                    "Preview",
                                    is_watching_preview,
                                )
                                .on_click(cx.listener(
                                    |this, _, window, cx| {
                                        this.toggle_local_screenshare_preview(window, cx);
                                    },
                                )),
                            )
                        })
                        .child(
                            mono_toggle_button(
                                "stage-telemetry-toggle-btn",
                                if hud_expanded { "Stats ▾" } else { "Stats" },
                                hud_expanded,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.telemetry_hud_expanded = !this.telemetry_hud_expanded;
                                cx.notify();
                            })),
                        )
                        .children(right_hud_control),
                ),
        )
        // Expandable detailed Telemetry HUD strip (collapsed by default)
        .when(hud_expanded, |col| {
            col.child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px(px(spacing::SPACE_3))
                    .py(px(spacing::SPACE_1))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_b_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                    .overflow_hidden()
                    .child(SharedString::from(hud_line)),
            )
        })
        // Optional non-fatal RTC error strip
        .when_some(rtc.last_error.clone(), |col, err| {
            col.child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_b_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .child(
                        div()
                            .w_full()
                            .pl(px(spacing::SPACE_3 - 2.0))
                            .pr(px(spacing::SPACE_3))
                            .py(px(spacing::SPACE_2))
                            .border_l_2()
                            .border_color(mono_rgb(palette::BORDER_BRIGHT))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                    .child(SharedString::from(format!("RTC Error: {err}"))),
                            )
                            .child(
                                mono_ghost_button("stage-dismiss-err-btn", "Dismiss")
                                    .flex_shrink_0()
                                    .on_click(cx.listener(|this, _, _, _| {
                                        this.dispatch_rtc(RtcViewCommand::DismissError);
                                    })),
                            ),
                    ),
            )
        })
        // Optional multi-stream selector when >1 remote screenshares are active
        .when(multi_streams.len() > 1, |col| {
            let active_key = shell.active_video_stream.clone();
            let chips: Vec<AnyElement> = multi_streams
                .into_iter()
                .enumerate()
                .map(|(idx, key)| {
                    let is_sel = active_key.as_ref() == Some(&key);
                    let label = if is_local_preview_stream_key(&key) {
                        "Local Preview".to_owned()
                    } else {
                        rtc.participants
                            .get(&key.0)
                            .map(|p| format!("Stream: {}", p.display_name))
                            .unwrap_or_else(|| format!("Stream {}", idx + 1))
                    };
                    let key_for_click = key.clone();
                    mono_toggle_button(
                        SharedString::from(format!("stage-stream-sel-{idx}")),
                        label,
                        is_sel,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_video_stream(key_for_click.clone(), window, cx);
                    }))
                    .into_any_element()
                })
                .collect();
            col.child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px(px(spacing::SPACE_3))
                    .py(px(spacing::SPACE_1))
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_b_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .flex()
                    .items_center()
                    .gap(px(spacing::SPACE_1))
                    .children(chips),
            )
        })
        // 2. Full-bleed #000000 video canvas
        .child(stage_canvas)
        // 3. Bottom Call Control Strip (`44px` compact single-row Swiss control bar)
        .child(
            div()
                .h(px(spacing::CALL_CONTROL_BAR_HEIGHT))
                .flex_shrink_0()
                .px(px(spacing::SPACE_3))
                .bg(mono_rgb(palette::BG_ELEVATED))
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
                        .min_w_0()
                        .when(show_primary_call_controls, |row| {
                            row.child(
                                mono_toggle_button(
                                    "stage-mic-btn",
                                    if rtc.mic_muted { "Muted" } else { "Mic" },
                                    rtc.mic_muted,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, _| {
                                        this.dispatch_rtc(RtcViewCommand::SetMicMuted(
                                            !rtc.mic_muted,
                                        ));
                                    },
                                )),
                            )
                            .child(
                                mono_toggle_button(
                                    "stage-deaf-btn",
                                    if rtc.deafened { "Deaf" } else { "Deafen" },
                                    rtc.deafened,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, _| {
                                        this.dispatch_rtc(RtcViewCommand::SetDeafened(
                                            !rtc.deafened,
                                        ));
                                    },
                                )),
                            )
                            .when(is_ptt, |row| {
                                row.child(
                                    mono_toggle_button(
                                        "stage-ptt-hold-btn",
                                        if rtc.ptt_pressed { "PTT · TX" } else { "PTT" },
                                        rtc.ptt_pressed,
                                    )
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, _| {
                                            this.dispatch_rtc(RtcViewCommand::SetPttPressed(true));
                                        }),
                                    )
                                    .on_mouse_up(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, _| {
                                            this.dispatch_rtc(RtcViewCommand::SetPttPressed(false));
                                        }),
                                    ),
                                )
                            })
                            .child(
                                mono_toggle_button(
                                    "stage-share-btn",
                                    if is_sharing { "Stop Share" } else { "Share" },
                                    is_sharing,
                                )
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        if is_sharing {
                                            this.stop_screenshare(window, cx);
                                        } else if is_connected {
                                            this.submit_screenshare_config(false, cx);
                                        } else {
                                            this.open_encoder_rack(EncoderRackTab::Encoder, cx);
                                        }
                                    },
                                )),
                            )
                            .child(
                                div()
                                    .w(px(borders::HAIRLINE_DIVIDER))
                                    .h(px(spacing::SPACE_4))
                                    .mx(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BORDER_SUBTLE)),
                            )
                        })
                        .child(
                            mono_toggle_button(
                                "stage-encoder-rack-btn",
                                "Encoder",
                                rack_enc_active,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if rack_enc_active {
                                        this.encoder_rack_open = false;
                                        cx.notify();
                                    } else {
                                        this.open_encoder_rack(EncoderRackTab::Encoder, cx);
                                    }
                                },
                            )),
                        )
                        .child(
                            mono_toggle_button(
                                "stage-mixer-btn",
                                SharedString::from(format!("Mixer ({})", rtc.participants.len())),
                                rack_mix_active,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if rack_mix_active {
                                        this.encoder_rack_open = false;
                                        cx.notify();
                                    } else {
                                        this.open_encoder_rack(EncoderRackTab::Mixer, cx);
                                    }
                                },
                            )),
                        )
                        .child(
                            mono_toggle_button(
                                "stage-soundboard-btn",
                                "Soundboard",
                                rack_sb_active,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if rack_sb_active {
                                        this.encoder_rack_open = false;
                                        cx.notify();
                                    } else {
                                        this.open_encoder_rack(EncoderRackTab::Soundboard, cx);
                                    }
                                },
                            )),
                        ),
                )
                .when(show_primary_call_controls, |bar| {
                    bar.child(if is_active {
                        mono_framed_action_button("stage-disconnect-btn", "Disconnect")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.disconnect_call(window, cx);
                            }))
                            .into_any_element()
                    } else {
                        let can_join = !join_room_for_bar.is_empty();
                        mono_cta_button("stage-join-btn", "Join Call", can_join)
                            .when(can_join, |btn| {
                                btn.on_click(cx.listener(move |this, _, _, _| {
                                    this.join_call_in_room(join_room_for_bar.clone());
                                }))
                            })
                            .into_any_element()
                    })
                }),
        )
        .into_any_element()
}

/// Renders the root-level right-click monochrome context menu over the active local preview.
pub fn render_local_preview_context_menu(
    shell: &RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    let (raw_x, raw_y) = shell.local_preview.context_menu_pos?;
    let viewport = window.viewport_size();
    let (x, y) = clamp_context_menu_position(
        raw_x,
        raw_y,
        PREVIEW_CONTEXT_MENU_WIDTH,
        PREVIEW_CONTEXT_MENU_HEIGHT,
        f32::from(viewport.width),
        f32::from(viewport.height),
    );

    Some(
        div()
            .id("local-preview-ctx-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close_local_preview_context_menu(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.close_local_preview_context_menu(cx);
                }),
            )
            .child(
                div()
                    .id("local-preview-ctx-menu")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(PREVIEW_CONTEXT_MENU_WIDTH))
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_STRONG))
                    .p(px(spacing::SPACE_1))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down(MouseButton::Right, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .id("local-preview-ctx-hide")
                            .cursor_pointer()
                            .w_full()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.set_local_preview_watching(false, window, cx);
                            }))
                            .child("Hide Preview"),
                    )
                    .child(
                        div()
                            .id("local-preview-ctx-stop")
                            .cursor_pointer()
                            .w_full()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_PRIMARY))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.stop_screenshare(window, cx);
                            }))
                            .child("Stop Share"),
                    ),
            )
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use ratrix_core::LayoutMode;

    use super::{
        clamp_context_menu_position, collect_call_participants, has_active_call_video,
        resolve_call_stage_presentation, CallStagePresentation,
    };
    use crate::rtc_bridge::{
        UiCallConnectionState, UiEncoderBackend, UiParticipantAudio, UiParticipantState,
        UiResolvedScreensharePlan, UiRtcState, UiScreenshareConfig,
    };

    #[test]
    fn context_menu_clamps_within_viewport_bounds() {
        assert_eq!(
            clamp_context_menu_position(300.0, 200.0, 188.0, 74.0, 1280.0, 800.0),
            (300.0, 200.0)
        );
        // Near bottom-right edge -> clamped cleanly inside margin.
        let (x, y) = clamp_context_menu_position(1260.0, 790.0, 188.0, 74.0, 1280.0, 800.0);
        assert_eq!(x, 1280.0 - 188.0 - 8.0);
        assert_eq!(y, 800.0 - 74.0 - 8.0);
        // Negative / near top-left -> clamped to margin.
        assert_eq!(
            clamp_context_menu_position(-10.0, 0.0, 188.0, 74.0, 1280.0, 800.0),
            (8.0, 8.0)
        );
    }

    #[test]
    fn call_stage_presentation_auto_collapses_and_distinguishes_audio_from_video() {
        // Idle / disconnected or viewing a different text room -> Hidden (even if manually_expanded).
        assert_eq!(
            resolve_call_stage_presentation(LayoutMode::LayoutA, false, true, false, false),
            CallStagePresentation::Hidden
        );
        assert_eq!(
            resolve_call_stage_presentation(LayoutMode::LayoutA, false, true, false, true),
            CallStagePresentation::Hidden
        );
        assert_eq!(
            resolve_call_stage_presentation(LayoutMode::LayoutA, true, false, true, true),
            CallStagePresentation::Hidden
        );

        // Audio-only call in the call room -> CompactAudioBar.
        assert_eq!(
            resolve_call_stage_presentation(LayoutMode::LayoutA, true, true, false, false),
            CallStagePresentation::CompactAudioBar
        );

        // Manual expand or active video/screenshare -> ExpandedVideoStage.
        assert_eq!(
            resolve_call_stage_presentation(LayoutMode::LayoutA, true, true, false, true),
            CallStagePresentation::ExpandedVideoStage
        );
        assert_eq!(
            resolve_call_stage_presentation(LayoutMode::LayoutA, true, true, true, false),
            CallStagePresentation::ExpandedVideoStage
        );

        // Layout B always shows ExpandedVideoStage; Layout C hides when audio-only unless expanded.
        assert_eq!(
            resolve_call_stage_presentation(LayoutMode::LayoutB, false, false, false, false),
            CallStagePresentation::ExpandedVideoStage
        );
        assert_eq!(
            resolve_call_stage_presentation(LayoutMode::LayoutC, true, true, false, false),
            CallStagePresentation::Hidden
        );
        assert_eq!(
            resolve_call_stage_presentation(LayoutMode::LayoutC, true, true, true, false),
            CallStagePresentation::ExpandedVideoStage
        );

        let mut rtc = UiRtcState::default();
        assert!(!has_active_call_video(&rtc, None, &[]));
        rtc.active_screenshare = Some(UiResolvedScreensharePlan {
            config: UiScreenshareConfig::default(),
            selected_encoder_backend: UiEncoderBackend::Software,
            selected_encoder_name: "SW".to_owned(),
            fallback_reason: None,
        });
        assert!(has_active_call_video(&rtc, None, &[]));
    }

    #[test]
    fn collect_call_participants_filters_room_and_deduplicates_local_user() {
        let mut rtc = UiRtcState {
            connection: UiCallConnectionState::Connected,
            active_room_id: Some("!voice:hs".to_owned()),
            local_participant_id: Some("p-local".to_owned()),
            mic_muted: true,
            ..Default::default()
        };
        rtc.participants.insert(
            "p-local".to_owned(),
            UiParticipantState {
                participant_id: "p-local".to_owned(),
                user_id: "@alice:hs".to_owned(),
                device_id: "DEV1".to_owned(),
                display_name: "Alice".to_owned(),
                audio: UiParticipantAudio::default(),
                is_speaking: true,
                mic_muted_remotely: false,
                has_screenshare_video: false,
                has_screenshare_audio: false,
                e2ee_key_installed: true,
            },
        );
        rtc.participants.insert(
            "p-bob".to_owned(),
            UiParticipantState {
                participant_id: "p-bob".to_owned(),
                user_id: "@bob:hs".to_owned(),
                device_id: "DEV2".to_owned(),
                display_name: "Bob".to_owned(),
                audio: UiParticipantAudio::default(),
                is_speaking: true,
                mic_muted_remotely: false,
                has_screenshare_video: true,
                has_screenshare_audio: false,
                e2ee_key_installed: true,
            },
        );

        // Non-matching room returns empty.
        assert!(
            collect_call_participants("!other:hs", &rtc, Some("@alice:hs"), "Alice", true)
                .is_empty()
        );

        // Matching room includes local once + remote Bob.
        let list = collect_call_participants("!voice:hs", &rtc, Some("@alice:hs"), "Alice", true);
        assert_eq!(list.len(), 2);
        assert!(list[0].is_local);
        assert_eq!(list[0].display_name, "Alice");
        assert!(list[0].is_muted);
        assert!(!list[0].is_speaking);
        assert!(!list[1].is_local);
        assert_eq!(list[1].display_name, "Bob");
        assert!(list[1].is_speaking);
        assert!(list[1].is_sharing_screen);
    }
}
