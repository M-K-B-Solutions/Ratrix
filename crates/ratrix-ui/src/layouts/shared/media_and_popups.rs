//! Avatar/MXC image rendering, bottom user bar, and shortcode/mention autocomplete popups.

use gpui::{
    div, img, prelude::*, px, AnyElement, ClickEvent, Context, FontWeight, ImageSource, ObjectFit,
    SharedString,
};
use ratrix_core::CoreCommand;
use ratrix_theme::{palette, semantic, spacing, typography};

use crate::{
    media_assets::MediaAssetView,
    rtc_bridge::RtcViewCommand,
    shell::RatrixShell,
    style::{
        call_connection_semantic_hue, classify_call_quality, inverted_active_bg, inverted_hover_bg,
        mono_avatar_tile, mono_rgb, mono_toggle_button, render_status_square,
        semantic_danger_button, semantic_danger_toggle_button, semantic_rgb, tactile_hard_shadow,
    },
    timeline_state::derive_monogram_initials,
    views::{
        call_stage::share_audio_toggle_label, emoji_picker::PickerTarget,
        encoder_rack::EncoderRackTab,
    },
};

use super::*;

pub(super) fn clamp_preview_box(
    width: Option<u32>,
    height: Option<u32>,
    max_w: f32,
    max_h: f32,
    default_w: f32,
    default_h: f32,
) -> (f32, f32) {
    match (width, height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => {
            let wf = w as f32;
            let hf = h as f32;
            let scale = (max_w / wf).min(max_h / hf).min(1.0);
            ((wf * scale).max(64.0), (hf * scale).max(48.0))
        }
        _ => (default_w, default_h),
    }
}

/// Resolves a sender's `mxc://` avatar URL from room member state (falling back to own profile).
pub fn resolve_sender_avatar_url<'a>(
    state: &'a ratrix_core::AppState,
    room_id: &str,
    sender: &str,
) -> Option<&'a str> {
    if let Some(url) = state
        .room_members_for(room_id)
        .and_then(|snap| snap.members.iter().find(|m| m.user_id == sender))
        .and_then(|m| m.avatar_url.as_deref())
        .map(str::trim)
        .filter(|u| u.starts_with("mxc://"))
    {
        return Some(url);
    }
    if state.auth.user_id() == Some(sender) {
        return state
            .account_profile
            .as_ref()
            .and_then(|p| p.avatar_url.as_deref())
            .map(str::trim)
            .filter(|u| u.starts_with("mxc://"));
    }
    None
}

/// Renders a square Neo-Brutalist `mxc://` avatar image when loaded, falling back to monogram tile.
pub fn render_avatar_or_monogram(
    shell: &mut RatrixShell,
    element_id: SharedString,
    avatar_url: Option<&str>,
    initials: &str,
    size_px: f32,
) -> AnyElement {
    if let Some(mxc_uri) = avatar_url
        .map(str::trim)
        .filter(|u| u.starts_with("mxc://"))
    {
        shell.ensure_media_requested(mxc_uri);
        if let MediaAssetView::Ready(render_img) = shell.media_assets.lookup(mxc_uri) {
            return img(ImageSource::Render(render_img.clone()))
                .id(element_id)
                .w(px(size_px))
                .h(px(size_px))
                .flex_shrink_0()
                .object_fit(ObjectFit::Cover)
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .into_any_element();
        }
    }
    mono_avatar_tile(initials, size_px).into_any_element()
}

/// Renders a non-blocking `mxc://` image box with deterministic dimensions and monochrome fallback.
pub fn render_mxc_image_box(
    shell: &mut RatrixShell,
    element_id: SharedString,
    mxc_uri: &str,
    alt_label: &str,
    width_px: f32,
    height_px: f32,
    bordered_frame: bool,
) -> AnyElement {
    shell.ensure_media_requested(mxc_uri);
    match shell.media_assets.lookup(mxc_uri) {
        MediaAssetView::Ready(render_img) => {
            let rendered = img(ImageSource::Render(render_img.clone()))
                .id(element_id)
                .w(px(width_px))
                .h(px(height_px))
                .flex_shrink_0()
                .object_fit(ObjectFit::Contain);
            if bordered_frame {
                div()
                    .p(px(spacing::SPACE_MICRO))
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .hover(|s| s.border_color(mono_rgb(palette::BORDER_STRONG)))
                    .child(rendered)
                    .into_any_element()
            } else {
                rendered.into_any_element()
            }
        }
        MediaAssetView::Failed(_) => div()
            .px(px(spacing::SPACE_MICRO))
            .bg(mono_rgb(palette::BG_ELEVATED))
            .border_1()
            .border_color(mono_rgb(palette::BORDER_SUBTLE))
            .font_family(typography::FONT_TABULAR_MONO)
            .text_size(px(typography::TEXT_2XS))
            .text_color(mono_rgb(palette::TEXT_MUTED))
            .child(SharedString::from(format!(":{alt_label}:")))
            .into_any_element(),
        MediaAssetView::Absent | MediaAssetView::Loading => div()
            .w(px(width_px))
            .h(px(height_px))
            .flex_shrink_0()
            .bg(mono_rgb(palette::BG_ELEVATED))
            .border_1()
            .border_color(mono_rgb(palette::BORDER_SUBTLE))
            .into_any_element(),
    }
}

pub(super) fn clamp_sticker_box(
    width: Option<u32>,
    height: Option<u32>,
    max_edge: f32,
    default_edge: f32,
) -> (f32, f32) {
    match (width, height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => {
            let wf = w as f32;
            let hf = h as f32;
            let scale = (max_edge / wf.max(hf)).min(1.0);
            ((wf * scale).max(32.0), (hf * scale).max(32.0))
        }
        _ => (default_edge, default_edge),
    }
}

/// Renders the persistent bottom local user / mic / deafen control bar.
pub fn render_bottom_user_bar(
    shell: &mut RatrixShell,
    id_prefix: &'static str,
    vis: CallUiVisibility,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let rtc = shell.rtc_state();
    let mic_force_muted = rtc.mic_force_muted_by_room;
    let mic_muted = rtc.mic_muted || mic_force_muted;
    let deafened = rtc.deafened;
    let call_active = rtc.connection.is_active();
    let is_sharing = rtc.active_screenshare.is_some();
    let active_call_room_id = rtc.active_room_id.clone();
    let call_room_label =
        resolve_call_room_display_name(shell.state(), active_call_room_id.as_deref());
    let dock_status_label = docked_voice_status_label(&rtc.connection);
    let rtt_label = rtc
        .telemetry
        .rtt_ms
        .map_or_else(|| "--ms".to_owned(), |ms| format!("{ms}ms"));
    let call_conn_hue = call_connection_semantic_hue(&rtc.connection);
    let call_quality_hue =
        classify_call_quality(rtc.telemetry.rtt_ms, rtc.telemetry.packet_loss_pct).semantic_hue();
    let local_screenshare_audio_active = rtc.local_screenshare_audio_active;
    let voice_details_open = shell.voice_details_popover.is_some();
    let profile_popover_open = shell.profile_popover.is_some();
    let own_status = shell.state().effective_user_presence();
    let own_mxid = shell.state().auth.user_id().map(str::to_owned);
    let handle_str = own_mxid
        .as_deref()
        .and_then(|uid| {
            shell
                .state()
                .known_display_name_for_sender(&shell.state().active_room_id, uid)
                .or_else(|| Some(ratrix_core::mxid_localpart(uid).to_owned()))
        })
        .unwrap_or_else(|| "local".to_owned());
    let own_avatar_url = own_mxid
        .as_deref()
        .and_then(|uid| {
            resolve_sender_avatar_url(shell.state(), &shell.state().active_room_id, uid)
        })
        .map(str::to_owned);
    let own_initials = derive_monogram_initials(&handle_str);
    let own_avatar_el = render_avatar_or_monogram(
        shell,
        SharedString::from(format!("{id_prefix}-local-user-avatar")),
        own_avatar_url.as_deref(),
        &own_initials,
        28.0,
    );
    let profile_mxid = own_mxid.clone();

    let mic_label = if mic_force_muted {
        "SERVER MUTED"
    } else if mic_muted {
        "Muted"
    } else {
        "Mic"
    };
    let deaf_label = if deafened { "Deaf" } else { "Deafen" };

    div()
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .when(vis.show_mini_call_bar && call_active, |col| {
            let jump_room_id = active_call_room_id.clone();
            col.child(
                div()
                    .id(SharedString::from(format!(
                        "{id_prefix}-voice-connected-dock"
                    )))
                    .w_full()
                    .min_w_0()
                    .px(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_2))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_t_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_1))
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(spacing::SPACE_1))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(
                                        call_conn_hue
                                            .map(|hue| semantic_rgb(semantic::tone(hue).fg))
                                            .unwrap_or_else(|| mono_rgb(palette::TEXT_MUTED)),
                                    )
                                    .child(dock_status_label),
                            )
                            .child({
                                let quality_hue = call_quality_hue;
                                let ping_btn = div()
                                    .id(SharedString::from(format!(
                                        "{id_prefix}-voice-dock-ping-btn"
                                    )))
                                    .cursor_pointer()
                                    .flex_shrink_0()
                                    .px(px(spacing::SPACE_1))
                                    .py(px(1.0))
                                    .border_1();
                                let ping_btn = if voice_details_open {
                                    ping_btn
                                        .bg(mono_rgb(palette::PURE_WHITE))
                                        .text_color(mono_rgb(palette::INVERT_FG))
                                        .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                        .hover(|s| s.bg(inverted_hover_bg()))
                                        .active(|s| {
                                            s.bg(inverted_active_bg())
                                                .border_color(inverted_active_bg())
                                        })
                                } else if let Some(hue) = quality_hue {
                                    let tone = semantic::tone(hue);
                                    ping_btn
                                        .bg(semantic_rgb(tone.bg))
                                        .text_color(semantic_rgb(tone.fg))
                                        .border_color(semantic_rgb(tone.border))
                                        .hover(move |s| {
                                            s.bg(semantic_rgb(tone.bg_hover))
                                                .border_color(semantic_rgb(tone.fg))
                                        })
                                        .active(move |s| {
                                            s.bg(mono_rgb(palette::BG_BASE))
                                                .border_color(semantic_rgb(tone.border))
                                        })
                                } else {
                                    ping_btn
                                        .bg(mono_rgb(palette::BG_ELEVATED))
                                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                        .hover(|s| {
                                            s.bg(mono_rgb(palette::BG_HOVER))
                                                .text_color(mono_rgb(palette::PURE_WHITE))
                                                .border_color(mono_rgb(palette::BORDER_STRONG))
                                        })
                                        .active(|s| {
                                            s.bg(mono_rgb(palette::BG_BASE))
                                                .border_color(mono_rgb(palette::BORDER_STRONG))
                                        })
                                };
                                ping_btn
                                    .on_click(cx.listener(|this, ev: &ClickEvent, _, cx| {
                                        cx.stop_propagation();
                                        let pos = ev.position();
                                        this.toggle_voice_details_popover(
                                            f32::from(pos.x),
                                            f32::from(pos.y),
                                            cx,
                                        );
                                    }))
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_2XS))
                                            .font_weight(FontWeight::BOLD)
                                            .whitespace_nowrap()
                                            .child(SharedString::from(rtt_label)),
                                    )
                            }),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "{id_prefix}-voice-dock-room-link"
                            )))
                            .w_full()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .when_some(jump_room_id, |el, target_room_id| {
                                el.cursor_pointer()
                                    .hover(|s| s.text_color(mono_rgb(palette::PURE_WHITE)))
                                    .on_click(cx.listener(move |this, _, _, _| {
                                        this.dispatch(CoreCommand::SelectRoom(
                                            target_room_id.clone(),
                                        ));
                                    }))
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .truncate()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .child(SharedString::from(format!("◈ {call_room_label}"))),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(spacing::SPACE_1))
                            .child(
                                mono_toggle_button(
                                    SharedString::from(format!("{id_prefix}-voice-dock-share-btn")),
                                    if is_sharing {
                                        "Stop Share"
                                    } else {
                                        "Screenshare"
                                    },
                                    is_sharing,
                                )
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        if is_sharing {
                                            this.stop_screenshare(window, cx);
                                        } else {
                                            this.open_encoder_rack(EncoderRackTab::Encoder, cx);
                                        }
                                    },
                                )),
                            )
                            .child(
                                semantic_danger_button(
                                    SharedString::from(format!(
                                        "{id_prefix}-voice-dock-disconnect-btn"
                                    )),
                                    "Disconnect",
                                    true,
                                )
                                .on_click(cx.listener(
                                    |this, _, window, cx| {
                                        this.disconnect_call(window, cx);
                                    },
                                )),
                            ),
                    )
                    .when(is_sharing && !vis.call_stage_visible, |col| {
                        col.child(
                            mono_toggle_button(
                                SharedString::from(format!(
                                    "{id_prefix}-voice-dock-share-audio-btn"
                                )),
                                share_audio_toggle_label(local_screenshare_audio_active),
                                local_screenshare_audio_active,
                            )
                            .w_full()
                            .on_click(cx.listener(|this, _, _, _| {
                                this.toggle_local_screenshare_audio();
                            })),
                        )
                    }),
            )
        })
        .child(
            div()
                .h(px(spacing::USER_BAR_HEIGHT))
                .px(px(spacing::SPACE_2))
                .bg(mono_rgb(palette::BG_VOID))
                .border_t_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_1))
                .child(
                    div()
                        .id(SharedString::from(format!("{id_prefix}-user-profile-btn")))
                        .min_w_0()
                        .flex_1()
                        .px(px(spacing::SPACE_1))
                        .py(px(spacing::SPACE_MICRO))
                        .border_1()
                        .border_color(mono_rgb(if profile_popover_open {
                            palette::BORDER_STRONG
                        } else {
                            palette::BG_VOID
                        }))
                        .when(profile_popover_open, |el| {
                            el.bg(mono_rgb(palette::BG_HOVER))
                        })
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .when(profile_mxid.is_some(), |el| {
                            el.cursor_pointer()
                                .hover(|s| {
                                    s.bg(mono_rgb(palette::BG_HOVER))
                                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                })
                                .on_click(cx.listener(|this, ev: &ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    let pos = ev.position();
                                    this.toggle_profile_popover(
                                        f32::from(pos.x),
                                        f32::from(pos.y),
                                        cx,
                                    );
                                }))
                        })
                        .child(own_avatar_el)
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .gap(px(1.0))
                                .child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .truncate()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .line_height(px(typography::LINE_HEIGHT_COMPACT))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                        .child(SharedString::from(handle_str)),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex()
                                        .items_center()
                                        .gap(px(5.0))
                                        .child(render_status_square(own_status, 7.0))
                                        .child(
                                            div()
                                                .min_w_0()
                                                .flex_1()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .truncate()
                                                .font_family(typography::FONT_TABULAR_MONO)
                                                .text_size(px(typography::TEXT_2XS))
                                                .line_height(px(12.0))
                                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                                .child(own_status.label()),
                                        ),
                                ),
                        ),
                )
                .when(vis.show_sidebar_mic_deafen, |row| {
                    row.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(spacing::SPACE_1))
                            .flex_shrink_0()
                            .child(if mic_force_muted {
                                div()
                                    .id(SharedString::from(format!("{id_prefix}-mic-btn")))
                                    .cursor_not_allowed()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .px(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_1))
                                    .bg(semantic_rgb(semantic::DANGER_BG))
                                    .border_1()
                                    .border_color(semantic_rgb(semantic::DANGER_BORDER))
                                    .text_color(semantic_rgb(semantic::DANGER_FG))
                                    .opacity(0.85)
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .line_height(px(typography::LINE_HEIGHT_COMPACT))
                                    .font_weight(FontWeight::BOLD)
                                    .whitespace_nowrap()
                                    .child(mic_label)
                                    .into_any_element()
                            } else {
                                semantic_danger_toggle_button(
                                    SharedString::from(format!("{id_prefix}-mic-btn")),
                                    mic_label,
                                    mic_muted,
                                )
                                .on_click(cx.listener(move |this, _, _, _| {
                                    this.dispatch_rtc(RtcViewCommand::SetMicMuted(!mic_muted));
                                }))
                                .into_any_element()
                            })
                            .child(
                                semantic_danger_toggle_button(
                                    SharedString::from(format!("{id_prefix}-deaf-btn")),
                                    deaf_label,
                                    deafened,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, _| {
                                        this.dispatch_rtc(RtcViewCommand::SetDeafened(!deafened));
                                    },
                                )),
                            ),
                    )
                }),
        )
        .into_any_element()
}

/// Renders the sharp `0px` monochrome `:shortcode:` inline autocomplete popup above a composer.
pub fn render_shortcode_autocomplete_popup(
    shell: &mut RatrixShell,
    target: PickerTarget,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    let (_trigger, candidates) = shell.active_autocomplete_candidates(target, cx)?;
    let selected_idx = match target {
        PickerTarget::Main => shell.main_autocomplete.selected_idx,
        PickerTarget::Thread => shell.thread_autocomplete.selected_idx,
    }
    .min(candidates.len().saturating_sub(1));

    let scope = match target {
        PickerTarget::Main => "mn",
        PickerTarget::Thread => "th",
    };

    let mut rows = Vec::with_capacity(candidates.len());
    for (idx, cand) in candidates.into_iter().enumerate() {
        let is_selected = idx == selected_idx;
        let thumb = render_mxc_image_box(
            shell,
            SharedString::from(format!("ac-{scope}-{idx}")),
            &cand.mxc_uri,
            &cand.shortcode,
            20.0,
            20.0,
            false,
        );
        let (bg, fg, meta_fg) = if is_selected {
            (palette::PURE_WHITE, palette::INVERT_FG, palette::INVERT_FG)
        } else {
            (palette::BG_BASE, palette::TEXT_PRIMARY, palette::TEXT_MUTED)
        };

        rows.push(
            div()
                .id(SharedString::from(format!("ac-row-{scope}-{idx}")))
                .cursor_pointer()
                .px(px(spacing::SPACE_2))
                .py(px(spacing::SPACE_1))
                .bg(mono_rgb(bg))
                .text_color(mono_rgb(fg))
                .when(!is_selected, |el| {
                    el.hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                })
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.accept_autocomplete_candidate(target, idx, window, cx);
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(thumb)
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .child(SharedString::from(format!(":{}:", cand.shortcode))),
                        ),
                )
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(meta_fg))
                        .child(SharedString::from(format!(
                            "{} · {}",
                            cand.origin_tag, cand.pack_name
                        ))),
                )
                .into_any_element(),
        );
    }

    Some(
        div()
            .id(SharedString::from(format!("ac-popup-{scope}")))
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .bg(mono_rgb(palette::BG_ELEVATED))
            .border_2()
            .border_color(mono_rgb(palette::BORDER_BRIGHT))
            .shadow(tactile_hard_shadow(palette::BORDER_STRONG))
            .p(px(spacing::SPACE_1))
            .flex()
            .flex_col()
            .gap(px(spacing::SPACE_MICRO))
            .children(rows)
            .child(
                div()
                    .pt(px(spacing::SPACE_1))
                    .px(px(spacing::SPACE_1))
                    .border_t_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child("↑↓ Select · Tab/Enter Insert · Esc Dismiss"),
            )
            .into_any_element(),
    )
}

/// Renders the sharp `0px` monochrome `@mention` inline autocomplete popup above the main or thread composer.
pub fn render_mention_autocomplete_popup(
    shell: &RatrixShell,
    target: PickerTarget,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    let (_trigger, candidates) = shell.active_mention_autocomplete_candidates(target, cx)?;
    let scope = match target {
        PickerTarget::Main => "mn",
        PickerTarget::Thread => "th",
    };
    let selected_idx = match target {
        PickerTarget::Main => shell.main_mention_autocomplete.selected_idx,
        PickerTarget::Thread => shell.thread_mention_autocomplete.selected_idx,
    }
    .min(candidates.len().saturating_sub(1));

    let mut rows = Vec::with_capacity(candidates.len());
    for (idx, cand) in candidates.into_iter().enumerate() {
        let is_selected = idx == selected_idx;
        let (bg, fg, meta_fg, badge_bg, badge_fg, badge_border) = if is_selected {
            (
                palette::PURE_WHITE,
                palette::INVERT_FG,
                palette::INVERT_FG,
                palette::INVERT_FG,
                palette::PURE_WHITE,
                palette::INVERT_FG,
            )
        } else {
            (
                palette::BG_BASE,
                palette::TEXT_PRIMARY,
                palette::TEXT_MUTED,
                palette::BG_ELEVATED,
                palette::PURE_WHITE,
                palette::BORDER_STRONG,
            )
        };
        let initials = if cand.is_room_mention() {
            "@".to_owned()
        } else {
            derive_monogram_initials(&cand.display_name)
        };

        rows.push(
            div()
                .id(SharedString::from(format!("mention-ac-{scope}-row-{idx}")))
                .cursor_pointer()
                .px(px(spacing::SPACE_2))
                .py(px(spacing::SPACE_1))
                .bg(mono_rgb(bg))
                .text_color(mono_rgb(fg))
                .when(!is_selected, |el| {
                    el.hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                })
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.accept_mention_autocomplete_candidate(target, idx, window, cx);
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .min_w_0()
                        .child(
                            div()
                                .w(px(20.0))
                                .h(px(20.0))
                                .flex_shrink_0()
                                .bg(mono_rgb(badge_bg))
                                .border_1()
                                .border_color(mono_rgb(badge_border))
                                .flex()
                                .items_center()
                                .justify_center()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(badge_fg))
                                .child(SharedString::from(initials)),
                        )
                        .child(
                            div()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .child(SharedString::from(cand.display_name)),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(meta_fg))
                        .child(SharedString::from(cand.user_id)),
                )
                .into_any_element(),
        );
    }

    Some(
        div()
            .id("mention-ac-popup-mn")
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .bg(mono_rgb(palette::BG_ELEVATED))
            .border_2()
            .border_color(mono_rgb(palette::BORDER_BRIGHT))
            .shadow(tactile_hard_shadow(palette::BORDER_STRONG))
            .p(px(spacing::SPACE_1))
            .flex()
            .flex_col()
            .gap(px(spacing::SPACE_MICRO))
            .children(rows)
            .child(
                div()
                    .pt(px(spacing::SPACE_1))
                    .px(px(spacing::SPACE_1))
                    .border_t_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child("↑↓ Select · Tab/Enter Mention · Esc Dismiss"),
            )
            .into_any_element(),
    )
}
