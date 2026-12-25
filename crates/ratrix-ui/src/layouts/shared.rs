//! Shared monochrome room header, virtualized unboxed message feed, and interactive composer.

use std::{
    collections::{BTreeMap, HashMap},
    time::Instant,
};

use gpui::{
    div, img, list, prelude::*, px, AnyElement, ClickEvent, Context, CursorStyle, ExternalPaths,
    FontWeight, ImageSource, MouseButton, MouseDownEvent, ObjectFit, SharedString, Window,
};
use ratrix_core::{
    format_typing_summary, state::REMOTE_TYPING_EXPIRY_TTL, AppState, CoreCommand, DeliveryState,
    DmPeerStatus, LayoutMode, LightboxMediaSource, PendingInvite, RecoveryState, RoomItem,
    RoomKind, RoomNotificationMode, TimelineEventItem, TimelinePayload,
};
use ratrix_theme::{borders, palette, semantic, spacing, typography};

use crate::{
    composer_state::{
        format_attachment_size, format_image_dimensions, format_voice_note_timer,
        is_composer_send_blocked, ActiveVoiceNoteRecording, VOICE_NOTE_MAX_DURATION_MS,
    },
    desktop_bridge::StagedAttachment,
    inline_content::render_markdown_message,
    media_assets::{
        build_matrix_permalink, extract_copyable_message_text, format_media_duration_ms,
        is_audio_attachment, MediaAssetView,
    },
    modals::space_settings_modal::{can_quick_create_channel, SpaceSettingsTab},
    rtc_bridge::{RtcViewCommand, UiCallConnectionState, UiVideoCodec},
    shell::{private_asset_key, AttachmentDownloadStatus, RatrixShell},
    style::{
        call_connection_semantic_hue, classify_call_quality, modal_scrim_bg, mono_avatar_tile,
        mono_call_e2ee_badge, mono_composer_action, mono_cta_button, mono_disabled_button,
        mono_ghost_button, mono_inline_action, mono_rgb, mono_secondary_header_toggle,
        mono_section_overline, mono_toggle_button, semantic_danger_button,
        semantic_danger_toggle_button, semantic_rgb, tactile_hard_shadow,
    },
    timeline_state::{
        can_retry_decryption_for_message, classify_row_date_divider_in_slice,
        classify_row_grouping_with_divider, derive_monogram_initials, format_byte_size,
        format_read_receipts_summary, short_hhmm, should_show_unread_divider_before,
        TimelineRowGrouping,
    },
    views::{
        account_settings::format_room_notification_mode_short,
        call_stage::{
            clamp_context_menu_position, render_call_stage, render_compact_audio_call_bar,
            resolve_call_stage_presentation, share_audio_toggle_label, CallStageOverride,
            CallStagePresentation,
        },
        emoji_picker::{filter_standard_emojis, render_emoji_picker_popover, PickerTarget},
        encoder_rack::EncoderRackTab,
        members_panel::{render_members_panel, MEMBERS_PANEL_WIDTH},
        search_and_pins::{can_toggle_pin_for_message, render_search_panel, SEARCH_PANEL_WIDTH},
        soundboard_panel::render_soundboard_panel,
        thread_drawer::render_thread_drawer,
    },
};

#[inline]
fn is_raw_matrix_room_id(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.starts_with('!') && trimmed.contains(':')
}

/// Resolves the human-readable room display name for the Call Stage, collapsed voice banner,
/// and bottom-left mini call bar without ever leaking raw `!roomid:server` Matrix IDs.
///
/// Voice channels and Direct Messages omit `#` prefixes (e.g. `lobby`), while standard text
/// channels keep `#channel`. Unresolved or raw IDs fall back to `"voice"`.
pub fn resolve_call_room_display_name(state: &AppState, call_room_id: Option<&str>) -> String {
    let target_room = call_room_id
        .and_then(|id| state.rooms.iter().find(|r| r.id == id))
        .or_else(|| {
            call_room_id
                .is_none()
                .then(|| state.active_room())
                .flatten()
        });

    let Some(room) = target_room else {
        return "voice".to_owned();
    };

    let trimmed = room.name.trim();
    if trimmed.is_empty() || is_raw_matrix_room_id(trimmed) {
        return "voice".to_owned();
    }

    if room.kind == RoomKind::Voice || room.is_direct {
        trimmed.trim_start_matches('#').to_owned()
    } else {
        format!("#{}", trimmed.trim_start_matches('#'))
    }
}

pub const DEFAULT_STAGE_SPLIT_RATIO: f32 = 0.50;
pub const MIN_STAGE_SPLIT_RATIO: f32 = 0.25;
pub const MAX_STAGE_SPLIT_RATIO: f32 = 0.85;
pub const DEFAULT_LAYOUT_B_DRAWER_WIDTH_PX: f32 = spacing::CHAT_DRAWER_WIDTH;
pub const MIN_LAYOUT_B_DRAWER_WIDTH_PX: f32 = 240.0;
pub const MAX_LAYOUT_B_DRAWER_WIDTH_PX: f32 = 560.0;
pub const RESIZE_SPLITTER_THICKNESS_PX: f32 = 4.0;
/// Left + right frame chrome (`padding: SPACE_MICRO` + `border: 1px` on each side) around ready
/// inline image previews and bordered stickers.
pub const MEDIA_FRAME_CHROME_PX: f32 = 2.0 * (spacing::SPACE_MICRO + 1.0);
/// Horizontal gap between a rendered media box and its anchored hover action bar.
pub const MEDIA_HOVER_BAR_GAP_PX: f32 = spacing::SPACE_2;
/// Right inset reserved inside `content_col` when falling back to right-alignment.
pub const MEDIA_HOVER_BAR_RIGHT_PAD_PX: f32 = spacing::SPACE_2;

/// Positioning decision for the hover action bar on image-attachment and sticker rows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MediaHoverBarAnchor {
    /// Anchor the bar's left edge relative to `content_col`'s left edge (`>= 0.0`, so it can
    /// never overflow left across the avatar gutter).
    LeftAligned { left_px: f32 },
    /// Fall back to right-aligning inside `content_col` (`right: SPACE_2`) so buttons never clip
    /// off-screen in compact/narrow drawers or alongside ultra-wide images.
    RightInsideContent { right_px: f32 },
}

/// Conservatively estimates the rendered pixel width of a timeline hover action bar from its
/// visible button labels (each `mono_inline_action` has `6px` horizontal padding and `TEXT_2XS`
/// tabular monospace text).
pub fn estimate_action_bar_width_px(labels: &[&str]) -> f32 {
    let mut total = 2.0; // 1px border on left & right of action bar container
    for label in labels {
        total += 12.0 + (label.chars().count() as f32) * 6.5;
    }
    total
}

/// Estimates the horizontal pixel width available to `content_col` inside a timeline row.
pub fn estimate_timeline_content_width_px(
    viewport_width_px: f32,
    layout: LayoutMode,
    compact_drawer_mode: bool,
    in_thread_drawer: bool,
    layout_b_drawer_width_px: f32,
    right_panel_width_px: f32,
) -> f32 {
    let row_chrome =
        2.0 * spacing::SPACE_3 + 2.0 * spacing::SPACE_2 + spacing::TIMESTAMP_GUTTER_WIDTH;
    if in_thread_drawer {
        let container = if compact_drawer_mode {
            clamp_layout_b_drawer_width(layout_b_drawer_width_px)
        } else {
            spacing::THREAD_DRAWER_WIDTH
        };
        return (container - row_chrome).max(0.0);
    }
    if compact_drawer_mode {
        return (clamp_layout_b_drawer_width(layout_b_drawer_width_px) - row_chrome).max(0.0);
    }
    let vp_w = if viewport_width_px.is_finite() {
        viewport_width_px.max(0.0)
    } else {
        0.0
    };
    let left_sidebar = match layout {
        LayoutMode::LayoutA => spacing::SPACE_RAIL_WIDTH + spacing::ROOM_TREE_WIDTH,
        LayoutMode::LayoutB => spacing::COMPACT_RAIL_WIDTH,
        LayoutMode::LayoutC => 0.0,
    };
    let right_sidebar = if right_panel_width_px.is_finite() {
        right_panel_width_px.max(0.0)
    } else {
        0.0
    };
    (vp_w - left_sidebar - right_sidebar - row_chrome).max(0.0)
}

/// Computes the hover action bar anchor for an image-attachment or sticker row relative to
/// `content_col` (whose left edge is immediately right of the avatar gutter).
///
/// - Standard images, narrow portraits (`64×48`), and stickers (`160×128`): anchors immediately
///   to the right of the rendered media footprint (`media_width_px + SPACE_2`), guaranteeing
///   `left_px >= 0.0` (never crossing into the avatar gutter) and never drifting out to the edge
///   of the row because of long filename/metadata lines below the image.
/// - Compact drawers (`compact_width == true`) or ultra-wide images / narrow panes where placing
///   beside the media would overflow the right edge: falls back cleanly to
///   `RightInsideContent { right_px: SPACE_2 }`.
pub fn compute_media_hover_bar_anchor(
    media_width_px: f32,
    action_bar_width_px: f32,
    available_content_width_px: f32,
    compact_width: bool,
) -> MediaHoverBarAnchor {
    if compact_width
        || !media_width_px.is_finite()
        || !action_bar_width_px.is_finite()
        || !available_content_width_px.is_finite()
        || available_content_width_px <= 0.0
    {
        return MediaHoverBarAnchor::RightInsideContent {
            right_px: MEDIA_HOVER_BAR_RIGHT_PAD_PX,
        };
    }
    let beside_left = (media_width_px.max(0.0) + MEDIA_HOVER_BAR_GAP_PX).max(0.0);
    let max_right = (available_content_width_px - MEDIA_HOVER_BAR_RIGHT_PAD_PX).max(0.0);
    if beside_left + action_bar_width_px.max(0.0) <= max_right {
        MediaHoverBarAnchor::LeftAligned {
            left_px: beside_left,
        }
    } else {
        MediaHoverBarAnchor::RightInsideContent {
            right_px: MEDIA_HOVER_BAR_RIGHT_PAD_PX,
        }
    }
}

#[inline]
pub fn clamp_stage_split_ratio(ratio: f32) -> f32 {
    if !ratio.is_finite() {
        DEFAULT_STAGE_SPLIT_RATIO
    } else {
        ratio.clamp(MIN_STAGE_SPLIT_RATIO, MAX_STAGE_SPLIT_RATIO)
    }
}

#[inline]
pub fn compute_dragged_stage_split_ratio(
    start_ratio: f32,
    start_y_px: f32,
    current_y_px: f32,
    container_height_px: f32,
) -> f32 {
    let base = clamp_stage_split_ratio(start_ratio);
    if !start_y_px.is_finite()
        || !current_y_px.is_finite()
        || !container_height_px.is_finite()
        || container_height_px <= 1.0
    {
        return base;
    }
    let delta_ratio = (current_y_px - start_y_px) / container_height_px;
    clamp_stage_split_ratio(base + delta_ratio)
}

#[inline]
pub fn clamp_layout_b_drawer_width(width_px: f32) -> f32 {
    if !width_px.is_finite() {
        DEFAULT_LAYOUT_B_DRAWER_WIDTH_PX
    } else {
        width_px.clamp(MIN_LAYOUT_B_DRAWER_WIDTH_PX, MAX_LAYOUT_B_DRAWER_WIDTH_PX)
    }
}

#[inline]
pub fn compute_dragged_layout_b_drawer_width(
    start_width_px: f32,
    start_x_px: f32,
    current_x_px: f32,
) -> f32 {
    let base = clamp_layout_b_drawer_width(start_width_px);
    if !start_x_px.is_finite() || !current_x_px.is_finite() {
        return base;
    }
    // Right-hand drawer widens when dragging the left splitter edge leftward (`current_x < start_x`).
    clamp_layout_b_drawer_width(base + (start_x_px - current_x_px))
}

#[inline]
pub fn format_live_call_badge(active_count: usize) -> Option<String> {
    (active_count > 0).then(|| format!("[LIVE · {active_count}]"))
}

#[inline]
pub fn format_room_header_call_cta(viewing_call_room: bool, active_call_count: usize) -> String {
    if !viewing_call_room && active_call_count > 0 {
        format!("[JOIN CALL ({active_call_count})]")
    } else {
        "Call".to_owned()
    }
}

/// Visual label and interactivity state for a room `Join Call` button.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinCallButtonState {
    pub label: String,
    pub enabled: bool,
}

/// Returns `true` only when no call is currently active and `target_room_id` is non-empty.
#[inline]
pub fn can_join_call_in_room(call_active: bool, target_room_id: &str) -> bool {
    !call_active && !target_room_id.trim().is_empty()
}

/// Resolves the room-header `Join Call` / `In Call` button state.
///
/// While Ratrix is already in a call (connecting or connected to any room), the button is
/// disabled in both the active call room (`"In Call"`) and all other rooms (`"Join Call"`).
pub fn resolve_room_header_call_button_state(
    call_active: bool,
    active_call_room_id: Option<&str>,
    target_room_id: &str,
    active_call_count: usize,
) -> JoinCallButtonState {
    if call_active {
        let in_this_room =
            !target_room_id.trim().is_empty() && active_call_room_id == Some(target_room_id);
        return JoinCallButtonState {
            label: if in_this_room {
                "In Call".to_owned()
            } else {
                "Join Call".to_owned()
            },
            enabled: false,
        };
    }
    if target_room_id.trim().is_empty() {
        return JoinCallButtonState {
            label: "Join Call".to_owned(),
            enabled: false,
        };
    }
    let label = if active_call_count > 0 {
        format!("[JOIN CALL ({active_call_count})]")
    } else {
        "Join Call".to_owned()
    };
    JoinCallButtonState {
        label,
        enabled: true,
    }
}

/// Pure single-source control visibility matrix across Layouts A, B, and C.
///
/// Guarantees zero simultaneous duplicate `Mic`, `Deafen`, `Screenshare`, or `Leave`/`Disconnect`
/// controls across layouts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallUiVisibility {
    pub call_stage_visible: bool,
    pub call_stage_presentation: CallStagePresentation,
    pub show_stage_primary_controls: bool,
    pub show_mini_call_bar: bool,
    pub show_sidebar_mic_deafen: bool,
    pub show_top_voice_banner: bool,
    pub show_top_banner_disconnect: bool,
}

impl CallUiVisibility {
    #[allow(clippy::too_many_arguments)]
    pub fn compute_with_media(
        layout: LayoutMode,
        call_active: bool,
        stage_override: CallStageOverride,
        has_active_video: bool,
        active_room_id: &str,
        call_room_id: Option<&str>,
        is_voice_room: bool,
    ) -> Self {
        let viewing_call_room = call_active && call_room_id == Some(active_room_id);
        let call_stage_presentation = resolve_call_stage_presentation(
            layout,
            call_active,
            viewing_call_room,
            has_active_video,
            stage_override,
        );
        let call_stage_visible = matches!(
            call_stage_presentation,
            CallStagePresentation::ExpandedVideoStage
        );

        match layout {
            LayoutMode::LayoutB => Self {
                call_stage_visible,
                call_stage_presentation,
                show_stage_primary_controls: call_stage_visible,
                show_mini_call_bar: false,
                show_sidebar_mic_deafen: !call_stage_visible,
                show_top_voice_banner: false,
                show_top_banner_disconnect: false,
            },
            LayoutMode::LayoutA => Self {
                call_stage_visible,
                call_stage_presentation,
                show_stage_primary_controls: false,
                show_mini_call_bar: call_active,
                show_sidebar_mic_deafen: true,
                show_top_voice_banner: false,
                show_top_banner_disconnect: false,
            },
            LayoutMode::LayoutC => Self {
                call_stage_visible,
                call_stage_presentation,
                show_stage_primary_controls: call_stage_visible,
                show_mini_call_bar: false,
                show_sidebar_mic_deafen: false,
                show_top_voice_banner: !call_stage_visible && (is_voice_room || call_active),
                show_top_banner_disconnect: call_active && !call_stage_visible,
            },
        }
    }

    pub fn compute(
        layout: LayoutMode,
        call_active: bool,
        stage_override: CallStageOverride,
        active_room_id: &str,
        call_room_id: Option<&str>,
        is_voice_room: bool,
    ) -> Self {
        Self::compute_with_media(
            layout,
            call_active,
            stage_override,
            false,
            active_room_id,
            call_room_id,
            is_voice_room,
        )
    }

    #[cfg(test)]
    #[inline]
    pub const fn mic_control_count(self) -> usize {
        ((self.call_stage_visible && self.show_stage_primary_controls) as usize)
            + (self.show_sidebar_mic_deafen as usize)
    }

    #[cfg(test)]
    #[inline]
    pub const fn deafen_control_count(self) -> usize {
        ((self.call_stage_visible && self.show_stage_primary_controls) as usize)
            + (self.show_sidebar_mic_deafen as usize)
    }

    #[cfg(test)]
    #[inline]
    pub const fn screenshare_control_count(self, call_active: bool) -> usize {
        if !call_active {
            return 0;
        }
        ((self.call_stage_visible && self.show_stage_primary_controls) as usize)
            + (self.show_mini_call_bar as usize)
    }

    #[cfg(test)]
    #[inline]
    pub const fn screenshare_audio_control_count(
        self,
        call_active: bool,
        is_sharing: bool,
    ) -> usize {
        if !call_active || !is_sharing {
            return 0;
        }
        (self.call_stage_visible as usize)
            + ((self.show_mini_call_bar && !self.call_stage_visible) as usize)
            + ((self.show_top_voice_banner && !self.call_stage_visible) as usize)
    }

    #[cfg(test)]
    #[inline]
    pub const fn leave_control_count(self, call_active: bool) -> usize {
        if !call_active {
            return 0;
        }
        ((self.call_stage_visible && self.show_stage_primary_controls) as usize)
            + (self.show_mini_call_bar as usize)
            + (self.show_top_banner_disconnect as usize)
    }
}

#[inline]
fn docked_voice_status_label(state: &UiCallConnectionState) -> &'static str {
    match state {
        UiCallConnectionState::Idle => "IDLE",
        UiCallConnectionState::DiscoveringFocus | UiCallConnectionState::Joining => "CONNECTING...",
        UiCallConnectionState::Connected => "VOICE CONNECTED",
        UiCallConnectionState::Reconnecting => "RECONNECTING...",
        UiCallConnectionState::Failed(_) => "VOICE FAILED",
    }
}

/// Formats a room label with `# ` for non-DM text channels, `◈ ` for voice rooms,
/// and no `# ` prefix for Direct Messages.
pub(crate) fn format_room_label(room: &RoomItem) -> String {
    if room.is_direct {
        match room.kind {
            RoomKind::Text => room.name.clone(),
            RoomKind::Voice => format!("◈ {}", room.name),
        }
    } else {
        match room.kind {
            RoomKind::Text => format!("# {}", room.name),
            RoomKind::Voice => format!("◈ {}", room.name),
        }
    }
}

/// Formats a subtle single-line notice for outbound 1:1 DMs whose peer has not joined.
pub fn format_dm_peer_status_notice(
    is_direct: bool,
    peer_label: &str,
    status: Option<DmPeerStatus>,
) -> Option<String> {
    if !is_direct {
        return None;
    }
    match status {
        Some(DmPeerStatus::Invited) => {
            Some(format!("Waiting for {peer_label} to accept your invite..."))
        }
        Some(DmPeerStatus::Left) => Some(format!("{peer_label} has left this direct message.")),
        Some(DmPeerStatus::Joined) | None => None,
    }
}

/// Counts pending direct-message invitations (`invite.is_direct`).
#[inline]
pub fn count_direct_pending_invites(pending_invites: &[PendingInvite]) -> usize {
    pending_invites.iter().filter(|inv| inv.is_direct).count()
}

/// Deduplicates 1:1 DM rooms sharing the same `dm_peer_mxid`, preserving non-DM rooms in order.
///
/// Preference order per peer MXID:
/// 1. Joined (`!is_invited`) over invited (`is_invited`).
/// 2. Peer membership: `Joined` > `Invited` > unknown (`None`) > `Left`.
/// 3. Higher `unread_count`.
/// 4. Deterministic `room.id` descending (so newer/higher-ID duplicates stay stable across renders).
pub fn dedupe_dm_rooms_by_peer<'a>(
    rooms: impl IntoIterator<Item = &'a RoomItem>,
    dm_peer_statuses: &BTreeMap<String, DmPeerStatus>,
) -> Vec<&'a RoomItem> {
    let rank = |room: &'a RoomItem| -> (u8, u8, u32, &'a str) {
        let joined_rank = u8::from(!room.is_invited);
        let peer_rank = match dm_peer_statuses.get(&room.id).copied() {
            Some(DmPeerStatus::Joined) => 3,
            Some(DmPeerStatus::Invited) => 2,
            None => 1,
            Some(DmPeerStatus::Left) => 0,
        };
        (joined_rank, peer_rank, room.unread_count, room.id.as_str())
    };

    let mut out: Vec<&'a RoomItem> = Vec::new();
    let mut best_index_by_peer: HashMap<&'a str, usize> = HashMap::new();

    for room in rooms {
        if room.is_direct {
            if let Some(peer) = room.dm_peer_mxid.as_deref() {
                let peer_key = peer.trim();
                if !peer_key.is_empty() {
                    if let Some(&idx) = best_index_by_peer.get(peer_key) {
                        if rank(room) > rank(out[idx]) {
                            out[idx] = room;
                        }
                        continue;
                    }
                    best_index_by_peer.insert(peer_key, out.len());
                }
            }
        }
        out.push(room);
    }

    out
}

/// Returns `true` when the `PENDING INVITES` section/strip should be displayed.
#[inline]
pub const fn should_show_pending_invites(pending_invites: &[PendingInvite]) -> bool {
    !pending_invites.is_empty()
}

pub(crate) fn render_sidebar_quick_switcher_trigger(
    id: &'static str,
    is_open: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let (bg, fg, hint_fg, border) = if is_open {
        (
            palette::PURE_WHITE,
            palette::INVERT_FG,
            palette::INVERT_FG,
            palette::BORDER_BRIGHT,
        )
    } else {
        (
            palette::BG_BASE,
            palette::TEXT_SECONDARY,
            palette::TEXT_MUTED,
            palette::BORDER_SUBTLE,
        )
    };

    div()
        .flex_shrink_0()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .border_b_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .child(
            div()
                .id(id)
                .cursor_pointer()
                .w_full()
                .px(px(spacing::SPACE_2))
                .py(px(spacing::SPACE_1))
                .bg(mono_rgb(bg))
                .text_color(mono_rgb(fg))
                .border_1()
                .border_color(mono_rgb(border))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .when(!is_open, |el| {
                    el.hover(|s| {
                        s.bg(mono_rgb(palette::BG_HOVER))
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .border_color(mono_rgb(palette::BORDER_STRONG))
                    })
                })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_quick_jump(window, cx);
                }))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .child("> JUMP"),
                )
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(hint_fg))
                        .child("[CTRL+K]"),
                ),
        )
        .into_any_element()
}

pub(crate) fn render_sidebar_section(
    header: &'static str,
    trailing_action: Option<AnyElement>,
    rows: Vec<AnyElement>,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_MICRO))
        .child(
            div()
                .px(px(spacing::SPACE_3))
                .pb(px(spacing::SPACE_1))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(mono_section_overline(header))
                .children(trailing_action),
        )
        .children(rows)
        .into_any_element()
}

pub(crate) fn render_pending_invite_row(
    invite: &PendingInvite,
    id_prefix: &'static str,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let room_id_accept = invite.room_id.clone();
    let room_id_decline = invite.room_id.clone();
    let kind_tag = invite.kind_tag();
    let inviter_label = invite.inviter_label();

    div()
        .id(SharedString::from(format!(
            "{id_prefix}-pending-inv-{}",
            invite.room_id
        )))
        .mx(px(spacing::SPACE_2))
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(palette::BG_BASE))
        .border_l_2()
        .border_color(mono_rgb(if invite.is_direct {
            palette::BORDER_BRIGHT
        } else {
            palette::BORDER_STRONG
        }))
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_1))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .min_w_0()
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child(kind_tag),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(SharedString::from(invite.name.clone())),
                ),
        )
        .when_some(inviter_label, |col, inviter| {
            col.child(
                div()
                    .truncate()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child(SharedString::from(format!("from {inviter}"))),
            )
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .child(
                    mono_cta_button(
                        SharedString::from(format!(
                            "{id_prefix}-pending-accept-{}",
                            invite.room_id
                        )),
                        "[ACCEPT]",
                        true,
                    )
                    .px(px(6.0))
                    .py(px(2.0))
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.dispatch(CoreCommand::AcceptInvite {
                            room_id: room_id_accept.clone(),
                        });
                    })),
                )
                .child(
                    mono_ghost_button(
                        SharedString::from(format!(
                            "{id_prefix}-pending-decline-{}",
                            invite.room_id
                        )),
                        "[DECLINE]",
                    )
                    .px(px(6.0))
                    .py(px(2.0))
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.dispatch(CoreCommand::DeclineInvite {
                            room_id: room_id_decline.clone(),
                        });
                    })),
                ),
        )
        .into_any_element()
}

pub(crate) fn render_pending_invites_section(
    pending_invites: &[PendingInvite],
    id_prefix: &'static str,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    if !should_show_pending_invites(pending_invites) {
        return None;
    }
    let rows: Vec<AnyElement> = pending_invites
        .iter()
        .map(|invite| render_pending_invite_row(invite, id_prefix, cx))
        .collect();
    let count_badge = div()
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_2XS))
        .font_weight(FontWeight::BOLD)
        .text_color(mono_rgb(palette::PURE_WHITE))
        .child(SharedString::from(format!("[{}]", pending_invites.len())))
        .into_any_element();
    Some(render_sidebar_section(
        "PENDING INVITES",
        Some(count_badge),
        rows,
    ))
}

/// Returns `true` when inline `[RETRY]` / `[DISMISS]` actions should be offered for a message.
pub const fn show_failed_message_actions(delivery: &DeliveryState) -> bool {
    matches!(delivery, DeliveryState::Failed { .. })
}

fn render_composer_error_banner(err_msg: String, cx: &mut Context<RatrixShell>) -> AnyElement {
    div()
        .w_full()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .bg(semantic_rgb(semantic::DANGER_BG))
        .border_b_1()
        .border_color(semantic_rgb(semantic::DANGER_BORDER))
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
                        .flex_shrink_0()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(semantic_rgb(semantic::DANGER_FG))
                        .child("[ERROR]"),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .child(SharedString::from(err_msg)),
                ),
        )
        .child(
            mono_inline_action("composer-dismiss-error-btn", "×")
                .flex_shrink_0()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.dismiss_composer_error(cx);
                })),
        )
        .into_any_element()
}

fn render_staged_attachments_tray(
    room_id: &str,
    items: &[StagedAttachment],
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let room_id_clear = room_id.to_owned();
    let show_clear_all = items.len() >= 2;
    let cards: Vec<AnyElement> = items
        .iter()
        .map(|item| {
            let room_for_rm = room_id.to_owned();
            let id_for_rm = item.id.clone();
            let kind_badge = if item.is_image { "[IMG]" } else { "[FILE]" };
            let size_label = format_attachment_size(item.size_bytes);
            let meta_label = match format_image_dimensions(item.width, item.height) {
                Some(dims) => format!("{dims} · {size_label}"),
                None => size_label,
            };

            div()
                .id(SharedString::from(format!("staged-card-{}", item.id)))
                .px(px(spacing::SPACE_2))
                .py(px(spacing::SPACE_1))
                .bg(mono_rgb(palette::BG_BASE))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .max_w(px(280.0))
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(kind_badge),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .child(SharedString::from(item.filename.clone())),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(SharedString::from(meta_label)),
                        ),
                )
                .child(
                    mono_inline_action(
                        SharedString::from(format!("staged-remove-{}", item.id)),
                        "×",
                    )
                    .flex_shrink_0()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.remove_staged_attachment(&room_for_rm, &id_for_rm, cx);
                    })),
                )
                .into_any_element()
        })
        .collect();

    div()
        .w_full()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .bg(mono_rgb(palette::BG_ELEVATED))
        .border_b_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(spacing::SPACE_2))
        .children(cards)
        .when(show_clear_all, |tray| {
            tray.child(
                mono_ghost_button("composer-clear-staged-btn", "[CLEAR ALL]")
                    .px(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_MICRO))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.clear_staged_attachments(&room_id_clear, cx);
                    })),
            )
        })
        .into_any_element()
}

fn render_voice_note_recording_bar(
    recording: &ActiveVoiceNoteRecording,
    active_room_id: &str,
    compact_drawer_mode: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let timer_label = format_voice_note_timer(recording.elapsed_ms, VOICE_NOTE_MAX_DURATION_MS);
    let bars_to_render: usize = if compact_drawer_mode { 16 } else { 28 };
    let pad_count = bars_to_render.saturating_sub(recording.preview_bars.len());
    let mut bar_heights = vec![2.0_f32; pad_count];
    let start_idx = recording.preview_bars.len().saturating_sub(bars_to_render);
    for &lvl in &recording.preview_bars[start_idx..] {
        let clamped = if lvl.is_finite() {
            lvl.clamp(0.0, 1.0)
        } else {
            0.0
        };
        bar_heights.push(2.0 + clamped * 16.0);
    }

    let bars_el: Vec<AnyElement> = bar_heights
        .into_iter()
        .map(|h| {
            div()
                .w(px(2.0))
                .h(px(h))
                .flex_shrink_0()
                .bg(mono_rgb(palette::PURE_WHITE))
                .into_any_element()
        })
        .collect();

    let locked_other_room = recording.room_id != active_room_id;

    div()
        .w_full()
        .min_w_0()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .bg(mono_rgb(palette::BG_ELEVATED))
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
                        .px(px(spacing::SPACE_1))
                        .py(px(1.0))
                        .bg(mono_rgb(palette::PURE_WHITE))
                        .text_color(mono_rgb(palette::INVERT_FG))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .flex_shrink_0()
                        .child("[● REC]"),
                )
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .flex_shrink_0()
                        .child(SharedString::from(timer_label)),
                )
                .when(locked_other_room, |row| {
                    row.child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .truncate()
                            .child("(locked to origin room)"),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(2.0))
                        .h(px(20.0))
                        .overflow_hidden()
                        .children(bars_el),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .flex_shrink_0()
                .child(
                    mono_ghost_button("voice-rec-cancel-btn", "[CANCEL]")
                        .px(px(spacing::SPACE_2))
                        .py(px(spacing::SPACE_MICRO))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.cancel_voice_note_recording(cx);
                        })),
                )
                .child(
                    mono_cta_button(
                        "voice-rec-stop-send-btn",
                        if recording.stopping {
                            "[SENDING...]"
                        } else {
                            "[STOP & SEND]"
                        },
                        !recording.stopping,
                    )
                    .px(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_MICRO))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.stop_and_send_voice_note(cx);
                    })),
                ),
        )
        .into_any_element()
}

/// Renders the active room header, virtualized open unboxed message stream (with replies,
/// threads, reactions, and encrypted attachments), optional Thread Drawer, and composer bar.
pub fn render_room_chat_pane(
    shell: &mut RatrixShell,
    compact_drawer_mode: bool,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state();
    let active_room_id = state.active_room_id.clone();
    let focused_thread = state.active_thread_root_id.clone();
    let members_button_label = match state.room_members_for(&active_room_id) {
        Some(snap) => format!("Members ({})", snap.members.len()),
        None => "Members".to_owned(),
    };
    let pinned_count = state
        .room_pinned_for(&active_room_id)
        .map_or(0, |s| s.pinned_event_ids.len());
    let pinned_button_label = if pinned_count > 0 {
        format!("Pinned ({pinned_count})")
    } else {
        "Pinned".to_owned()
    };

    if compact_drawer_mode && focused_thread.is_some() {
        return render_thread_drawer(shell, true, window, cx);
    }
    if compact_drawer_mode && shell.members_panel_open && !active_room_id.is_empty() {
        return render_members_panel(shell, true, window, cx);
    }
    if compact_drawer_mode && shell.search_panel_open && !active_room_id.is_empty() {
        return render_search_panel(shell, true, window, cx);
    }

    let (
        room_header_label,
        room_name,
        dm_peer_mxid,
        dm_peer_target_mxid,
        room_topic,
        is_direct,
        is_voice,
        is_invited,
        is_encrypted,
    ) = match state.active_room() {
        Some(room) => {
            let dm_target = if room.is_direct {
                room.dm_peer_mxid.clone()
            } else {
                None
            };
            let dm_mxid = dm_target.clone().filter(|mxid| mxid != &room.name);
            (
                format_room_label(room),
                room.name.clone(),
                dm_mxid,
                dm_target,
                room.topic.clone(),
                room.is_direct,
                room.kind == RoomKind::Voice,
                room.is_invited,
                room.is_encrypted,
            )
        }
        None => (
            "# unselected".to_owned(),
            "unselected".to_owned(),
            None,
            None,
            String::new(),
            false,
            false,
            false,
            true,
        ),
    };

    let dm_peer_status = (!active_room_id.is_empty())
        .then(|| state.dm_peer_status(&active_room_id))
        .flatten();
    let dm_peer_label = if room_name.trim().is_empty() {
        dm_peer_target_mxid.as_deref().unwrap_or("peer")
    } else {
        room_name.trim()
    };
    let dm_peer_notice = if is_invited {
        None
    } else {
        format_dm_peer_status_notice(is_direct, dm_peer_label, dm_peer_status)
    };
    let composer_send_blocked = is_composer_send_blocked(is_invited, is_direct, dm_peer_status);

    let dm_avatar_url = if is_direct {
        dm_peer_target_mxid
            .as_deref()
            .and_then(|peer_mxid| {
                resolve_sender_avatar_url(state, &active_room_id, peer_mxid).map(str::to_owned)
            })
            .or_else(|| {
                state
                    .room_settings
                    .get(&active_room_id)
                    .and_then(|s| s.avatar_url.clone())
            })
    } else {
        None
    };

    let is_authenticated = state.auth.user_id().is_some();
    let own_user_id = state.auth.user_id().map(str::to_owned);
    let main_items_empty = state.main_timeline_for_active_room().is_empty();

    let (has_more_back, loading_back) = state
        .room_timeline(&active_room_id)
        .map(|tl| (tl.has_more_back, tl.loading_back))
        .unwrap_or((false, false));

    let reply_banner = state.active_reply_to_id.as_ref().map(|reply_id| {
        let found = state
            .room_timeline(&active_room_id)
            .and_then(|tl| tl.items.iter().find(|i| i.event_id == *reply_id));
        let target_sender = found
            .map(|i| i.display_sender())
            .unwrap_or_else(|| "event".to_owned());
        let snippet = found
            .map(|i| i.payload.short_snippet())
            .unwrap_or_else(|| reply_id.clone());
        (target_sender, snippet)
    });

    let right_panel_width_px = if compact_drawer_mode {
        0.0
    } else if focused_thread.is_some() {
        spacing::THREAD_DRAWER_WIDTH
    } else if shell.members_panel_open && !active_room_id.is_empty() {
        MEMBERS_PANEL_WIDTH
    } else if shell.search_panel_open && !active_room_id.is_empty() {
        SEARCH_PANEL_WIDTH
    } else {
        0.0
    };
    let shell_entity = cx.entity().downgrade();
    let main_list_element = list(shell.main_timeline_list.clone(), move |ix, window, cx| {
        let Some(shell_ent) = shell_entity.upgrade() else {
            return div().into_any_element();
        };
        let viewport_width_px = f32::from(window.viewport_size().width);
        shell_ent.update(cx, |shell, cx| {
            let items = shell.state().main_timeline_for_active_room();
            let Some(&item) = items.get(ix) else {
                return div().into_any_element();
            };
            let prev = ix.checked_sub(1).and_then(|p| items.get(p).copied());
            let date_divider = classify_row_date_divider_in_slice(&items, ix);
            let unread_after = shell
                .state()
                .room_read_state_for(&item.room_id)
                .and_then(|rs| rs.unread_divider_after_event_id.as_deref());
            let show_unread_divider =
                should_show_unread_divider_before(prev.map(|p| p.event_id.as_str()), unread_after);
            let grouping = classify_row_grouping_with_divider(
                ix,
                prev,
                item,
                false,
                ix > 0 && (date_divider.is_some() || show_unread_divider),
            );
            let available_content_width_px = estimate_timeline_content_width_px(
                viewport_width_px,
                shell.state().layout,
                compact_drawer_mode,
                false,
                shell.layout_b_drawer_width_px,
                right_panel_width_px,
            );
            let item_owned = item.clone();
            render_timeline_event_row_inner(
                shell,
                &item_owned,
                grouping,
                date_divider.as_deref(),
                show_unread_divider,
                own_user_id.as_deref(),
                false,
                compact_drawer_mode,
                available_content_width_px,
                cx,
            )
        })
    })
    .flex_1()
    .min_h_0()
    .w_full()
    .px(px(spacing::SPACE_3))
    .py(px(spacing::SPACE_2));

    let room_id_for_paginate = active_room_id.clone();
    let room_id_for_join = active_room_id.clone();
    let room_id_for_decline = active_room_id.clone();
    let room_id_for_attach = active_room_id.clone();
    let room_id_for_drop = active_room_id.clone();
    let composer_focused = shell.composer_input.read(cx).is_focused(window);
    let composer_text_empty = shell.composer_input.read(cx).text().trim().is_empty();
    let staged_items = shell.staged_attachments.for_room(&active_room_id).to_vec();
    let has_staged_attachments = !staged_items.is_empty();
    let can_send_composer = !composer_text_empty || has_staged_attachments;
    let active_voice_recording = shell.voice_note_recorder.active.clone();
    let composer_error = shell
        .composer_error_notice
        .clone()
        .or_else(|| shell.voice_note_recorder.error.clone());
    let has_composer_error = composer_error.is_some();
    let has_reply_banner = reply_banner.is_some();
    let main_picker_open = shell.emoji_picker.open_target == Some(PickerTarget::Main);

    let rtc_snapshot = shell.rtc_state().clone();
    let call_active = rtc_snapshot.connection.is_active();
    let active_call_member_count = if active_room_id.is_empty() {
        0
    } else {
        state.active_call_member_count(&active_room_id)
    };
    let stage_split_ratio = clamp_stage_split_ratio(shell.stage_split_ratio);
    let viewport_h_px = f32::from(window.viewport_size().height);
    let est_split_container_h = (viewport_h_px - 180.0).max(240.0);
    let call_vis = CallUiVisibility::compute_with_media(
        state.layout,
        call_active,
        shell.call_stage_override,
        shell.has_active_call_video(),
        &active_room_id,
        rtc_snapshot.active_room_id.as_deref(),
        is_voice,
    );
    let stage_presentation = if compact_drawer_mode || matches!(state.layout, LayoutMode::LayoutB) {
        CallStagePresentation::Hidden
    } else {
        call_vis.call_stage_presentation
    };
    let call_room_label = resolve_call_room_display_name(
        state,
        rtc_snapshot
            .active_room_id
            .as_deref()
            .filter(|_| call_active),
    );

    let typing_summary = if !active_room_id.is_empty() && !is_invited {
        format_typing_summary(state.active_typing_users_at(
            &active_room_id,
            Instant::now(),
            REMOTE_TYPING_EXPIRY_TTL,
        ))
    } else {
        None
    };
    let has_typing_strip = typing_summary.is_some();
    let main_autocomplete_popup = if !active_room_id.is_empty() && !main_picker_open {
        render_shortcode_autocomplete_popup(shell, PickerTarget::Main, cx)
            .or_else(|| render_mention_autocomplete_popup(shell, PickerTarget::Main, cx))
    } else {
        None
    };
    let main_emoji_popover = if !active_room_id.is_empty() && main_picker_open {
        Some(render_emoji_picker_popover(
            shell,
            PickerTarget::Main,
            compact_drawer_mode,
            cx,
        ))
    } else {
        None
    };

    let soundboard_dock_open = !compact_drawer_mode && shell.soundboard_panel_open;
    let show_drop_overlay = !is_invited && !active_room_id.is_empty() && cx.has_active_drag();
    let show_jump_pill =
        !active_room_id.is_empty() && shell.main_timeline_scrolled_up && !main_items_empty;
    let unread_while_scrolled = shell.main_unread_while_scrolled;

    let soundboard_panel_el = if soundboard_dock_open {
        Some(render_soundboard_panel(shell, false, cx))
    } else {
        None
    };
    let expanded_stage_el = match stage_presentation {
        CallStagePresentation::ExpandedVideoStage => {
            let collapse_btn = mono_ghost_button("stage-collapse-btn", "Collapse")
                .flex_shrink_0()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.set_call_stage_expanded(false, window, cx);
                }))
                .into_any_element();
            Some(render_call_stage(shell, Some(collapse_btn), cx))
        }
        CallStagePresentation::CompactAudioBar | CallStagePresentation::Hidden => None,
    };
    let compact_audio_bar_el = matches!(stage_presentation, CallStagePresentation::CompactAudioBar)
        .then(|| render_compact_audio_call_bar(shell, cx));

    let viewing_call_room =
        call_active && rtc_snapshot.active_room_id.as_deref() == Some(active_room_id.as_str());
    let show_header_call_btn = is_authenticated && !compact_drawer_mode && !is_invited;
    let show_header_members_btn = is_authenticated && !active_room_id.is_empty() && !is_invited;
    let show_header_pinned_btn = is_authenticated && !active_room_id.is_empty() && !is_invited;
    let show_header_search_btn = is_authenticated && !active_room_id.is_empty() && !is_invited;
    let members_panel_open = shell.members_panel_open;
    let search_panel_open = shell.search_panel_open;
    let pinned_popover_open = shell
        .pinned_popover
        .as_ref()
        .is_some_and(|p| p.room_id == active_room_id);
    let show_header_actions_trigger = is_authenticated && !is_invited;
    let header_actions_open = shell
        .room_header_actions_menu
        .as_ref()
        .is_some_and(|m| m.room_id == active_room_id);

    let main_pane = div()
        .id("main-chat-pane")
        .group("chat-drop-zone")
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .bg(mono_rgb(palette::BG_BASE))
        .when(!is_invited && !room_id_for_drop.is_empty(), |pane| {
            pane.on_drop::<ExternalPaths>(cx.listener(move |this, paths: &ExternalPaths, _, cx| {
                this.stage_dropped_paths(room_id_for_drop.clone(), paths.paths().to_vec(), cx);
            }))
        })
        // Room header bar (hidden when no conversation is selected)
        .when(!active_room_id.is_empty(), |pane| {
            pane.child(
                div()
                    .h(px(spacing::ROOM_HEADER_HEIGHT))
                    .flex_shrink_0()
                    .px(px(if compact_drawer_mode {
                        spacing::SPACE_2
                    } else {
                        spacing::SPACE_4
                    }))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(if compact_drawer_mode {
                        spacing::SPACE_2
                    } else {
                        spacing::SPACE_3
                    }))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_b_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(if compact_drawer_mode {
                                spacing::SPACE_2
                            } else {
                                spacing::SPACE_3
                            }))
                            .min_w_0()
                            .flex_1()
                            .overflow_hidden()
                            .child({
                                let dm_avatar_el = if is_direct {
                                    Some(render_avatar_or_monogram(
                                        shell,
                                        SharedString::from(format!(
                                            "dm-hdr-avatar-{active_room_id}"
                                        )),
                                        dm_avatar_url.as_deref(),
                                        &derive_monogram_initials(&room_name),
                                        28.0,
                                    ))
                                } else {
                                    None
                                };
                                let dm_click_mxid = dm_peer_target_mxid.clone();
                                let dm_click_name = room_name.clone();
                                div()
                                    .id("room-hdr-identity")
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap(px(spacing::SPACE_2))
                                    .when_some(dm_click_mxid, |el, peer_mxid| {
                                        el.cursor_pointer().hover(|s| s.opacity(0.85)).on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                this.open_user_profile(
                                                    peer_mxid.clone(),
                                                    Some(dm_click_name.clone()),
                                                    window,
                                                    cx,
                                                );
                                            }),
                                        )
                                    })
                                    .children(dm_avatar_el)
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_MD))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(mono_rgb(palette::PURE_WHITE))
                                            .child(SharedString::from(room_header_label.clone())),
                                    )
                            })
                            .when_some(dm_peer_mxid, |row, mxid| {
                                let click_mxid = mxid.clone();
                                let click_name = room_name.clone();
                                row.child(
                                    div()
                                        .id("room-hdr-dm-mxid")
                                        .cursor_pointer()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .hover(|s| s.text_color(mono_rgb(palette::TEXT_PRIMARY)))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_user_profile(
                                                click_mxid.clone(),
                                                Some(click_name.clone()),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child(SharedString::from(mxid)),
                                )
                            })
                            .when(!is_encrypted, |row| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .px(px(spacing::SPACE_1))
                                        .bg(semantic_rgb(semantic::WARN_BG))
                                        .border_1()
                                        .border_color(semantic_rgb(semantic::WARN_BORDER))
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(semantic_rgb(semantic::WARN_FG))
                                        .child("UNENCRYPTED"),
                                )
                            })
                            .when(!room_topic.is_empty(), |row| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_SM))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child("·"),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .truncate()
                                        .font_family(typography::FONT_UI_SANS)
                                        .text_size(px(typography::TEXT_SM))
                                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                        .child(SharedString::from(room_topic)),
                                )
                            }),
                    )
                    .when(
                        show_header_call_btn
                            || show_header_pinned_btn
                            || show_header_search_btn
                            || show_header_members_btn
                            || show_header_actions_trigger,
                        |hdr| {
                            let call_room_id = active_room_id.clone();
                            let pinned_room_id = active_room_id.clone();
                            let actions_room_id = active_room_id.clone();
                            let actions_room_label = room_header_label.clone();
                            hdr.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(spacing::SPACE_2))
                                    .flex_shrink_0()
                                    .when(show_header_call_btn, |actions| {
                                        let call_btn_state = resolve_room_header_call_button_state(
                                            call_active,
                                            rtc_snapshot.active_room_id.as_deref(),
                                            &active_room_id,
                                            active_call_member_count,
                                        );
                                        if call_btn_state.enabled {
                                            actions.child(
                                                mono_cta_button(
                                                    "room-hdr-call-btn",
                                                    call_btn_state.label,
                                                    true,
                                                )
                                                .flex_shrink_0()
                                                .on_click(cx.listener(
                                                    move |this, _, _, _| {
                                                        this.join_call_in_room(
                                                            call_room_id.clone(),
                                                        );
                                                    },
                                                )),
                                            )
                                        } else {
                                            actions.child(
                                                mono_disabled_button(
                                                    "room-hdr-call-btn",
                                                    call_btn_state.label,
                                                )
                                                .flex_shrink_0(),
                                            )
                                        }
                                    })
                                    .when(show_header_pinned_btn, |actions| {
                                        actions.child(
                                            mono_secondary_header_toggle(
                                                "room-hdr-pinned-btn",
                                                pinned_button_label.clone(),
                                                pinned_popover_open,
                                            )
                                            .flex_shrink_0()
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(
                                                    move |this, ev: &MouseDownEvent, _, cx| {
                                                        cx.stop_propagation();
                                                        this.toggle_pinned_popover(
                                                            pinned_room_id.clone(),
                                                            f32::from(ev.position.x),
                                                            f32::from(ev.position.y),
                                                            cx,
                                                        );
                                                    },
                                                ),
                                            ),
                                        )
                                    })
                                    .when(show_header_search_btn, |actions| {
                                        actions.child(
                                            mono_secondary_header_toggle(
                                                "room-hdr-search-btn",
                                                "Search",
                                                search_panel_open,
                                            )
                                            .flex_shrink_0()
                                            .on_click(cx.listener(
                                                |this, _, window, cx| {
                                                    this.toggle_search_panel(window, cx);
                                                },
                                            )),
                                        )
                                    })
                                    .when(show_header_members_btn, |actions| {
                                        actions.child(
                                            mono_secondary_header_toggle(
                                                "room-hdr-members-btn",
                                                members_button_label.clone(),
                                                members_panel_open,
                                            )
                                            .flex_shrink_0()
                                            .on_click(cx.listener(
                                                |this, _, window, cx| {
                                                    this.toggle_members_panel(window, cx);
                                                },
                                            )),
                                        )
                                    })
                                    .when(show_header_actions_trigger, |actions| {
                                        actions.child(
                                            mono_secondary_header_toggle(
                                                "room-header-actions-trigger",
                                                "...",
                                                header_actions_open,
                                            )
                                            .flex_shrink_0()
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                                    cx.stop_propagation();
                                                    this.toggle_room_header_actions_menu(
                                                        actions_room_id.clone(),
                                                        actions_room_label.clone(),
                                                        is_direct,
                                                        f32::from(ev.position.x),
                                                        f32::from(ev.position.y),
                                                        cx,
                                                    );
                                                }),
                                            ),
                                        )
                                    }),
                            )
                        },
                    ),
            )
        })
        // Compact single-line Voice Channel / Call bar (ONLY when Call Stage is collapsed)
        .when(
            !compact_drawer_mode && call_vis.show_top_voice_banner,
            |this| {
                let join_room_id = active_room_id.clone();
                let has_join_room = !join_room_id.is_empty();
                let compact_telemetry = if call_active {
                    let s = rtc_snapshot.telemetry.format_compact_summary();
                    (!s.is_empty()).then_some(s)
                } else {
                    None
                };
                let status_color = call_connection_semantic_hue(&rtc_snapshot.connection)
                    .map(|hue| semantic_rgb(semantic::tone(hue).fg))
                    .unwrap_or_else(|| mono_rgb(palette::TEXT_SECONDARY));
                let quality_color = classify_call_quality(
                    rtc_snapshot.telemetry.rtt_ms,
                    rtc_snapshot.telemetry.packet_loss_pct,
                )
                .semantic_hue()
                .map(|hue| semantic_rgb(semantic::tone(hue).fg))
                .unwrap_or_else(|| mono_rgb(palette::TEXT_SECONDARY));
                this.child(
                    div()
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
                                .child(if call_active {
                                    div()
                                        .flex_shrink_0()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(status_color)
                                        .child(SharedString::from(format!(
                                            "● {}",
                                            rtc_snapshot.connection.tag()
                                        )))
                                        .into_any_element()
                                } else {
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                        .child(SharedString::from(format!(
                                            "Voice Channel · {call_room_label}"
                                        )))
                                        .into_any_element()
                                })
                                .when(call_active, |row| {
                                    row.child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                            .child(SharedString::from(format!(
                                                "{call_room_label} · {} peers",
                                                rtc_snapshot.participants.len()
                                            ))),
                                    )
                                })
                                .when_some(compact_telemetry, |row, compact| {
                                    row.child(
                                        div()
                                            .flex_shrink_0()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .text_color(quality_color)
                                            .child(SharedString::from(format!("· {compact}"))),
                                    )
                                })
                                .when(call_active, |row| {
                                    row.child(
                                        mono_call_e2ee_badge(
                                            rtc_snapshot.telemetry.e2ee_status.clone(),
                                        )
                                        .flex_shrink_0(),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_2))
                                .flex_shrink_0()
                                .when(!call_active && has_join_room, |row| {
                                    row.child(
                                        mono_cta_button("voice-banner-join-btn", "Join Call", true)
                                            .on_click(cx.listener(move |this, _, _, _| {
                                                this.join_call_in_room(join_room_id.clone());
                                            })),
                                    )
                                })
                                .when(
                                    call_active && has_join_room && !viewing_call_room,
                                    |row| {
                                        row.child(mono_cta_button(
                                            "voice-banner-join-btn",
                                            "Join Call",
                                            false,
                                        ))
                                    },
                                )
                                .when(
                                    call_active
                                        && rtc_snapshot.active_screenshare.is_some()
                                        && !call_vis.call_stage_visible,
                                    |row| {
                                        row.child(
                                            mono_toggle_button(
                                                "voice-banner-share-audio-btn",
                                                share_audio_toggle_label(
                                                    rtc_snapshot.local_screenshare_audio_active,
                                                ),
                                                rtc_snapshot.local_screenshare_audio_active,
                                            )
                                            .on_click(
                                                cx.listener(|this, _, _, _| {
                                                    this.toggle_local_screenshare_audio();
                                                }),
                                            ),
                                        )
                                    },
                                )
                                .child(
                                    mono_toggle_button(
                                        "voice-banner-stage-btn",
                                        "Expand Stage",
                                        false,
                                    )
                                    .on_click(cx.listener(
                                        |this, _, window, cx| {
                                            this.focus_active_call_stage(window, cx);
                                        },
                                    )),
                                )
                                .when(call_vis.show_top_banner_disconnect, |row| {
                                    row.child(
                                        semantic_danger_button(
                                            "voice-banner-leave-btn",
                                            "Disconnect",
                                            true,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.disconnect_call(window, cx);
                                            }),
                                        ),
                                    )
                                }),
                        ),
                )
            },
        )
        // Compact audio-only Call Bar (Layout A when audio-only call is active in this room)
        .when_some(compact_audio_bar_el, |pane, bar| pane.child(bar))
        .child({
            let lower_feed_container = div()
                .flex_1()
                .min_h(px(if expanded_stage_el.is_some() { 120.0 } else { 0.0 }))
                .w_full()
                .flex()
                .flex_col()
                // Optional docked Soundboard pad rack (Layouts A & C)
                .when_some(soundboard_panel_el, |pane, sb_el| {
                    pane.child(
                        div()
                            .p(px(spacing::SPACE_3))
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .border_b_1()
                            .border_color(mono_rgb(palette::BORDER_STRONG))
                            .child(sb_el),
                    )
                })
                // Optional backward pagination strip
                .when(
                    !active_room_id.is_empty() && (has_more_back || loading_back),
                    |this| {
                        this.child(
                            div()
                                .px(px(spacing::SPACE_4))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_VOID))
                                .border_b_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child(if loading_back {
                                            "Loading earlier messages..."
                                        } else {
                                            "Earlier history available"
                                        }),
                                )
                                .when(!loading_back, |strip| {
                                    strip.child(
                                        mono_ghost_button("timeline-load-older-btn", "Load Older")
                                            .on_click(cx.listener(move |this, _, _, _| {
                                                this.dispatch(CoreCommand::PaginateBack {
                                                    room_id: room_id_for_paginate.clone(),
                                                    limit: 50,
                                                });
                                            })),
                                    )
                                }),
                        )
                    },
                )
                // Clean unboxed virtualized message stream
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .flex()
                        .flex_col()
                        .when(active_room_id.is_empty(), |feed| {
                            feed.child(
                                div()
                                    .flex_1()
                                    .w_full()
                                    .p(px(spacing::SPACE_6))
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_SM))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                            .child("NO CONVERSATION SELECTED"),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .max_w(px(360.0))
                                            .text_center()
                                            .font_family(typography::FONT_UI_SANS)
                                            .text_size(px(typography::TEXT_SM))
                                            .text_color(mono_rgb(palette::TEXT_MUTED))
                                            .child(
                                                "Select a direct message or room from the sidebar, or press Ctrl+K.",
                                            ),
                                    ),
                            )
                        })
                        .when(!active_room_id.is_empty() && main_items_empty, |feed| {
                            feed.child(
                                div()
                                    .p(px(spacing::SPACE_4))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_SM))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child(if is_invited {
                                        "Pending room invitation — accept below to join and decrypt."
                                    } else {
                                        "No messages in this room yet."
                                    }),
                            )
                        })
                        .when(!active_room_id.is_empty() && !main_items_empty, |feed| {
                            feed.child(main_list_element)
                        })
                        // Floating Jump-to-Latest pill when scrolled up
                        .when(show_jump_pill, |feed| {
                            let jump_label = if unread_while_scrolled > 0 {
                                format!("↓ {unread_while_scrolled} new · Jump to latest")
                            } else {
                                "↓ Jump to latest".to_owned()
                            };
                            feed.child(
                                div()
                                    .id("timeline-jump-latest-pill")
                                    .cursor_pointer()
                                    .absolute()
                                    .bottom(px(spacing::SPACE_3))
                                    .right(px(spacing::SPACE_4))
                                    .px(px(spacing::SPACE_3))
                                    .py(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_STRONG))
                                    .shadow(tactile_hard_shadow(palette::BORDER_STRONG))
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                    .hover(|s| {
                                        s.bg(mono_rgb(palette::PURE_WHITE))
                                            .text_color(mono_rgb(palette::INVERT_FG))
                                            .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.scroll_main_timeline_to_bottom(cx);
                                    }))
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .font_weight(FontWeight::BOLD)
                                            .child(SharedString::from(jump_label)),
                                    ),
                            )
                        }),
                );

            if let Some(stage) = expanded_stage_el {
                let stage_dragging = shell.is_dragging_stage_vertical();
                div()
                    .id("stage-chat-split-container")
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .w_full()
                            .h(gpui::relative(stage_split_ratio))
                            .flex_shrink_0()
                            .min_h(px(160.0))
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .child(stage),
                    )
                    .child(
                        div()
                            .id("stage-vertical-resize-splitter")
                            .w_full()
                            .h(px(RESIZE_SPLITTER_THICKNESS_PX))
                            .flex_shrink_0()
                            .cursor(CursorStyle::ResizeRow)
                            .bg(mono_rgb(if stage_dragging {
                                palette::PURE_WHITE
                            } else {
                                palette::BORDER_STRONG
                            }))
                            .hover(|s| s.bg(mono_rgb(palette::PURE_WHITE)))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.start_stage_vertical_resize(
                                        f32::from(ev.position.y),
                                        est_split_container_h,
                                        cx,
                                    );
                                }),
                            ),
                    )
                    .child(lower_feed_container)
                    .into_any_element()
            } else {
                lower_feed_container.into_any_element()
            }
        })
        // Cohesive bottom multiline composer shell (or Join bar for invited rooms; omitted when no room selected)
        .when(!active_room_id.is_empty(), |pane| {
            pane.when_some(
                (!composer_send_blocked).then_some(dm_peer_notice).flatten(),
                |pane, notice| {
                pane.child(
                    div()
                        .w_full()
                        .flex_shrink_0()
                        .px(px(spacing::SPACE_3))
                        .py(px(spacing::SPACE_1))
                        .bg(mono_rgb(palette::BG_ELEVATED))
                        .border_t_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .line_height(px(typography::LINE_HEIGHT_COMPACT))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(notice)),
                )
            })
            .when_some(typing_summary, |pane, summary| {
                pane.child(
                    div()
                        .w_full()
                        .flex_shrink_0()
                        .px(px(spacing::SPACE_3))
                        .py(px(spacing::SPACE_MICRO))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_t_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .truncate()
                        .child(SharedString::from(summary)),
                )
            })
            .child(
                div()
                    .flex_shrink_0()
                    .px(px(spacing::SPACE_3))
                    .py(px(spacing::SPACE_2))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_t_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .child(if is_invited {
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                    .child(SharedString::from(if is_direct {
                                        format!("Invited to {room_name}")
                                    } else {
                                        format!("Invited to #{room_name}")
                                    })),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        mono_cta_button("composer-join-room-btn", "Accept", true)
                                            .on_click(cx.listener(move |this, _, _, _| {
                                                this.dispatch(CoreCommand::AcceptInvite {
                                                    room_id: room_id_for_join.clone(),
                                                });
                                            })),
                                    )
                                    .child(
                                        mono_ghost_button("composer-decline-room-btn", "Decline")
                                            .on_click(cx.listener(move |this, _, _, _| {
                                                this.dispatch(CoreCommand::DeclineInvite {
                                                    room_id: room_id_for_decline.clone(),
                                                });
                                            })),
                                    ),
                            )
                            .into_any_element()
                    } else if composer_send_blocked {
                        let blocked_hint = format!(
                            "Waiting for {dm_peer_label} to accept your DM invite before sending."
                        );
                        div()
                            .id("composer-dm-invite-blocked-hint")
                            .w_full()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .border_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(SharedString::from(blocked_hint))
                            .into_any_element()
                    } else {
                        let shell_border = if composer_focused {
                            palette::BORDER_BRIGHT
                        } else {
                            palette::BORDER_STRONG
                        };
                        let attach_label = if compact_drawer_mode { "+" } else { "+ Attach" };
                        div()
                            .w_full()
                            .min_w_0()
                            .overflow_hidden()
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .border_1()
                            .border_color(mono_rgb(shell_border))
                            .flex()
                            .flex_col()
                            .when_some(reply_banner, |shell_box, (target_sender, snippet)| {
                                shell_box.child(
                                    div()
                                        .w_full()
                                        .px(px(spacing::SPACE_2))
                                        .py(px(spacing::SPACE_1))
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
                                                .gap(px(spacing::SPACE_2))
                                                .min_w_0()
                                                .flex_1()
                                                .child(
                                                    div()
                                                        .w(px(borders::ACCENT_BAR_WIDTH))
                                                        .h(px(14.0))
                                                        .flex_shrink_0()
                                                        .bg(mono_rgb(palette::BORDER_BRIGHT)),
                                                )
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .font_family(typography::FONT_TABULAR_MONO)
                                                        .text_size(px(typography::TEXT_XS))
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                                        .child(SharedString::from(format!(
                                                            "Replying to {target_sender}"
                                                        ))),
                                                )
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .flex_1()
                                                        .truncate()
                                                        .font_family(typography::FONT_UI_SANS)
                                                        .text_size(px(typography::TEXT_XS))
                                                        .text_color(mono_rgb(
                                                            palette::TEXT_SECONDARY,
                                                        ))
                                                        .child(SharedString::from(snippet)),
                                                ),
                                        )
                                        .child(
                                            mono_inline_action("composer-cancel-reply-btn", "×")
                                                .flex_shrink_0()
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.set_main_reply_target(None, cx);
                                                    this.composer_input.update(cx, |input, cx| input.focus(window, cx));
                                                })),
                                        ),
                                )
                            })
                            .when_some(composer_error, |shell_box, err_msg| {
                                shell_box.child(render_composer_error_banner(err_msg, cx))
                            })
                            .when(!staged_items.is_empty(), |shell_box| {
                                shell_box.child(render_staged_attachments_tray(
                                    &active_room_id,
                                    &staged_items,
                                    cx,
                                ))
                            })
                            .child(if let Some(recording) = active_voice_recording {
                                render_voice_note_recording_bar(
                                    &recording,
                                    &active_room_id,
                                    compact_drawer_mode,
                                    cx,
                                )
                            } else {
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .px(px(if compact_drawer_mode {
                                        spacing::SPACE_1
                                    } else {
                                        spacing::SPACE_2
                                    }))
                                    .py(px(spacing::SPACE_1))
                                    .flex()
                                    .items_end()
                                    .gap(px(spacing::SPACE_1))
                                    .child(
                                        div()
                                            .min_h(px(28.0))
                                            .flex()
                                            .items_center()
                                            .flex_shrink_0()
                                            .gap(px(spacing::SPACE_MICRO))
                                            .child(
                                                mono_composer_action(
                                                    "composer-attach-btn",
                                                    attach_label,
                                                    false,
                                                )
                                                .when(compact_drawer_mode, |btn| {
                                                    btn.px(px(spacing::SPACE_1))
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.pick_and_send_attachment(
                                                        room_id_for_attach.clone(),
                                                        None,
                                                        cx,
                                                    );
                                                })),
                                            )
                                            .child(
                                                mono_composer_action(
                                                    "composer-voice-rec-btn",
                                                    if compact_drawer_mode { "REC" } else { "[REC]" },
                                                    false,
                                                )
                                                .when(compact_drawer_mode, |btn| {
                                                    btn.px(px(spacing::SPACE_1))
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.start_voice_note_recording(cx);
                                                })),
                                            )
                                            .child(
                                                mono_composer_action(
                                                    "composer-emoji-btn",
                                                    "Emoji",
                                                    main_picker_open,
                                                )
                                                .when(compact_drawer_mode, |btn| {
                                                    btn.px(px(spacing::SPACE_1))
                                                })
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.toggle_emoji_picker(
                                                        PickerTarget::Main,
                                                        window,
                                                        cx,
                                                    );
                                                })),
                                            )
                                            .child(
                                                div()
                                                    .w(px(borders::HAIRLINE_DIVIDER))
                                                    .h(px(spacing::SPACE_4))
                                                    .mx(px(if compact_drawer_mode {
                                                        spacing::SPACE_MICRO
                                                    } else {
                                                        spacing::SPACE_1
                                                    }))
                                                    .bg(mono_rgb(palette::BORDER_SUBTLE)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .child(shell.composer_input.clone()),
                                    )
                                    .child(
                                        div()
                                            .min_h(px(28.0))
                                            .flex()
                                            .items_center()
                                            .flex_shrink_0()
                                            .child(
                                                mono_cta_button(
                                                    "composer-send-btn",
                                                    "Send",
                                                    can_send_composer,
                                                )
                                                .when(compact_drawer_mode, |btn| {
                                                    btn.px(px(spacing::SPACE_2))
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.send_main_message(cx);
                                                })),
                                            ),
                                    )
                                    .into_any_element()
                            })
                            .into_any_element()
                    }),
            )
        })
        // Sharp drag-and-drop overlay when dragging external files over the chat pane
        .when(show_drop_overlay, |pane| {
            pane.child(
                div()
                    .absolute()
                    .inset(px(spacing::SPACE_2))
                    .bg(modal_scrim_bg())
                    .border_2()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .opacity(0.0)
                    .group_drag_over::<ExternalPaths>("chat-drop-zone", |s| s.opacity(1.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(spacing::SPACE_1))
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_MD))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .child(SharedString::from(format!(
                                "DROP FILES TO ATTACH TO {room_header_label}"
                            ))),
                    )
                    .child(
                        div()
                            .font_family(typography::FONT_UI_SANS)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child("Up to 8 files (32 MB max each) — staged for preview before sending"),
                    ),
            )
        })
        .when_some(main_autocomplete_popup, |pane, popup| {
            let typing_offset = if has_typing_strip { 22.0 } else { 0.0 };
            let staged_offset = if has_staged_attachments { 56.0 } else { 0.0 };
            let error_offset = if has_composer_error { 26.0 } else { 0.0 };
            let popup_bottom = if has_reply_banner {
                spacing::COMPOSER_MIN_HEIGHT
                    + spacing::SPACE_8
                    + spacing::SPACE_1
                    + typing_offset
                    + staged_offset
                    + error_offset
            } else {
                spacing::COMPOSER_MIN_HEIGHT
                    + spacing::SPACE_3
                    + typing_offset
                    + staged_offset
                    + error_offset
            };
            pane.child(
                div()
                    .absolute()
                    .bottom(px(popup_bottom))
                    .left(px(spacing::SPACE_3))
                    .max_w(px(440.0))
                    .child(popup),
            )
        })
        .when_some(main_emoji_popover, |pane, popover| {
            let typing_offset = if has_typing_strip { 22.0 } else { 0.0 };
            let staged_offset = if has_staged_attachments { 56.0 } else { 0.0 };
            let error_offset = if has_composer_error { 26.0 } else { 0.0 };
            let popover_bottom = if has_reply_banner {
                spacing::COMPOSER_MIN_HEIGHT
                    + spacing::SPACE_8
                    + spacing::SPACE_1
                    + typing_offset
                    + staged_offset
                    + error_offset
            } else {
                spacing::COMPOSER_MIN_HEIGHT
                    + spacing::SPACE_3
                    + typing_offset
                    + staged_offset
                    + error_offset
            };
            pane.child(
                div()
                    .absolute()
                    .bottom(px(popover_bottom))
                    .left(px(spacing::SPACE_3))
                    .when(compact_drawer_mode, |el| el.right(px(spacing::SPACE_3)))
                    .child(popover),
            )
        });

    if !compact_drawer_mode && focused_thread.is_some() {
        div()
            .flex()
            .flex_row()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(main_pane)
            .child(render_thread_drawer(shell, false, window, cx))
            .into_any_element()
    } else if !compact_drawer_mode && shell.members_panel_open && !active_room_id.is_empty() {
        div()
            .flex()
            .flex_row()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(main_pane)
            .child(render_members_panel(shell, false, window, cx))
            .into_any_element()
    } else if !compact_drawer_mode && shell.search_panel_open && !active_room_id.is_empty() {
        div()
            .flex()
            .flex_row()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(main_pane)
            .child(render_search_panel(shell, false, window, cx))
            .into_any_element()
    } else {
        main_pane.into_any_element()
    }
}

fn render_compact_failed_action_button(
    id: SharedString,
    label: &'static str,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .cursor_pointer()
        .flex_shrink_0()
        .px(px(spacing::SPACE_1))
        .py(px(1.0))
        .bg(mono_rgb(palette::BG_BASE))
        .text_color(mono_rgb(palette::TEXT_SECONDARY))
        .border_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .hover(|s| {
            s.bg(mono_rgb(palette::BG_HOVER))
                .text_color(mono_rgb(palette::PURE_WHITE))
                .border_color(mono_rgb(palette::BORDER_STRONG))
        })
        .active(|s| {
            s.bg(mono_rgb(palette::BG_ELEVATED))
                .border_color(mono_rgb(palette::BORDER_STRONG))
        })
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_2XS))
        .line_height(px(typography::LINE_HEIGHT_COMPACT))
        .child(label)
}

fn render_delivery_status_with_actions(
    tag: &'static str,
    show_failed_actions: bool,
    scope_prefix: &str,
    room_id: &str,
    message_id: &str,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let retry_room_id = room_id.to_owned();
    let retry_message_id = message_id.to_owned();
    let dismiss_room_id = room_id.to_owned();
    let dismiss_message_id = message_id.to_owned();
    let retry_id = SharedString::from(format!("msg-retry-{scope_prefix}-{message_id}"));
    let dismiss_id = SharedString::from(format!("msg-dismiss-{scope_prefix}-{message_id}"));

    div()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(px(spacing::SPACE_1))
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_2XS))
                .text_color(mono_rgb(palette::TEXT_MUTED))
                .child(tag),
        )
        .when(show_failed_actions, |row| {
            row.child(
                render_compact_failed_action_button(retry_id, "[RETRY]").on_click(cx.listener(
                    move |this, _, _, _| {
                        this.dispatch(CoreCommand::RetryFailedMessage {
                            room_id: retry_room_id.clone(),
                            message_id: retry_message_id.clone(),
                        });
                    },
                )),
            )
            .child(
                render_compact_failed_action_button(dismiss_id, "[DISMISS]").on_click(cx.listener(
                    move |this, _, _, _| {
                        this.dispatch(CoreCommand::DismissFailedMessage {
                            room_id: dismiss_room_id.clone(),
                            message_id: dismiss_message_id.clone(),
                        });
                    },
                )),
            )
        })
        .into_any_element()
}

/// Renders one clean unboxed timeline row (shared by both main feed and Thread Drawer).
#[allow(clippy::too_many_arguments)]
pub fn render_timeline_event_row(
    shell: &mut RatrixShell,
    msg: &TimelineEventItem,
    grouping: TimelineRowGrouping,
    date_divider: Option<&str>,
    own_user_id: Option<&str>,
    in_thread_drawer: bool,
    compact_width: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let available_content_width_px = estimate_timeline_content_width_px(
        0.0,
        shell.state().layout,
        compact_width,
        in_thread_drawer,
        shell.layout_b_drawer_width_px,
        0.0,
    );
    render_timeline_event_row_inner(
        shell,
        msg,
        grouping,
        date_divider,
        false,
        own_user_id,
        in_thread_drawer,
        compact_width,
        available_content_width_px,
        cx,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_timeline_event_row_inner(
    shell: &mut RatrixShell,
    msg: &TimelineEventItem,
    grouping: TimelineRowGrouping,
    date_divider: Option<&str>,
    show_unread_divider: bool,
    own_user_id: Option<&str>,
    in_thread_drawer: bool,
    compact_width: bool,
    available_content_width_px: f32,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let delivery_suffix = match &msg.delivery {
        DeliveryState::Sending { .. } => Some("Sending..."),
        DeliveryState::Sent => None,
        DeliveryState::Failed { .. } => Some("Failed"),
    };
    let show_failed_actions = show_failed_message_actions(&msg.delivery)
        && matches!(msg.payload, TimelinePayload::Text { .. })
        && !msg.event_id.trim().is_empty();

    let is_ignored_sender = shell.state().is_user_ignored(&msg.sender);
    let is_redacted = matches!(msg.payload, TimelinePayload::Redacted);
    let hide_ignored = is_ignored_sender && !is_redacted;

    let reply_banner = (!hide_ignored)
        .then(|| {
            msg.in_reply_to.as_ref().map(|reply| {
                let target_sender = reply.display_sender();
                div()
                    .px(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_MICRO))
                    .mb(px(spacing::SPACE_MICRO))
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_l_2()
                    .border_color(mono_rgb(palette::BORDER_STRONG))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                    .child(SharedString::from(format!(
                        "↳ {target_sender}: {}",
                        reply.snippet
                    )))
            })
        })
        .flatten();

    let dl_status = shell
        .attachment_downloads
        .get(&(msg.room_id.clone(), msg.event_id.clone()))
        .cloned();
    let is_audio_pending = shell
        .pending_audio_play
        .as_ref()
        .is_some_and(|(r, e)| r == &msg.room_id && e == &msg.event_id);
    let active_audio = shell
        .active_audio_playback
        .as_ref()
        .filter(|a| a.room_id == msg.room_id && a.event_id == msg.event_id)
        .cloned();
    let audio_err = shell
        .audio_playback_error
        .as_ref()
        .filter(|(r, e, _)| r == &msg.room_id && e == &msg.event_id)
        .map(|(_, _, err)| err.clone());
    let copied_feedback_key = shell.copied_feedback_key.clone();

    let scope_prefix = if in_thread_drawer { "th" } else { "mn" };
    let resolved_packs = shell.state().resolved_packs_for_room(&msg.room_id);
    let key_pair = (msg.room_id.clone(), msg.event_id.clone());
    let is_own_message = own_user_id == Some(msg.sender.as_str());
    let is_inline_editing = shell.inline_edit_target.as_ref() == Some(&key_pair);
    let is_confirming_redact = shell.pending_redact_target.as_ref() == Some(&key_pair);
    let is_reaction_picker_open = shell.reaction_picker_target.as_ref() == Some(&key_pair);
    let is_highlighted =
        !in_thread_drawer && shell.highlighted_event_id.as_ref() == Some(&key_pair);
    let pinned_snapshot = shell.state().room_pinned_for(&msg.room_id).cloned();
    let is_pinned = pinned_snapshot
        .as_ref()
        .is_some_and(|snap| snap.is_pinned(&msg.event_id));
    let pin_toggle_state = can_toggle_pin_for_message(
        pinned_snapshot.as_ref(),
        &msg.event_id,
        matches!(msg.payload, TimelinePayload::Redacted),
    );
    let recovery_incomplete = shell.state().recovery_state == RecoveryState::Incomplete;

    let mut media_rendered_width_px: Option<f32> = None;
    let body_el: AnyElement = if hide_ignored {
        div()
            .font_family(typography::FONT_TABULAR_MONO)
            .text_size(px(typography::TEXT_XS))
            .text_color(mono_rgb(palette::TEXT_MUTED))
            .child("[Message from ignored user hidden]")
            .into_any_element()
    } else {
        match &msg.payload {
            TimelinePayload::Text {
                body,
                inline_emotes,
            } => {
                if is_inline_editing {
                    div()
                        .pl(px(spacing::SPACE_2))
                        .py(px(spacing::SPACE_1))
                        .bg(mono_rgb(palette::BG_ELEVATED))
                        .border_l_2()
                        .border_color(mono_rgb(palette::BORDER_BRIGHT))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_2))
                        .child(shell.inline_edit_input.clone())
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child("Enter Save · Shift+Enter Newline · Esc Cancel"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(spacing::SPACE_1))
                                        .child(
                                            mono_ghost_button(
                                                SharedString::from(format!(
                                                    "edit-cancel-{scope_prefix}-{}",
                                                    msg.event_id
                                                )),
                                                "Cancel",
                                            )
                                            .on_click(
                                                cx.listener(|this, _, window, cx| {
                                                    this.cancel_inline_edit(Some(window), cx);
                                                }),
                                            ),
                                        )
                                        .child(
                                            mono_cta_button(
                                                SharedString::from(format!(
                                                    "edit-save-{scope_prefix}-{}",
                                                    msg.event_id
                                                )),
                                                "Save",
                                                true,
                                            )
                                            .on_click(
                                                cx.listener(|this, _, window, cx| {
                                                    this.save_inline_edit(window, cx);
                                                }),
                                            ),
                                        ),
                                ),
                        )
                        .into_any_element()
                } else {
                    let own_display_name = own_user_id.and_then(|uid| {
                        shell
                            .state()
                            .room_members_for(&msg.room_id)
                            .and_then(|snap| snap.members.iter().find(|m| m.user_id == uid))
                            .map(|m| m.display_name.clone())
                    });
                    render_markdown_message(
                        shell,
                        &msg.event_id,
                        scope_prefix,
                        body,
                        inline_emotes,
                        &resolved_packs.emoticons,
                        own_user_id,
                        own_display_name.as_deref(),
                        cx,
                    )
                }
            }
            TimelinePayload::Sticker(meta) => {
                let (w, h) = clamp_sticker_box(meta.width, meta.height, 160.0, 128.0);
                let el_id = SharedString::from(format!("stk-{scope_prefix}-{}", msg.event_id));
                let box_el =
                    render_mxc_image_box(shell, el_id, &meta.mxc_uri, &meta.body, w, h, true);
                let (sticker_placeholder, sticker_box_w) =
                    match shell.media_assets.lookup(&meta.mxc_uri) {
                        MediaAssetView::Ready(img_arc) => {
                            (Some(img_arc.clone()), w + MEDIA_FRAME_CHROME_PX)
                        }
                        MediaAssetView::Failed(_) => (None, w + MEDIA_FRAME_CHROME_PX),
                        MediaAssetView::Absent | MediaAssetView::Loading => (None, w + 2.0),
                    };
                media_rendered_width_px = Some(sticker_box_w);
                let mxc_for_lb = meta.mxc_uri.clone();
                let body_for_lb = meta.body.clone();
                let dims_for_lb = meta.width.zip(meta.height);
                let clickable_box = div()
                    .id(SharedString::from(format!(
                        "stk-btn-{scope_prefix}-{}",
                        msg.event_id
                    )))
                    .self_start()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_lightbox(
                            LightboxMediaSource::PublicMedia {
                                mxc_uri: mxc_for_lb.clone(),
                            },
                            body_for_lb.clone(),
                            dims_for_lb,
                            sticker_placeholder.clone(),
                            window,
                            cx,
                        );
                    }))
                    .child(box_el);
                div()
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_MICRO))
                    .child(clickable_box)
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(SharedString::from(format!("Sticker · {}", meta.body))),
                    )
                    .into_any_element()
            }
            TimelinePayload::Attachment(meta) => {
                let room_id_dl = msg.room_id.clone();
                let event_id_dl = msg.event_id.clone();
                let filename_dl = meta.filename.clone();
                let is_image = meta.mime_type.starts_with("image/");
                let is_audio = is_audio_attachment(meta);
                let size_label = meta
                    .size_bytes
                    .map(|b| format!(" · {}", format_byte_size(b)))
                    .unwrap_or_default();
                let dims_label = match (meta.width, meta.height) {
                    (Some(w), Some(h)) => format!(" · {w}×{h}"),
                    _ => String::new(),
                };
                let enc_tag = if meta.is_encrypted { "E2EE" } else { "Plain" };

                let (btn_label, is_busy) = match &dl_status {
                    Some(AttachmentDownloadStatus::Downloading) => ("...", true),
                    Some(AttachmentDownloadStatus::Saved(_)) => ("SAVE", false),
                    Some(AttachmentDownloadStatus::Failed(_)) => ("RETRY", false),
                    None => ("SAVE", false),
                };

                let status_note = match (&dl_status, &audio_err) {
                    (_, Some(err)) => Some(format!("Audio error: {err}")),
                    (Some(AttachmentDownloadStatus::Saved(name)), None) => {
                        Some(format!("Saved: {name}"))
                    }
                    (Some(AttachmentDownloadStatus::Failed(err)), None) => {
                        Some(format!("Error: {err}"))
                    }
                    _ => None,
                };

                if is_audio {
                    let room_id_play = msg.room_id.clone();
                    let event_id_play = msg.event_id.clone();
                    let is_active_audio = active_audio.is_some();
                    let is_playing = active_audio.as_ref().is_some_and(|a| a.is_playing);
                    let pos_ms = active_audio.as_ref().map_or(0, |a| a.position_ms);
                    let dur_ms = active_audio.as_ref().map_or(0, |a| a.duration_ms);
                    let progress_ratio = if dur_ms > 0 {
                        (pos_ms as f32 / dur_ms as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let play_label = if is_audio_pending {
                        "..."
                    } else if is_playing {
                        "PAUSE"
                    } else {
                        "PLAY"
                    };

                    div()
                        .w_full()
                        .max_w(px(if compact_width { 300.0 } else { 440.0 }))
                        .p(px(spacing::SPACE_2))
                        .bg(mono_rgb(palette::BG_ELEVATED))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .rounded(px(0.0))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "aud-play-{scope_prefix}-{}",
                                            msg.event_id
                                        )))
                                        .px(px(spacing::SPACE_2))
                                        .py(px(spacing::SPACE_MICRO))
                                        .rounded(px(0.0))
                                        .border_1()
                                        .border_color(mono_rgb(palette::BORDER_STRONG))
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .font_weight(FontWeight::BOLD)
                                        .cursor_pointer()
                                        .when(is_playing, |btn| {
                                            btn.bg(mono_rgb(palette::PURE_WHITE))
                                                .text_color(mono_rgb(palette::INVERT_FG))
                                        })
                                        .when(!is_playing, |btn| {
                                            btn.bg(mono_rgb(palette::BG_BASE))
                                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                                .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                                        })
                                        .when(!is_audio_pending, |btn| {
                                            btn.on_click(cx.listener(move |this, _, _, cx| {
                                                this.toggle_audio_attachment_playback(
                                                    room_id_play.clone(),
                                                    event_id_play.clone(),
                                                    cx,
                                                );
                                            }))
                                        })
                                        .child(play_label),
                                )
                                .when(is_active_audio || is_audio_pending, |row| {
                                    row.child(
                                        mono_ghost_button(
                                            SharedString::from(format!(
                                                "aud-stop-{scope_prefix}-{}",
                                                msg.event_id
                                            )),
                                            "STOP",
                                        )
                                        .border_color(mono_rgb(palette::BORDER_STRONG))
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.stop_audio_attachment_playback(cx);
                                            }),
                                        ),
                                    )
                                })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                        .child(SharedString::from(meta.filename.clone())),
                                )
                                .child(
                                    mono_ghost_button(
                                        SharedString::from(format!(
                                            "dl-att-{scope_prefix}-{}",
                                            msg.event_id
                                        )),
                                        btn_label,
                                    )
                                    .border_color(mono_rgb(palette::BORDER_STRONG))
                                    .when(!is_busy, |btn| {
                                        btn.on_click(cx.listener(move |this, _, _, cx| {
                                            this.request_attachment_save(
                                                room_id_dl.clone(),
                                                event_id_dl.clone(),
                                                filename_dl.clone(),
                                                cx,
                                            );
                                        }))
                                    }),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(64.0))
                                        .h(px(6.0))
                                        .bg(mono_rgb(palette::BG_VOID))
                                        .border_1()
                                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                        .rounded(px(0.0))
                                        .child(
                                            div()
                                                .h_full()
                                                .bg(mono_rgb(palette::PURE_WHITE))
                                                .w(gpui::relative(progress_ratio)),
                                        ),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                        .child(SharedString::from(format!(
                                            "{} / {}",
                                            format_media_duration_ms(pos_ms),
                                            format_media_duration_ms(dur_ms),
                                        ))),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child(SharedString::from(format!(
                                            "{enc_tag}{size_label} · {}",
                                            meta.mime_type
                                        ))),
                                ),
                        )
                        .when_some(status_note, |col, note| {
                            col.child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child(SharedString::from(note)),
                            )
                        })
                        .into_any_element()
                } else {
                    let preview_el = if is_image {
                        shell.request_private_image_preview(&msg.room_id, &msg.event_id);
                        let cache_key = private_asset_key(&msg.room_id, &msg.event_id);
                        let (max_w, max_h) = if compact_width {
                            (260.0, 200.0)
                        } else {
                            (420.0, 320.0)
                        };
                        let (pw, ph) = clamp_preview_box(
                            meta.width,
                            meta.height,
                            max_w,
                            max_h,
                            240.0_f32.min(max_w),
                            160.0_f32.min(max_h),
                        );
                        let (el, rendered_w) = match shell.private_image_assets.lookup(&cache_key) {
                            MediaAssetView::Ready(render_img) => {
                                let placeholder = render_img.clone();
                                let room_for_lb = msg.room_id.clone();
                                let event_for_lb = msg.event_id.clone();
                                let filename_for_lb = meta.filename.clone();
                                let dims_for_lb = meta.width.zip(meta.height);
                                (
                                    div()
                                        .id(SharedString::from(format!(
                                            "priv-img-btn-{scope_prefix}-{}",
                                            msg.event_id
                                        )))
                                        .self_start()
                                        .cursor_pointer()
                                        .p(px(spacing::SPACE_MICRO))
                                        .bg(mono_rgb(palette::BG_VOID))
                                        .border_1()
                                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                        .hover(|s| s.border_color(mono_rgb(palette::BORDER_STRONG)))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_lightbox(
                                                LightboxMediaSource::PrivateAttachment {
                                                    room_id: room_for_lb.clone(),
                                                    event_id: event_for_lb.clone(),
                                                },
                                                filename_for_lb.clone(),
                                                dims_for_lb,
                                                Some(placeholder.clone()),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child(
                                            img(ImageSource::Render(render_img.clone()))
                                                .id(SharedString::from(format!(
                                                    "priv-img-{scope_prefix}-{}",
                                                    msg.event_id
                                                )))
                                                .max_w(px(max_w))
                                                .max_h(px(max_h))
                                                .w(px(pw))
                                                .h(px(ph))
                                                .object_fit(ObjectFit::Contain),
                                        )
                                        .into_any_element(),
                                    pw + MEDIA_FRAME_CHROME_PX,
                                )
                            }
                            MediaAssetView::Failed(reason) => (
                                div()
                                    .px(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child(SharedString::from(format!(
                                        "Preview unavailable: {reason}"
                                    )))
                                    .into_any_element(),
                                pw + MEDIA_FRAME_CHROME_PX,
                            ),
                            MediaAssetView::Absent | MediaAssetView::Loading => (
                                div()
                                    .w(px(pw.min(240.0)))
                                    .h(px(ph.min(120.0)))
                                    .bg(mono_rgb(palette::BG_VOID))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child("Decrypting preview...")
                                    .into_any_element(),
                                pw.min(240.0) + 2.0,
                            ),
                        };
                        media_rendered_width_px = Some(rendered_w);
                        Some(el)
                    } else {
                        None
                    };

                    div()
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_1))
                        .children(preview_el)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .flex_wrap()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                        .child(SharedString::from(format!(
                                            "{} · {enc_tag}{size_label}{dims_label}",
                                            meta.filename
                                        ))),
                                )
                                .child(
                                    mono_ghost_button(
                                        SharedString::from(format!(
                                            "dl-att-{scope_prefix}-{}",
                                            msg.event_id
                                        )),
                                        btn_label,
                                    )
                                    .border_color(mono_rgb(palette::BORDER_STRONG))
                                    .when(!is_busy, |btn| {
                                        btn.on_click(cx.listener(move |this, _, _, cx| {
                                            this.request_attachment_save(
                                                room_id_dl.clone(),
                                                event_id_dl.clone(),
                                                filename_dl.clone(),
                                                cx,
                                            );
                                        }))
                                    }),
                                ),
                        )
                        .when_some(status_note, |col, note| {
                            col.child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child(SharedString::from(note)),
                            )
                        })
                        .into_any_element()
                }
            }
            TimelinePayload::UnableToDecrypt { .. } => {
                let can_retry = can_retry_decryption_for_message(msg);
                let retry_room_id = msg.room_id.clone();
                let retry_event_id = msg.event_id.clone();
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(typography::FONT_UI_SANS)
                            .text_size(px(typography::TEXT_XS))
                            .italic()
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child("Encrypted message — unlock with Recovery Key"),
                    )
                    .when(can_retry, |row| {
                        let room_id = retry_room_id.clone();
                        let event_id = retry_event_id.clone();
                        row.child(
                            mono_ghost_button(
                                SharedString::from(format!(
                                    "utd-retry-{scope_prefix}-{}",
                                    msg.event_id
                                )),
                                "[RETRY DECRYPTION]",
                            )
                            .flex_shrink_0()
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.dispatch(CoreCommand::RetryMessageDecryption {
                                        room_id: room_id.clone(),
                                        event_id: event_id.clone(),
                                    });
                                    cx.notify();
                                },
                            )),
                        )
                    })
                    .when(recovery_incomplete, |row| {
                        row.child(
                            mono_inline_action(
                                SharedString::from(format!(
                                    "utd-unlock-{scope_prefix}-{}",
                                    msg.event_id
                                )),
                                "Unlock",
                            )
                            .flex_shrink_0()
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.open_account_recovery_settings(window, cx);
                                },
                            )),
                        )
                    })
                    .into_any_element()
            }
            TimelinePayload::Redacted => div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_XS))
                .text_color(mono_rgb(palette::TEXT_MUTED))
                .child("Message deleted")
                .into_any_element(),
        }
    };

    let mut reaction_pills: Vec<AnyElement> = Vec::with_capacity(msg.reactions.len());
    for (idx, group) in msg.reactions.iter().enumerate() {
        let room_id_rx = msg.room_id.clone();
        let target_id_rx = msg.event_id.clone();
        let key_rx = group.key.clone();
        let is_own = own_user_id.is_some_and(|me| group.senders.contains(me));

        let custom_mxc = if let Some(sc) = group
            .key
            .strip_prefix(':')
            .and_then(|s| s.strip_suffix(':'))
        {
            resolved_packs
                .emoticons
                .get(sc)
                .map(|r| (sc.to_owned(), r.entry.mxc_uri.clone()))
        } else if group.key.starts_with("mxc://") {
            Some(("emoji".to_owned(), group.key.clone()))
        } else {
            None
        };

        let (bg, fg, border) = if is_own {
            (
                palette::PURE_WHITE,
                palette::INVERT_FG,
                palette::BORDER_BRIGHT,
            )
        } else {
            (
                palette::BG_ELEVATED,
                palette::TEXT_SECONDARY,
                palette::BORDER_SUBTLE,
            )
        };

        if let Some((sc, mxc_uri)) = custom_mxc {
            let img_el = render_mxc_image_box(
                shell,
                SharedString::from(format!("rx-img-{scope_prefix}-{}-{idx}", msg.event_id)),
                &mxc_uri,
                &sc,
                16.0,
                16.0,
                false,
            );
            reaction_pills.push(
                div()
                    .id(SharedString::from(format!(
                        "rx-{scope_prefix}-{}-{idx}",
                        msg.event_id
                    )))
                    .cursor_pointer()
                    .px(px(6.0))
                    .py(px(spacing::SPACE_MICRO))
                    .bg(mono_rgb(bg))
                    .border_1()
                    .border_color(mono_rgb(border))
                    .hover(|s| s.border_color(mono_rgb(palette::BORDER_STRONG)))
                    .flex()
                    .items_center()
                    .gap(px(spacing::SPACE_1))
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.dispatch(CoreCommand::ToggleReaction {
                            room_id: room_id_rx.clone(),
                            target_event_id: target_id_rx.clone(),
                            key: key_rx.clone(),
                        });
                    }))
                    .child(img_el)
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(fg))
                            .child(SharedString::from(group.senders.len().to_string())),
                    )
                    .into_any_element(),
            );
        } else {
            let label = format!("{} {}", group.key, group.senders.len());
            reaction_pills.push(
                div()
                    .id(SharedString::from(format!(
                        "rx-{scope_prefix}-{}-{idx}",
                        msg.event_id
                    )))
                    .cursor_pointer()
                    .px(px(6.0))
                    .py(px(spacing::SPACE_MICRO))
                    .bg(mono_rgb(bg))
                    .border_1()
                    .border_color(mono_rgb(border))
                    .hover(|s| s.border_color(mono_rgb(palette::BORDER_STRONG)))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .text_color(mono_rgb(fg))
                    .when(is_own, |el| el.font_weight(FontWeight::BOLD))
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.dispatch(CoreCommand::ToggleReaction {
                            room_id: room_id_rx.clone(),
                            target_event_id: target_id_rx.clone(),
                            key: key_rx.clone(),
                        });
                    }))
                    .child(SharedString::from(label))
                    .into_any_element(),
            );
        }
    }

    let quick_picker_popover = if is_reaction_picker_open {
        let query = shell
            .reaction_picker_filter
            .read(cx)
            .text()
            .trim()
            .to_ascii_lowercase();
        let quick_unicode_keys = ["👍", "👎", "❤️", "🔥", "😂", "👀", "✅", "🎉"];
        let unicode_candidates: Vec<&'static str> = if query.is_empty() {
            quick_unicode_keys.to_vec()
        } else {
            filter_standard_emojis(&query)
                .into_iter()
                .flat_map(|(_, items)| items.into_iter().map(|e| e.emoji))
                .take(16)
                .collect()
        };

        let mut unicode_btns = Vec::with_capacity(unicode_candidates.len());
        for (u_idx, u_key) in unicode_candidates.iter().enumerate() {
            let r_id = msg.room_id.clone();
            let e_id = msg.event_id.clone();
            let key_str = (*u_key).to_owned();
            unicode_btns.push(
                mono_ghost_button(
                    SharedString::from(format!("qr-u-{scope_prefix}-{}-{u_idx}", msg.event_id)),
                    *u_key,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.pick_quick_reaction(r_id.clone(), e_id.clone(), key_str.clone(), cx);
                }))
                .into_any_element(),
            );
        }

        let matching_custom: Vec<(String, String)> = resolved_packs
            .emoticons
            .iter()
            .filter(|(sc, _)| query.is_empty() || sc.to_ascii_lowercase().contains(&query))
            .take(16)
            .map(|(sc, entry)| (sc.clone(), entry.entry.mxc_uri.clone()))
            .collect();

        let mut custom_btns = Vec::with_capacity(matching_custom.len());
        for (c_idx, (sc, mxc_uri)) in matching_custom.into_iter().enumerate() {
            let r_id = msg.room_id.clone();
            let e_id = msg.event_id.clone();
            let react_key = format!(":{sc}:");
            let img_el = render_mxc_image_box(
                shell,
                SharedString::from(format!("qr-cimg-{scope_prefix}-{}-{c_idx}", msg.event_id)),
                &mxc_uri,
                &sc,
                18.0,
                18.0,
                false,
            );
            custom_btns.push(
                div()
                    .id(SharedString::from(format!(
                        "qr-c-{scope_prefix}-{}-{c_idx}",
                        msg.event_id
                    )))
                    .cursor_pointer()
                    .px(px(spacing::SPACE_1))
                    .py(px(spacing::SPACE_MICRO))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .hover(|s| {
                        s.bg(mono_rgb(palette::BG_HOVER))
                            .border_color(mono_rgb(palette::BORDER_STRONG))
                    })
                    .flex()
                    .items_center()
                    .gap(px(spacing::SPACE_1))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.pick_quick_reaction(r_id.clone(), e_id.clone(), react_key.clone(), cx);
                    }))
                    .child(img_el)
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child(SharedString::from(format!(":{sc}:"))),
                    )
                    .into_any_element(),
            );
        }

        let no_matches = unicode_btns.is_empty() && custom_btns.is_empty();

        Some(
            div()
                .w_full()
                .mt(px(spacing::SPACE_1))
                .flex()
                .justify_end()
                .child(
                    div()
                        .id(SharedString::from(format!(
                            "qr-popover-{scope_prefix}-{}",
                            msg.event_id
                        )))
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .when(!compact_width, |el| el.w(px(320.0)))
                        .when(compact_width, |el| el.w_full().max_w(px(320.0)))
                        .p(px(spacing::SPACE_2))
                        .bg(mono_rgb(palette::BG_ELEVATED))
                        .border_2()
                        .border_color(mono_rgb(palette::BORDER_BRIGHT))
                        .shadow(tactile_hard_shadow(palette::BORDER_STRONG))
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
                                        .flex_1()
                                        .min_w_0()
                                        .child(shell.reaction_picker_filter.clone()),
                                )
                                .child(
                                    mono_ghost_button(
                                        SharedString::from(format!(
                                            "qr-close-{scope_prefix}-{}",
                                            msg.event_id
                                        )),
                                        "Esc",
                                    )
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.close_reaction_picker(cx);
                                        },
                                    )),
                                ),
                        )
                        .when(!unicode_btns.is_empty(), |box_el| {
                            box_el.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap(px(spacing::SPACE_1))
                                    .children(unicode_btns),
                            )
                        })
                        .when(!custom_btns.is_empty(), |box_el| {
                            box_el.child(
                                div()
                                    .pt(px(spacing::SPACE_1))
                                    .border_t_1()
                                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                    .flex()
                                    .flex_wrap()
                                    .gap(px(spacing::SPACE_1))
                                    .children(custom_btns),
                            )
                        })
                        .when(no_matches, |box_el| {
                            box_el.child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child("No matching reactions"),
                            )
                        }),
                ),
        )
    } else {
        None
    };

    let thread_chip = if !in_thread_drawer {
        msg.thread_summary.as_ref().map(|summary| {
            let root_id = summary.root_event_id.clone();
            let noun = if summary.reply_count == 1 {
                "reply"
            } else {
                "replies"
            };
            mono_ghost_button(
                SharedString::from(format!("thread-open-{}", msg.event_id)),
                format!("Thread · {} {noun} →", summary.reply_count),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_thread(root_id.clone(), cx);
                this.thread_composer_input
                    .update(cx, |input, cx| input.focus(window, cx));
            }))
        })
    } else {
        None
    };

    let can_interact = !matches!(
        msg.payload,
        TimelinePayload::Redacted | TimelinePayload::UnableToDecrypt { .. }
    ) && !matches!(msg.delivery, DeliveryState::Sending { .. });
    let can_edit_own =
        can_interact && is_own_message && matches!(msg.payload, TimelinePayload::Text { .. });
    let can_redact_own = can_interact && is_own_message;

    let edit_initial_body = match &msg.payload {
        TimelinePayload::Text { body, .. } => body.clone(),
        _ => String::new(),
    };

    let ev_for_reply = msg.event_id.clone();
    let ev_for_thread = msg.event_id.clone();
    let room_for_edit = msg.room_id.clone();
    let ev_for_edit = msg.event_id.clone();
    let room_for_redact_arm = msg.room_id.clone();
    let ev_for_redact_arm = msg.event_id.clone();
    let room_for_redact_confirm = msg.room_id.clone();
    let ev_for_redact_confirm = msg.event_id.clone();
    let room_for_react = msg.room_id.clone();
    let ev_for_react = msg.event_id.clone();
    let room_for_pin = msg.room_id.clone();
    let ev_for_pin = msg.event_id.clone();
    let copyable_text = extract_copyable_message_text(msg);
    let copy_text_key = format!("copy-txt-{scope_prefix}-{}", msg.event_id);
    let copy_link_key = format!("copy-lnk-{scope_prefix}-{}", msg.event_id);
    let can_copy_permalink = msg.event_id.starts_with('$');
    let room_for_link = msg.room_id.clone();
    let ev_for_link = msg.event_id.clone();

    let is_continuation = grouping == TimelineRowGrouping::Continuation;
    let show_header = !is_continuation;
    let row_group = SharedString::from(format!("row-grp-{scope_prefix}-{}", msg.event_id));
    let time_label = SharedString::from(short_hhmm(&msg.formatted_time).to_owned());
    let pin_action_bar = is_confirming_redact || is_reaction_picker_open;
    let sender_display = msg.display_sender();
    let sender_initials = derive_monogram_initials(&sender_display);
    let sender_for_avatar = msg.sender.clone();
    let display_for_avatar = sender_display.clone();
    let sender_for_name = msg.sender.clone();
    let display_for_name = sender_display.clone();

    let mut row = div()
        .id(SharedString::from(format!(
            "msg-row-{scope_prefix}-{}",
            msg.event_id
        )))
        .relative()
        .group(row_group.clone())
        .w_full()
        .min_w_0()
        .min_h(px(24.0))
        .px(px(spacing::SPACE_2))
        .when(is_highlighted, |el| {
            el.bg(mono_rgb(palette::BG_HOVER))
                .border_l_2()
                .border_t_1()
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_BRIGHT))
        })
        .when(!is_highlighted, |el| {
            el.hover(|s| s.bg(mono_rgb(palette::BG_ELEVATED)))
        });

    row = match grouping {
        TimelineRowGrouping::FirstRow => row.pt(px(spacing::SPACE_1)).pb(px(spacing::SPACE_MICRO)),
        TimelineRowGrouping::GroupStart => {
            if date_divider.is_some() {
                row.pt(px(spacing::SPACE_1)).pb(px(spacing::SPACE_MICRO))
            } else {
                row.pt(px(spacing::SPACE_3)).pb(px(spacing::SPACE_MICRO))
            }
        }
        TimelineRowGrouping::Continuation => row.py(px(spacing::SPACE_MICRO)),
    };

    let sender_avatar_url =
        resolve_sender_avatar_url(shell.state(), &msg.room_id, &msg.sender).map(str::to_owned);
    let gutter = if show_header {
        div()
            .w(px(spacing::TIMESTAMP_GUTTER_WIDTH))
            .flex_shrink_0()
            .pt(px(spacing::SPACE_MICRO))
            .pr(px(spacing::SPACE_3))
            .flex()
            .justify_end()
            .child(
                div()
                    .id(SharedString::from(format!(
                        "msg-avatar-{scope_prefix}-{}",
                        msg.event_id
                    )))
                    .cursor_pointer()
                    .hover(|s| s.opacity(0.85))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_user_profile(
                            sender_for_avatar.clone(),
                            Some(display_for_avatar.clone()),
                            window,
                            cx,
                        );
                    }))
                    .child(render_avatar_or_monogram(
                        shell,
                        SharedString::from(format!(
                            "msg-avatar-img-{scope_prefix}-{}",
                            msg.event_id
                        )),
                        sender_avatar_url.as_deref(),
                        &sender_initials,
                        28.0,
                    )),
            )
            .into_any_element()
    } else {
        div()
            .w(px(spacing::TIMESTAMP_GUTTER_WIDTH))
            .flex_shrink_0()
            .pt(px(spacing::SPACE_MICRO))
            .pr(px(spacing::SPACE_3))
            .flex()
            .justify_end()
            .opacity(0.0)
            .group_hover(row_group.clone(), |s| s.opacity(1.0))
            .font_family(typography::FONT_TABULAR_MONO)
            .text_size(px(typography::TEXT_2XS))
            .text_color(mono_rgb(palette::TEXT_MUTED))
            .child(time_label.clone())
            .into_any_element()
    };

    let mut content_col = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_MICRO))
        .children(reply_banner);

    if show_header {
        content_col = content_col.child(
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap(px(spacing::SPACE_2))
                .min_w_0()
                .child(
                    div()
                        .id(SharedString::from(format!(
                            "msg-sender-{scope_prefix}-{}",
                            msg.event_id
                        )))
                        .cursor_pointer()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_SM))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .hover(|s| s.text_color(mono_rgb(palette::TEXT_SECONDARY)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_user_profile(
                                sender_for_name.clone(),
                                Some(display_for_name.clone()),
                                window,
                                cx,
                            );
                        }))
                        .child(SharedString::from(sender_display)),
                )
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child(time_label),
                )
                .when(
                    msg.is_edited && !matches!(msg.payload, TimelinePayload::Redacted),
                    |hdr| {
                        hdr.child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child("(edited)"),
                        )
                    },
                )
                .when(
                    is_pinned && !matches!(msg.payload, TimelinePayload::Redacted),
                    |hdr| {
                        hdr.child(
                            div()
                                .px(px(spacing::SPACE_1))
                                .border_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child("PINNED"),
                        )
                    },
                )
                .when_some(delivery_suffix, |hdr, tag| {
                    hdr.child(render_delivery_status_with_actions(
                        tag,
                        show_failed_actions,
                        scope_prefix,
                        &msg.room_id,
                        &msg.event_id,
                        cx,
                    ))
                }),
        );
    }

    content_col = content_col.child(body_el);

    if is_continuation
        && ((msg.is_edited && !matches!(msg.payload, TimelinePayload::Redacted))
            || (is_pinned && !matches!(msg.payload, TimelinePayload::Redacted))
            || delivery_suffix.is_some())
    {
        content_col = content_col.child(
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap(px(spacing::SPACE_2))
                .when(
                    msg.is_edited && !matches!(msg.payload, TimelinePayload::Redacted),
                    |meta| {
                        meta.child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child("(edited)"),
                        )
                    },
                )
                .when(
                    is_pinned && !matches!(msg.payload, TimelinePayload::Redacted),
                    |meta| {
                        meta.child(
                            div()
                                .px(px(spacing::SPACE_1))
                                .border_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child("PINNED"),
                        )
                    },
                )
                .when_some(delivery_suffix, |meta, tag| {
                    meta.child(render_delivery_status_with_actions(
                        tag,
                        show_failed_actions,
                        scope_prefix,
                        &msg.room_id,
                        &msg.event_id,
                        cx,
                    ))
                }),
        );
    }

    let receipt_summary = if !in_thread_drawer {
        shell
            .state()
            .room_read_state_for(&msg.room_id)
            .and_then(|rs| rs.receipts_by_event.get(&msg.event_id))
            .and_then(|users| format_read_receipts_summary(users))
    } else {
        None
    };

    content_col = content_col
        .children(quick_picker_popover)
        .when(!reaction_pills.is_empty() || thread_chip.is_some(), |col| {
            col.child(
                div()
                    .pt(px(spacing::SPACE_MICRO))
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(px(spacing::SPACE_1))
                    .children(reaction_pills)
                    .children(thread_chip),
            )
        })
        .when_some(receipt_summary, |col, summary| {
            col.child(
                div()
                    .pt(px(spacing::SPACE_MICRO))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child(SharedString::from(summary)),
            )
        });

    let mut action_labels: Vec<&str> = Vec::with_capacity(8);
    if !in_thread_drawer {
        action_labels.push("Reply");
        action_labels.push("Thread");
    }
    action_labels.push("React");
    if copyable_text.is_some() {
        action_labels.push(
            if copied_feedback_key.as_deref() == Some(copy_text_key.as_str()) {
                "Copied"
            } else {
                "Copy"
            },
        );
    }
    if can_copy_permalink {
        action_labels.push(
            if copied_feedback_key.as_deref() == Some(copy_link_key.as_str()) {
                "Copied"
            } else {
                "Link"
            },
        );
    }
    if let Some(currently_pinned) = pin_toggle_state {
        action_labels.push(if currently_pinned { "Unpin" } else { "Pin" });
    }
    if can_edit_own && !is_inline_editing {
        action_labels.push("Edit");
    }
    if can_redact_own && !is_confirming_redact {
        action_labels.push("Del");
    } else if can_redact_own && is_confirming_redact {
        action_labels.push("Confirm Delete");
        action_labels.push("Cancel");
    }
    let media_anchor = media_rendered_width_px.map(|media_w| {
        let bar_w = estimate_action_bar_width_px(&action_labels);
        compute_media_hover_bar_anchor(media_w, bar_w, available_content_width_px, compact_width)
    });

    // Hide the top-right hover action bar completely while the row is in inline-edit mode.
    let action_bar = if can_interact && !is_inline_editing {
        let bar = div()
            .id(SharedString::from(format!(
                "row-actions-{scope_prefix}-{}",
                msg.event_id
            )))
            .absolute()
            .map(|el| match media_anchor {
                Some(MediaHoverBarAnchor::LeftAligned { left_px }) => {
                    el.top(px(0.0)).left(px(left_px))
                }
                Some(MediaHoverBarAnchor::RightInsideContent { right_px }) => {
                    el.top(px(0.0)).right(px(right_px))
                }
                None => el.top(px(spacing::SPACE_MICRO)).right(px(spacing::SPACE_2)),
            })
            .bg(mono_rgb(palette::BG_ELEVATED))
            .border_1()
            .border_color(mono_rgb(palette::BORDER_SUBTLE))
            .flex()
            .items_center()
            .when(!pin_action_bar, |el| {
                el.opacity(0.0).group_hover(row_group, |s| s.opacity(1.0))
            })
            .when(!in_thread_drawer, |actions| {
                actions
                    .child(
                        mono_inline_action(
                            format!("act-reply-{scope_prefix}-{}", msg.event_id),
                            "Reply",
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.set_main_reply_target(Some(ev_for_reply.clone()), cx);
                                this.composer_input
                                    .update(cx, |input, cx| input.focus(window, cx));
                            },
                        )),
                    )
                    .child(
                        mono_inline_action(
                            format!("act-thread-{scope_prefix}-{}", msg.event_id),
                            "Thread",
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.open_thread(ev_for_thread.clone(), cx);
                                this.thread_composer_input
                                    .update(cx, |input, cx| input.focus(window, cx));
                            },
                        )),
                    )
            })
            .child(
                mono_inline_action(
                    format!("act-react-{scope_prefix}-{}", msg.event_id),
                    "React",
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.toggle_reaction_picker(
                        room_for_react.clone(),
                        ev_for_react.clone(),
                        window,
                        cx,
                    );
                })),
            )
            .when_some(copyable_text, |actions, text_to_copy| {
                let label = if copied_feedback_key.as_deref() == Some(copy_text_key.as_str()) {
                    "Copied"
                } else {
                    "Copy"
                };
                let fb_key = copy_text_key.clone();
                actions.child(
                    mono_inline_action(format!("act-copy-{scope_prefix}-{}", msg.event_id), label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.copy_to_clipboard_with_feedback(
                                fb_key.clone(),
                                text_to_copy.clone(),
                                cx,
                            );
                        })),
                )
            })
            .when(can_copy_permalink, |actions| {
                let label = if copied_feedback_key.as_deref() == Some(copy_link_key.as_str()) {
                    "Copied"
                } else {
                    "Link"
                };
                let fb_key = copy_link_key.clone();
                let room_id = room_for_link.clone();
                let event_id = ev_for_link.clone();
                actions.child(
                    mono_inline_action(format!("act-link-{scope_prefix}-{}", msg.event_id), label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let url = build_matrix_permalink(&room_id, &event_id);
                            this.copy_to_clipboard_with_feedback(fb_key.clone(), url, cx);
                        })),
                )
            })
            .when_some(pin_toggle_state, |actions, currently_pinned| {
                let label = if currently_pinned { "Unpin" } else { "Pin" };
                let room_id = room_for_pin.clone();
                let event_id = ev_for_pin.clone();
                actions.child(
                    mono_inline_action(format!("act-pin-{scope_prefix}-{}", msg.event_id), label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if currently_pinned {
                                this.dispatch(CoreCommand::UnpinMessage {
                                    room_id: room_id.clone(),
                                    event_id: event_id.clone(),
                                });
                            } else {
                                this.dispatch(CoreCommand::PinMessage {
                                    room_id: room_id.clone(),
                                    event_id: event_id.clone(),
                                });
                            }
                            cx.notify();
                        })),
                )
            })
            .when(can_edit_own && !is_inline_editing, |actions| {
                actions.child(
                    mono_inline_action(format!("act-edit-{scope_prefix}-{}", msg.event_id), "Edit")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.begin_inline_edit(
                                room_for_edit.clone(),
                                ev_for_edit.clone(),
                                edit_initial_body.clone(),
                                window,
                                cx,
                            );
                        })),
                )
            })
            .when(can_redact_own && !is_confirming_redact, |actions| {
                actions.child(
                    mono_inline_action(format!("act-del-{scope_prefix}-{}", msg.event_id), "Del")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.arm_redact_confirmation(
                                room_for_redact_arm.clone(),
                                ev_for_redact_arm.clone(),
                                cx,
                            );
                        })),
                )
            })
            .when(can_redact_own && is_confirming_redact, |actions| {
                actions
                    .child(
                        mono_cta_button(
                            SharedString::from(format!("act-cdel-{scope_prefix}-{}", msg.event_id)),
                            "Confirm Delete",
                            true,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.confirm_redact(
                                room_for_redact_confirm.clone(),
                                ev_for_redact_confirm.clone(),
                                cx,
                            );
                        })),
                    )
                    .child(
                        mono_inline_action(
                            format!("act-xdel-{scope_prefix}-{}", msg.event_id),
                            "Cancel",
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.cancel_redact_confirmation(cx);
                        })),
                    )
            });
        Some(bar)
    } else {
        None
    };

    let (media_action_bar, row_action_bar) = if media_anchor.is_some() {
        (action_bar, None)
    } else {
        (None, action_bar)
    };
    let row_el = row
        .child(
            div()
                .flex()
                .items_start()
                .w_full()
                .min_w_0()
                .child(gutter)
                .child(
                    content_col
                        .when(media_anchor.is_some(), |col| col.relative())
                        .children(media_action_bar),
                ),
        )
        .children(row_action_bar)
        .into_any_element();

    let mut wrapped = row_el;

    if show_unread_divider && !in_thread_drawer {
        let room_id_mark = msg.room_id.clone();
        let unread_el = div()
            .w_full()
            .px(px(spacing::SPACE_2))
            .py(px(spacing::SPACE_2))
            .flex()
            .items_center()
            .gap(px(spacing::SPACE_2))
            .child(
                div()
                    .flex_1()
                    .h(px(borders::HAIRLINE_DIVIDER))
                    .bg(mono_rgb(palette::BORDER_BRIGHT)),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .px(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_MICRO))
                    .bg(mono_rgb(palette::PURE_WHITE))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .font_weight(FontWeight::BOLD)
                    .text_color(mono_rgb(palette::INVERT_FG))
                    .child("NEW MESSAGES"),
            )
            .child(
                mono_ghost_button(
                    SharedString::from(format!("unread-mark-read-{}", msg.event_id)),
                    "[MARK AS READ]",
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.mark_room_as_read(room_id_mark.clone(), None, cx);
                })),
            )
            .child(
                div()
                    .flex_1()
                    .h(px(borders::HAIRLINE_DIVIDER))
                    .bg(mono_rgb(palette::BORDER_BRIGHT)),
            );

        wrapped = div()
            .w_full()
            .flex()
            .flex_col()
            .child(unread_el)
            .child(wrapped)
            .into_any_element();
    }

    if let Some(divider_label) = date_divider {
        div()
            .w_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .px(px(spacing::SPACE_2))
                    .pt(px(spacing::SPACE_3))
                    .pb(px(spacing::SPACE_2))
                    .flex()
                    .items_center()
                    .gap(px(spacing::SPACE_3))
                    .child(
                        div()
                            .flex_1()
                            .h(px(borders::HAIRLINE_DIVIDER))
                            .bg(mono_rgb(palette::BORDER_SUBTLE)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(SharedString::from(divider_label.to_owned())),
                    )
                    .child(
                        div()
                            .flex_1()
                            .h(px(borders::HAIRLINE_DIVIDER))
                            .bg(mono_rgb(palette::BORDER_SUBTLE)),
                    ),
            )
            .child(wrapped)
            .into_any_element()
    } else {
        wrapped
    }
}

fn clamp_preview_box(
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

fn clamp_sticker_box(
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
    shell: &RatrixShell,
    id_prefix: &'static str,
    vis: CallUiVisibility,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state();
    let rtc = shell.rtc_state();
    let mic_muted = rtc.mic_muted;
    let deafened = rtc.deafened;
    let call_active = rtc.connection.is_active();
    let is_sharing = rtc.active_screenshare.is_some();
    let active_call_room_id = rtc.active_room_id.clone();
    let call_room_label = resolve_call_room_display_name(state, active_call_room_id.as_deref());
    let dock_status_label = docked_voice_status_label(&rtc.connection);
    let rtt_label = rtc
        .telemetry
        .rtt_ms
        .map_or_else(|| "--ms".to_owned(), |ms| format!("{ms}ms"));
    let voice_details_open = shell.voice_details_popover.is_some();
    let own_mxid = state.auth.user_id().map(str::to_owned);
    let handle_str = own_mxid
        .as_deref()
        .and_then(|uid| {
            state
                .known_display_name_for_sender(&state.active_room_id, uid)
                .or_else(|| Some(ratrix_core::mxid_localpart(uid).to_owned()))
        })
        .unwrap_or_else(|| "local".to_owned());
    let own_initials = derive_monogram_initials(&handle_str);
    let profile_mxid = own_mxid.clone();
    let profile_name = handle_str.clone();

    let mic_label = if mic_muted { "Muted" } else { "Mic" };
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
                                        call_connection_semantic_hue(&rtc.connection)
                                            .map(|hue| semantic_rgb(semantic::tone(hue).fg))
                                            .unwrap_or_else(|| mono_rgb(palette::TEXT_MUTED)),
                                    )
                                    .child(dock_status_label),
                            )
                            .child({
                                let quality_hue = classify_call_quality(
                                    rtc.telemetry.rtt_ms,
                                    rtc.telemetry.packet_loss_pct,
                                )
                                .semantic_hue();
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
                                        .hover(|s| s.bg(mono_rgb(palette::TEXT_PRIMARY)))
                                        .active(|s| {
                                            s.bg(mono_rgb(palette::TEXT_SECONDARY))
                                                .border_color(mono_rgb(palette::TEXT_SECONDARY))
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
                                share_audio_toggle_label(rtc.local_screenshare_audio_active),
                                rtc.local_screenshare_audio_active,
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
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .when_some(profile_mxid, |el, uid| {
                            el.cursor_pointer()
                                .hover(|s| s.opacity(0.85))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_user_profile(
                                        uid.clone(),
                                        Some(profile_name.clone()),
                                        window,
                                        cx,
                                    );
                                }))
                        })
                        .child(mono_avatar_tile(own_initials, 28.0))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child(SharedString::from(handle_str)),
                        ),
                )
                .when(vis.show_sidebar_mic_deafen, |row| {
                    row.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(spacing::SPACE_1))
                            .flex_shrink_0()
                            .child(
                                semantic_danger_toggle_button(
                                    SharedString::from(format!("{id_prefix}-mic-btn")),
                                    mic_label,
                                    mic_muted,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, _| {
                                        this.dispatch_rtc(RtcViewCommand::SetMicMuted(!mic_muted));
                                    },
                                )),
                            )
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

/// Renders the sharp `0px` monochrome `@mention` inline autocomplete popup above the main composer.
pub fn render_mention_autocomplete_popup(
    shell: &RatrixShell,
    target: PickerTarget,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    if target != PickerTarget::Main {
        return None;
    }
    let (_trigger, candidates) = shell.active_mention_autocomplete_candidates(target, cx)?;
    let selected_idx = shell
        .main_mention_autocomplete
        .selected_idx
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
        let initials = derive_monogram_initials(&cand.display_name);

        rows.push(
            div()
                .id(SharedString::from(format!("mention-ac-row-{idx}")))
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
                    this.accept_mention_autocomplete_candidate(idx, window, cx);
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

const ROOM_HEADER_ACTIONS_POPOVER_WIDTH: f32 = 228.0;
const ROOM_HEADER_ACTIONS_POPOVER_HEIGHT: f32 = 176.0;

/// Renders the root-level `[...]` Room Actions popover anchored to the active room header.
pub fn render_room_header_actions_popover(
    shell: &RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    let menu = shell.room_header_actions_menu.as_ref()?;
    let (raw_x, raw_y) = menu.anchor_pos;
    let viewport = window.viewport_size();
    let (x, y) = clamp_context_menu_position(
        raw_x - ROOM_HEADER_ACTIONS_POPOVER_WIDTH + 24.0,
        raw_y + 18.0,
        ROOM_HEADER_ACTIONS_POPOVER_WIDTH,
        ROOM_HEADER_ACTIONS_POPOVER_HEIGHT,
        f32::from(viewport.width),
        f32::from(viewport.height),
    );
    let target_room_id = menu.room_id.clone();
    let can_open_room_settings = !target_room_id.trim().is_empty()
        && !shell.state().active_room_id.trim().is_empty()
        && shell
            .state()
            .rooms
            .iter()
            .any(|r| r.id == target_room_id && !r.is_invited);
    let room_label = menu.room_label.clone();
    let is_direct = menu.is_direct;
    let confirm_leave = menu.confirm_leave;
    let leave_label = if is_direct {
        "[LEAVE DM]"
    } else {
        "[LEAVE ROOM]"
    };
    let confirm_prompt = if is_direct {
        "Leave this direct message?"
    } else {
        "Leave this room?"
    };

    Some(
        div()
            .id("room-header-actions-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close_room_header_actions_menu(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.close_room_header_actions_menu(cx);
                }),
            )
            .child(
                div()
                    .id("room-header-actions-popover")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(ROOM_HEADER_ACTIONS_POPOVER_WIDTH))
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .p(px(spacing::SPACE_1))
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_1))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down(MouseButton::Right, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_MICRO))
                            .border_b_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .truncate()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(SharedString::from(room_label)),
                    )
                    .when(can_open_room_settings && !confirm_leave, |panel| {
                        let room_id_for_read = target_room_id.clone();
                        let room_id_for_settings = target_room_id.clone();
                        panel
                            .child(
                                div()
                                    .id("room-header-actions-mark-read-btn")
                                    .cursor_pointer()
                                    .w_full()
                                    .px(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                    .hover(|s| {
                                        s.bg(mono_rgb(palette::BG_HOVER))
                                            .text_color(mono_rgb(palette::PURE_WHITE))
                                    })
                                    .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.mark_room_as_read(room_id_for_read.clone(), None, cx);
                                        this.close_room_header_actions_menu(cx);
                                    }))
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .font_weight(FontWeight::BOLD)
                                            .child("[MARK AS READ]"),
                                    ),
                            )
                            .child(
                                div()
                                    .id("room-header-actions-settings-btn")
                                    .cursor_pointer()
                                    .w_full()
                                    .px(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                    .hover(|s| {
                                        s.bg(mono_rgb(palette::BG_HOVER))
                                            .text_color(mono_rgb(palette::PURE_WHITE))
                                    })
                                    .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_room_settings_modal(
                                            room_id_for_settings.clone(),
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .font_weight(FontWeight::BOLD)
                                            .child("[ROOM SETTINGS]"),
                                    ),
                            )
                    })
                    .when(!confirm_leave, |panel| {
                        panel.child(
                            div()
                                .id("room-header-actions-leave-btn")
                                .cursor_pointer()
                                .w_full()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .hover(|s| {
                                    s.bg(mono_rgb(palette::BG_HOVER))
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                })
                                .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.request_room_header_actions_leave(cx);
                                }))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::BOLD)
                                        .child(leave_label),
                                ),
                        )
                    })
                    .when(confirm_leave, |panel| {
                        panel.child(
                            div()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_BASE))
                                .border_l_2()
                                .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .child(confirm_prompt),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_end()
                                        .gap(px(spacing::SPACE_1))
                                        .child(
                                            mono_cta_button(
                                                "room-header-actions-confirm-leave-btn",
                                                "[CONFIRM LEAVE]",
                                                true,
                                            )
                                            .shadow(Vec::new())
                                            .px(px(6.0))
                                            .py(px(2.0))
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.confirm_room_header_actions_leave(cx);
                                                }),
                                            ),
                                        )
                                        .child(
                                            mono_ghost_button(
                                                "room-header-actions-cancel-leave-btn",
                                                "[CANCEL]",
                                            )
                                            .px(px(6.0))
                                            .py(px(2.0))
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.cancel_room_header_actions_leave(cx);
                                                }),
                                            ),
                                        ),
                                ),
                        )
                    }),
            )
            .into_any_element(),
    )
}

const SPACE_HEADER_ACTIONS_POPOVER_WIDTH: f32 = 228.0;
const SPACE_HEADER_ACTIONS_POPOVER_HEIGHT: f32 = 156.0;

/// Renders the root-level `[*]` Space Actions popover anchored to the active Space header.
pub fn render_space_header_actions_popover(
    shell: &RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    let menu = shell.space_header_actions_menu.as_ref()?;
    let (raw_x, raw_y) = menu.anchor_pos;
    let viewport = window.viewport_size();
    let (x, y) = clamp_context_menu_position(
        raw_x - SPACE_HEADER_ACTIONS_POPOVER_WIDTH + 24.0,
        raw_y + 18.0,
        SPACE_HEADER_ACTIONS_POPOVER_WIDTH,
        SPACE_HEADER_ACTIONS_POPOVER_HEIGHT,
        f32::from(viewport.width),
        f32::from(viewport.height),
    );
    let target_space_id = menu.space_id.clone();
    let space_name = menu.space_name.clone();
    let can_create_channel =
        can_quick_create_channel(shell.state().space_settings_for(&target_space_id));
    let can_invite_people = crate::modals::space_invite_modal::can_invite_to_space(
        shell.state().room_members_for(&target_space_id),
    );
    let space_id_for_settings = target_space_id.clone();
    let space_id_for_invite = target_space_id.clone();
    let space_id_for_create = target_space_id;

    Some(
        div()
            .id("space-header-actions-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close_space_header_actions_menu(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.close_space_header_actions_menu(cx);
                }),
            )
            .child(
                div()
                    .id("space-header-actions-popover")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(SPACE_HEADER_ACTIONS_POPOVER_WIDTH))
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .p(px(spacing::SPACE_1))
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_1))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down(MouseButton::Right, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_MICRO))
                            .border_b_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .truncate()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(SharedString::from(space_name)),
                    )
                    .child(
                        div()
                            .id("space-header-actions-settings-btn")
                            .cursor_pointer()
                            .w_full()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .text_color(mono_rgb(palette::TEXT_PRIMARY))
                            .hover(|s| {
                                s.bg(mono_rgb(palette::BG_HOVER))
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                            })
                            .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_space_settings_modal(
                                    space_id_for_settings.clone(),
                                    SpaceSettingsTab::Profile,
                                    false,
                                    window,
                                    cx,
                                );
                            }))
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .font_weight(FontWeight::BOLD)
                                    .child("[SPACE SETTINGS]"),
                            ),
                    )
                    .when(can_invite_people, |panel| {
                        panel.child(
                            div()
                                .id("space-header-actions-invite-btn")
                                .cursor_pointer()
                                .w_full()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .hover(|s| {
                                    s.bg(mono_rgb(palette::BG_HOVER))
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                })
                                .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_space_invite_modal(
                                        space_id_for_invite.clone(),
                                        window,
                                        cx,
                                    );
                                }))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::BOLD)
                                        .child("[INVITE PEOPLE]"),
                                ),
                        )
                    })
                    .when(!can_invite_people, |panel| {
                        panel.child(
                            div()
                                .id("space-header-actions-invite-disabled")
                                .w_full()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .child("[INVITE PEOPLE] (RO)"),
                        )
                    })
                    .when(can_create_channel, |panel| {
                        panel.child(
                            div()
                                .id("space-header-actions-create-channel-btn")
                                .cursor_pointer()
                                .w_full()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .hover(|s| {
                                    s.bg(mono_rgb(palette::BG_HOVER))
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                })
                                .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_space_settings_modal(
                                        space_id_for_create.clone(),
                                        SpaceSettingsTab::Channels,
                                        true,
                                        window,
                                        cx,
                                    );
                                }))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::BOLD)
                                        .child("[+ CREATE CHANNEL]"),
                                ),
                        )
                    })
                    .when(!can_create_channel, |panel| {
                        panel.child(
                            div()
                                .id("space-header-actions-create-channel-disabled")
                                .w_full()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .child("[+ CREATE CHANNEL] (RO)"),
                        )
                    }),
            )
            .into_any_element(),
    )
}

const VOICE_DETAILS_POPOVER_WIDTH: f32 = 280.0;
const VOICE_DETAILS_POPOVER_HEIGHT: f32 = 256.0;

/// Renders the compact monochrome Connection Details popover anchored above the
/// `VOICE CONNECTED` dock when the user clicks the RTT/ping badge.
pub fn render_voice_details_popover(
    shell: &RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    let popover = shell.voice_details_popover.as_ref()?;
    let rtc = shell.rtc_state();
    if !rtc.connection.is_active() {
        return None;
    }

    let (raw_x, raw_y) = popover.anchor_pos;
    let viewport = window.viewport_size();
    let (x, y) = clamp_context_menu_position(
        raw_x - 160.0,
        raw_y - VOICE_DETAILS_POPOVER_HEIGHT - 12.0,
        VOICE_DETAILS_POPOVER_WIDTH,
        VOICE_DETAILS_POPOVER_HEIGHT,
        f32::from(viewport.width),
        f32::from(viewport.height),
    );

    let call_room_label =
        resolve_call_room_display_name(shell.state(), rtc.active_room_id.as_deref());
    let e2ee_tag = rtc.telemetry.e2ee_status.tag();
    let state_tag = rtc.connection.tag();
    let audio_label = if rtc.telemetry.audio_codec.trim().is_empty()
        || rtc.telemetry.audio_codec.eq_ignore_ascii_case("opus")
    {
        "Opus 48kHz".to_owned()
    } else {
        rtc.telemetry.audio_codec.clone()
    };
    let rtt_label = rtc
        .telemetry
        .rtt_ms
        .map_or_else(|| "-- ms".to_owned(), |ms| format!("{ms} ms"));
    let loss_label = format!("{:.1}%", rtc.telemetry.packet_loss_pct.clamp(0.0, 100.0));
    let video_codec_label = rtc
        .telemetry
        .video_codec
        .map(UiVideoCodec::label)
        .unwrap_or("---");
    let res_label = rtc
        .telemetry
        .resolution
        .map_or_else(|| "---".to_owned(), |(w, h)| format!("{w}x{h}"));
    let fps_label = if rtc.telemetry.fps > 0.0 {
        format!("{:.0} fps", rtc.telemetry.fps.round())
    } else {
        "-- fps".to_owned()
    };
    let upload_kbps = rtc
        .telemetry
        .video_bitrate_kbps
        .saturating_add(rtc.telemetry.audio_bitrate_kbps);
    let upload_label = format!("{upload_kbps} kbps");
    let enc_label = rtc.telemetry.active_encoder_tag();

    let detail_row = |label: &'static str, value: String, value_color: gpui::Rgba| {
        div()
            .w_full()
            .min_w_0()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(spacing::SPACE_2))
            .child(
                div()
                    .flex_shrink_0()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child(label),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(value_color)
                    .child(SharedString::from(value)),
            )
    };
    let state_color = call_connection_semantic_hue(&rtc.connection)
        .map(|hue| semantic_rgb(semantic::tone(hue).fg))
        .unwrap_or_else(|| mono_rgb(palette::TEXT_PRIMARY));
    let rtt_color = classify_call_quality(rtc.telemetry.rtt_ms, 0.0)
        .semantic_hue()
        .map(|hue| semantic_rgb(semantic::tone(hue).fg))
        .unwrap_or_else(|| mono_rgb(palette::TEXT_PRIMARY));
    let clamped_loss = rtc.telemetry.packet_loss_pct.clamp(0.0, 100.0);
    let loss_color = if clamped_loss > 2.0 {
        semantic_rgb(semantic::DANGER_FG)
    } else if clamped_loss > 0.0 {
        semantic_rgb(semantic::WARN_FG)
    } else {
        semantic_rgb(semantic::OK_FG)
    };
    let e2ee_color = match rtc.telemetry.e2ee_status {
        crate::rtc_bridge::UiCallE2eeStatus::Locked { .. } => semantic_rgb(semantic::OK_FG),
        crate::rtc_bridge::UiCallE2eeStatus::NegotiatingKeys { .. } => {
            semantic_rgb(semantic::WARN_FG)
        }
        crate::rtc_bridge::UiCallE2eeStatus::Error { .. } => semantic_rgb(semantic::DANGER_FG),
        crate::rtc_bridge::UiCallE2eeStatus::Unencrypted => mono_rgb(palette::TEXT_SECONDARY),
    };
    let default_val_color = mono_rgb(palette::TEXT_PRIMARY);

    Some(
        div()
            .id("voice-details-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close_voice_details_popover(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.close_voice_details_popover(cx);
                }),
            )
            .child(
                div()
                    .id("voice-details-popover")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(VOICE_DETAILS_POPOVER_WIDTH))
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .p(px(spacing::SPACE_2))
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_1))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down(MouseButton::Right, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .w_full()
                            .pb(px(spacing::SPACE_1))
                            .border_b_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(spacing::SPACE_1))
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                    .child("CONNECTION DETAILS"),
                            )
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(e2ee_color)
                                    .child(e2ee_tag),
                            ),
                    )
                    .child(detail_row(
                        "CHANNEL",
                        format!("◈ {call_room_label}"),
                        default_val_color,
                    ))
                    .child(detail_row("STATE", state_tag.to_owned(), state_color))
                    .child(detail_row("AUDIO", audio_label, default_val_color))
                    .child(detail_row("PING / RTT", rtt_label, rtt_color))
                    .child(detail_row("PACKET LOSS", loss_label, loss_color))
                    .child(detail_row(
                        "VIDEO CODEC",
                        video_codec_label.to_owned(),
                        default_val_color,
                    ))
                    .child(detail_row("RESOLUTION", res_label, default_val_color))
                    .child(detail_row("FPS", fps_label, default_val_color))
                    .child(detail_row("UPLOAD", upload_label, default_val_color))
                    .child(detail_row(
                        "ENCODER",
                        enc_label.to_owned(),
                        default_val_color,
                    )),
            )
            .into_any_element(),
    )
}

const SIDEBAR_ROOM_CONTEXT_MENU_WIDTH: f32 = 244.0;
const SIDEBAR_ROOM_CONTEXT_MENU_HEIGHT: f32 = 236.0;

/// Renders the root-level sharp monochrome right-click context menu for sidebar rooms & DMs.
pub fn render_sidebar_room_context_menu(
    shell: &RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    let menu = shell.sidebar_room_context_menu.as_ref()?;
    let (raw_x, raw_y) = menu.pos;
    let viewport = window.viewport_size();
    let (x, y) = clamp_context_menu_position(
        raw_x,
        raw_y,
        SIDEBAR_ROOM_CONTEXT_MENU_WIDTH,
        SIDEBAR_ROOM_CONTEXT_MENU_HEIGHT,
        f32::from(viewport.width),
        f32::from(viewport.height),
    );
    let target_room_id = menu.room_id.clone();
    let is_joined = shell
        .state()
        .rooms
        .iter()
        .any(|r| r.id == target_room_id && !r.is_invited);
    let active_notif_mode = shell.state().room_notification_mode_for(&target_room_id);
    let room_label = menu.room_label.clone();
    let is_direct = menu.is_direct;
    let confirm_leave = menu.confirm_leave;
    let leave_label = if is_direct {
        "[LEAVE DM]"
    } else {
        "[LEAVE ROOM]"
    };
    let confirm_prompt = if is_direct {
        "Leave this direct message?"
    } else {
        "Leave this room?"
    };

    Some(
        div()
            .id("sidebar-room-ctx-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close_sidebar_room_context_menu(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.close_sidebar_room_context_menu(cx);
                }),
            )
            .child(
                div()
                    .id("sidebar-room-ctx-menu")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(SIDEBAR_ROOM_CONTEXT_MENU_WIDTH))
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_STRONG))
                    .p(px(spacing::SPACE_1))
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_1))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down(MouseButton::Right, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_MICRO))
                            .border_b_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .truncate()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(SharedString::from(room_label)),
                    )
                    .when(is_joined && !confirm_leave, |panel| {
                        let room_id_for_read = target_room_id.clone();
                        let room_id_for_settings = target_room_id.clone();
                        let notif_modes = [
                            RoomNotificationMode::All,
                            RoomNotificationMode::MentionsOnly,
                            RoomNotificationMode::Muted,
                        ];
                        let notif_buttons: Vec<AnyElement> = notif_modes
                            .into_iter()
                            .map(|mode| {
                                let room_id_for_notif = target_room_id.clone();
                                let is_active = mode == active_notif_mode;
                                div()
                                    .id(SharedString::from(format!(
                                        "sidebar-room-ctx-notif-{mode:?}"
                                    )))
                                    .cursor_pointer()
                                    .flex_1()
                                    .px(px(spacing::SPACE_1))
                                    .py(px(spacing::SPACE_MICRO))
                                    .bg(mono_rgb(if is_active {
                                        palette::PURE_WHITE
                                    } else {
                                        palette::BG_BASE
                                    }))
                                    .text_color(mono_rgb(if is_active {
                                        palette::INVERT_FG
                                    } else {
                                        palette::TEXT_SECONDARY
                                    }))
                                    .border_1()
                                    .border_color(mono_rgb(if is_active {
                                        palette::PURE_WHITE
                                    } else {
                                        palette::BORDER_SUBTLE
                                    }))
                                    .when(!is_active, |el| {
                                        el.hover(|s| {
                                            s.bg(mono_rgb(palette::BG_HOVER))
                                                .text_color(mono_rgb(palette::PURE_WHITE))
                                        })
                                        .active(|s| s.bg(mono_rgb(palette::BG_ELEVATED)))
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .font_weight(FontWeight::BOLD)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.dispatch(CoreCommand::SetRoomNotificationMode {
                                            room_id: room_id_for_notif.clone(),
                                            mode,
                                        });
                                        this.close_sidebar_room_context_menu(cx);
                                    }))
                                    .child(format_room_notification_mode_short(mode))
                                    .into_any_element()
                            })
                            .collect();

                        panel
                            .child(
                                div()
                                    .px(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_1))
                                    .border_b_1()
                                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                    .flex()
                                    .flex_col()
                                    .gap(px(spacing::SPACE_1))
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_2XS))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(mono_rgb(palette::TEXT_MUTED))
                                            .child("NOTIFICATIONS"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(spacing::SPACE_1))
                                            .children(notif_buttons),
                                    ),
                            )
                            .child(
                                div()
                                    .id("sidebar-room-ctx-mark-read-btn")
                                    .cursor_pointer()
                                    .w_full()
                                    .px(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                    .hover(|s| {
                                        s.bg(mono_rgb(palette::BG_HOVER))
                                            .text_color(mono_rgb(palette::PURE_WHITE))
                                    })
                                    .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.mark_room_as_read(room_id_for_read.clone(), None, cx);
                                        this.close_sidebar_room_context_menu(cx);
                                    }))
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .font_weight(FontWeight::BOLD)
                                            .child("[MARK AS READ]"),
                                    ),
                            )
                            .child(
                                div()
                                    .id("sidebar-room-ctx-settings-btn")
                                    .cursor_pointer()
                                    .w_full()
                                    .px(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                    .hover(|s| {
                                        s.bg(mono_rgb(palette::BG_HOVER))
                                            .text_color(mono_rgb(palette::PURE_WHITE))
                                    })
                                    .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_room_settings_modal(
                                            room_id_for_settings.clone(),
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .font_weight(FontWeight::BOLD)
                                            .child("[ROOM SETTINGS]"),
                                    ),
                            )
                    })
                    .when(!confirm_leave, |panel| {
                        panel.child(
                            div()
                                .id("sidebar-room-ctx-leave-btn")
                                .cursor_pointer()
                                .w_full()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .hover(|s| {
                                    s.bg(mono_rgb(palette::BG_HOVER))
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                })
                                .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.request_sidebar_room_context_menu_leave(cx);
                                }))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::BOLD)
                                        .child(leave_label),
                                ),
                        )
                    })
                    .when(confirm_leave, |panel| {
                        panel.child(
                            div()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_BASE))
                                .border_l_2()
                                .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .child(confirm_prompt),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_end()
                                        .gap(px(spacing::SPACE_1))
                                        .child(
                                            mono_cta_button(
                                                "sidebar-room-ctx-confirm-leave-btn",
                                                "[CONFIRM LEAVE]",
                                                true,
                                            )
                                            .shadow(Vec::new())
                                            .px(px(6.0))
                                            .py(px(2.0))
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.confirm_sidebar_room_context_menu_leave(
                                                        cx,
                                                    );
                                                }),
                                            ),
                                        )
                                        .child(
                                            mono_ghost_button(
                                                "sidebar-room-ctx-cancel-leave-btn",
                                                "[CANCEL]",
                                            )
                                            .px(px(6.0))
                                            .py(px(2.0))
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.close_sidebar_room_context_menu(cx);
                                                }),
                                            ),
                                        ),
                                ),
                        )
                    }),
            )
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_room(name: &str, kind: RoomKind, is_direct: bool) -> RoomItem {
        RoomItem {
            id: "!room:example.org".to_owned(),
            space_id: "space".to_owned(),
            name: name.to_owned(),
            topic: String::new(),
            kind,
            is_direct,
            dm_peer_mxid: None,
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
        }
    }

    #[test]
    fn format_room_label_omits_hash_for_direct_messages() {
        let dm = sample_room("Sam", RoomKind::Text, true);
        assert_eq!(format_room_label(&dm), "Sam");
    }

    #[test]
    fn format_room_label_keeps_hash_for_non_dm_text_channels() {
        let chan = sample_room("general", RoomKind::Text, false);
        assert_eq!(format_room_label(&chan), "# general");
    }

    #[test]
    fn format_room_label_uses_voice_glyph_for_voice_rooms() {
        let voice = sample_room("Lounge", RoomKind::Voice, false);
        assert_eq!(format_room_label(&voice), "◈ Lounge");
    }

    #[test]
    fn resolve_call_room_display_name_formats_voice_text_dm_and_hides_raw_ids() {
        let mut state = AppState::default();
        let mut voice = sample_room("lobby", RoomKind::Voice, false);
        voice.id = "!voice_room_demo:example.org".to_owned();
        let mut text = sample_room("general", RoomKind::Text, false);
        text.id = "!text1:matrix.org".to_owned();
        let mut dm = sample_room("alice", RoomKind::Text, true);
        dm.id = "!dm1:matrix.org".to_owned();
        let mut raw_named = sample_room("!rawonly:matrix.org", RoomKind::Voice, false);
        raw_named.id = "!rawonly:matrix.org".to_owned();

        state.rooms = std::sync::Arc::new(vec![voice, text, dm, raw_named]);
        state.active_room_id = "!voice_room_demo:example.org".to_owned();

        let voice_name =
            resolve_call_room_display_name(&state, Some("!voice_room_demo:example.org"));
        assert_eq!(voice_name, "lobby");
        assert!(!voice_name.starts_with('#'));
        assert!(!voice_name.contains("!voice_room_demo"));

        assert_eq!(
            resolve_call_room_display_name(&state, Some("!text1:matrix.org")),
            "#general"
        );
        assert_eq!(
            resolve_call_room_display_name(&state, Some("!dm1:matrix.org")),
            "alice"
        );
        assert_eq!(
            resolve_call_room_display_name(&state, Some("!rawonly:matrix.org")),
            "voice"
        );
        assert_eq!(
            resolve_call_room_display_name(&state, Some("!unknown:matrix.org")),
            "voice"
        );
        assert_eq!(resolve_call_room_display_name(&state, None), "lobby");
    }

    #[test]
    fn call_ui_visibility_never_duplicates_controls_across_layouts() {
        let call_room = Some("!voice:matrix.org");
        let other_room = "!general:matrix.org";

        for layout in LayoutMode::ALL {
            for is_voice_room in [false, true] {
                for has_active_video in [false, true] {
                    for stage_override in [
                        super::CallStageOverride::Auto,
                        super::CallStageOverride::Expanded,
                        super::CallStageOverride::Collapsed,
                    ] {
                        for (call_active, active_room_id) in [
                            (false, "!voice:matrix.org"),
                            (true, "!voice:matrix.org"),
                            (true, other_room),
                        ] {
                            let vis = CallUiVisibility::compute_with_media(
                                layout,
                                call_active,
                                stage_override,
                                has_active_video,
                                active_room_id,
                                if call_active { call_room } else { None },
                                is_voice_room,
                            );

                            assert!(
                                vis.mic_control_count() <= 1,
                                "duplicate mic buttons for {layout:?} active={call_active} ovr={stage_override:?} vid={has_active_video}"
                            );
                            assert!(
                                vis.deafen_control_count() <= 1,
                                "duplicate deafen buttons for {layout:?} active={call_active} ovr={stage_override:?} vid={has_active_video}"
                            );
                            assert!(
                                vis.screenshare_control_count(call_active) <= 1,
                                "duplicate screenshare buttons for {layout:?} active={call_active} ovr={stage_override:?} vid={has_active_video}"
                            );
                            assert!(
                                vis.leave_control_count(call_active) <= 1,
                                "duplicate leave/disconnect buttons for {layout:?} active={call_active} ovr={stage_override:?} vid={has_active_video}"
                            );
                            for is_sharing in [false, true] {
                                let audio_ctrl_count =
                                    vis.screenshare_audio_control_count(call_active, is_sharing);
                                if call_active && is_sharing {
                                    assert_eq!(
                                        audio_ctrl_count, 1,
                                        "expected exactly 1 screenshare audio toggle for {layout:?} ovr={stage_override:?} vid={has_active_video}"
                                    );
                                } else {
                                    assert_eq!(audio_ctrl_count, 0);
                                }
                            }
                        }
                    }
                }
            }
        }

        // Layout B idle MUST NOT hide sidebar Mic/Deafen or report call_stage_visible = true.
        let b_idle = CallUiVisibility::compute_with_media(
            LayoutMode::LayoutB,
            false,
            super::CallStageOverride::Auto,
            false,
            "!voice:matrix.org",
            None,
            true,
        );
        assert!(!b_idle.call_stage_visible);
        assert_eq!(
            b_idle.call_stage_presentation,
            CallStagePresentation::Hidden
        );
        assert!(b_idle.show_sidebar_mic_deafen);
        assert!(!b_idle.show_stage_primary_controls);

        // Layout A audio-only call in the call room shows CompactAudioBar + docked VOICE CONNECTED bar,
        // keeps Mic/Deafen in bottom dock, and avoids duplicate primary controls on Call Stage.
        let a_audio_only = CallUiVisibility::compute_with_media(
            LayoutMode::LayoutA,
            true,
            super::CallStageOverride::Auto,
            false,
            "!voice:matrix.org",
            call_room,
            true,
        );
        assert!(!a_audio_only.call_stage_visible);
        assert_eq!(
            a_audio_only.call_stage_presentation,
            CallStagePresentation::CompactAudioBar
        );
        assert!(a_audio_only.show_mini_call_bar);
        assert!(a_audio_only.show_sidebar_mic_deafen);
        assert!(!a_audio_only.show_stage_primary_controls);
        assert!(!a_audio_only.show_top_voice_banner);
        assert!(!a_audio_only.show_top_banner_disconnect);

        // Layout A with active video expands Call Stage without duplicating Mic/Deafen/Screenshare/Disconnect.
        let a_video = CallUiVisibility::compute_with_media(
            LayoutMode::LayoutA,
            true,
            super::CallStageOverride::Auto,
            true,
            "!voice:matrix.org",
            call_room,
            true,
        );
        assert!(a_video.call_stage_visible);
        assert_eq!(
            a_video.call_stage_presentation,
            CallStagePresentation::ExpandedVideoStage
        );
        assert!(a_video.show_mini_call_bar);
        assert!(a_video.show_sidebar_mic_deafen);
        assert!(!a_video.show_stage_primary_controls);

        // Explicit Collapsed collapses Call Stage even during active screenshare/video.
        let a_collapsed_video = CallUiVisibility::compute_with_media(
            LayoutMode::LayoutA,
            true,
            super::CallStageOverride::Collapsed,
            true,
            "!voice:matrix.org",
            call_room,
            true,
        );
        assert!(!a_collapsed_video.call_stage_visible);
        assert_eq!(
            a_collapsed_video.call_stage_presentation,
            CallStagePresentation::CompactAudioBar
        );

        // Layout A viewing a different text room hides Call Stage and keeps docked VOICE CONNECTED bar.
        let a_other_room = CallUiVisibility::compute_with_media(
            LayoutMode::LayoutA,
            true,
            super::CallStageOverride::Expanded,
            true,
            other_room,
            call_room,
            false,
        );
        assert!(!a_other_room.call_stage_visible);
        assert_eq!(
            a_other_room.call_stage_presentation,
            CallStagePresentation::Hidden
        );
        assert!(a_other_room.show_mini_call_bar);
        assert!(a_other_room.show_sidebar_mic_deafen);
    }

    #[test]
    fn resize_math_and_live_call_badges_clamp_and_format_cleanly() {
        assert_eq!(
            super::clamp_stage_split_ratio(0.10),
            super::MIN_STAGE_SPLIT_RATIO
        );
        assert_eq!(
            super::clamp_stage_split_ratio(0.95),
            super::MAX_STAGE_SPLIT_RATIO
        );
        assert_eq!(
            super::clamp_stage_split_ratio(f32::NAN),
            super::DEFAULT_STAGE_SPLIT_RATIO
        );

        let dragged_ratio = super::compute_dragged_stage_split_ratio(0.50, 200.0, 300.0, 500.0);
        assert!((dragged_ratio - 0.70).abs() < 0.001);

        assert_eq!(
            super::clamp_layout_b_drawer_width(120.0),
            super::MIN_LAYOUT_B_DRAWER_WIDTH_PX
        );
        assert_eq!(
            super::clamp_layout_b_drawer_width(900.0),
            super::MAX_LAYOUT_B_DRAWER_WIDTH_PX
        );
        assert_eq!(
            super::clamp_layout_b_drawer_width(f32::INFINITY),
            super::DEFAULT_LAYOUT_B_DRAWER_WIDTH_PX
        );

        // Dragging left widens right drawer
        assert_eq!(
            super::compute_dragged_layout_b_drawer_width(320.0, 800.0, 720.0),
            400.0
        );
        assert_eq!(
            super::compute_dragged_layout_b_drawer_width(320.0, 800.0, 950.0),
            240.0
        );

        assert_eq!(super::format_live_call_badge(0), None);
        assert_eq!(
            super::format_live_call_badge(2).as_deref(),
            Some("[LIVE · 2]")
        );
        assert_eq!(super::format_room_header_call_cta(false, 0), "Call");
        assert_eq!(
            super::format_room_header_call_cta(false, 3),
            "[JOIN CALL (3)]"
        );
        assert_eq!(super::format_room_header_call_cta(true, 3), "Call");

        // Join Call button state while idle vs active in any room.
        assert!(!super::can_join_call_in_room(false, "  "));
        assert!(super::can_join_call_in_room(false, "!voice:hs"));
        assert!(!super::can_join_call_in_room(true, "!voice:hs"));
        assert!(!super::can_join_call_in_room(true, "!other:hs"));

        let idle_empty = super::resolve_room_header_call_button_state(false, None, "!voice:hs", 0);
        assert!(idle_empty.enabled);
        assert_eq!(idle_empty.label, "Join Call");

        let idle_with_peers =
            super::resolve_room_header_call_button_state(false, None, "!voice:hs", 3);
        assert!(idle_with_peers.enabled);
        assert_eq!(idle_with_peers.label, "[JOIN CALL (3)]");

        let active_same_room =
            super::resolve_room_header_call_button_state(true, Some("!voice:hs"), "!voice:hs", 2);
        assert!(!active_same_room.enabled);
        assert_eq!(active_same_room.label, "In Call");

        let active_other_room =
            super::resolve_room_header_call_button_state(true, Some("!other:hs"), "!voice:hs", 2);
        assert!(!active_other_room.enabled);
        assert_eq!(active_other_room.label, "Join Call");
    }

    #[test]
    fn dm_peer_status_notice_covers_invited_left_joined_none_and_non_dm() {
        assert_eq!(
            super::format_dm_peer_status_notice(true, "Alice", Some(super::DmPeerStatus::Invited)),
            Some("Waiting for Alice to accept your invite...".to_owned())
        );
        assert_eq!(
            super::format_dm_peer_status_notice(true, "Alice", Some(super::DmPeerStatus::Left)),
            Some("Alice has left this direct message.".to_owned())
        );
        assert_eq!(
            super::format_dm_peer_status_notice(true, "Alice", Some(super::DmPeerStatus::Joined)),
            None
        );
        assert_eq!(
            super::format_dm_peer_status_notice(true, "Alice", None),
            None
        );
        assert_eq!(
            super::format_dm_peer_status_notice(
                false,
                "general",
                Some(super::DmPeerStatus::Invited)
            ),
            None
        );
        assert_eq!(
            super::format_dm_peer_status_notice(false, "general", Some(super::DmPeerStatus::Left)),
            None
        );
    }

    #[test]
    fn failed_message_action_predicate_only_matches_failed_delivery_state() {
        assert!(super::show_failed_message_actions(
            &super::DeliveryState::Failed {
                error: "network timeout".to_owned(),
            }
        ));
        assert!(!super::show_failed_message_actions(
            &super::DeliveryState::Sending {
                client_txn_id: "txn-1".to_owned(),
            }
        ));
        assert!(!super::show_failed_message_actions(
            &super::DeliveryState::Sent
        ));
    }

    #[test]
    fn resolve_sender_avatar_url_hydrates_from_room_members_and_own_profile() {
        let mut state = ratrix_core::AppState::empty_logged_out();
        state.auth = ratrix_core::AuthState::LoggedIn(ratrix_core::SessionMeta {
            user_id: "@me:matrix.org".to_owned(),
            homeserver_url: "https://matrix.org".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: true,
        });
        state.account_profile = Some(ratrix_core::AccountProfileSnapshot {
            user_id: "@me:matrix.org".to_owned(),
            display_name: "Me".to_owned(),
            avatar_url: Some("mxc://matrix.org/my_avatar".to_owned()),
        });
        std::sync::Arc::make_mut(&mut state.room_members).insert(
            "!welcome:matrix.org".to_owned(),
            std::sync::Arc::new(ratrix_core::RoomMembersSnapshot {
                members: vec![
                    ratrix_core::RoomMemberItem {
                        user_id: "@matrix:matrix.org".to_owned(),
                        display_name: "Matrix".to_owned(),
                        avatar_url: Some("mxc://matrix.org/welcome_bot".to_owned()),
                        membership: ratrix_core::RoomMemberMembership::Joined,
                        power_level: 100,
                        role: ratrix_core::RoomMemberRole::Admin,
                    },
                    ratrix_core::RoomMemberItem {
                        user_id: "@bad:matrix.org".to_owned(),
                        display_name: "@bad:matrix.org".to_owned(),
                        avatar_url: Some("https://not-mxc.example/a.png".to_owned()),
                        membership: ratrix_core::RoomMemberMembership::Joined,
                        power_level: 0,
                        role: ratrix_core::RoomMemberRole::Member,
                    },
                ],
                local_power_level: 0,
                invite_level: 0,
                kick_level: 50,
                ban_level: 50,
            }),
        );

        assert_eq!(
            super::resolve_sender_avatar_url(&state, "!welcome:matrix.org", "@matrix:matrix.org"),
            Some("mxc://matrix.org/welcome_bot")
        );
        assert_eq!(
            super::resolve_sender_avatar_url(&state, "!welcome:matrix.org", "@bad:matrix.org"),
            None
        );
        assert_eq!(
            super::resolve_sender_avatar_url(&state, "!welcome:matrix.org", "@me:matrix.org"),
            Some("mxc://matrix.org/my_avatar")
        );
    }

    #[test]
    fn dedupe_dm_rooms_by_peer_prefers_joined_active_and_preserves_non_dms() {
        use ratrix_core::{DmPeerStatus, PendingInvite, RoomItem, RoomKind, SYNTHETIC_DM_SPACE_ID};
        use std::collections::BTreeMap;

        let make_dm = |id: &str, peer: &str, is_invited: bool, unread_count: u32| RoomItem {
            id: id.to_owned(),
            space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
            name: peer.to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_direct: true,
            dm_peer_mxid: Some(peer.to_owned()),
            is_encrypted: true,
            is_invited,
            unread_count,
            active_participants: 0,
        };

        let dm_invited = make_dm("!dm-a:m", "@neo31:m", true, 5);
        let dm_peer_left = make_dm("!dm-b:m", "@neo31:m", false, 2);
        let dm_peer_joined = make_dm("!dm-c:m", "@neo31:m", false, 1);
        let dm_other = make_dm("!dm-d:m", "@alice:m", false, 0);
        let normal = sample_room("general", RoomKind::Text, false);

        let mut statuses = BTreeMap::new();
        statuses.insert("!dm-b:m".to_owned(), DmPeerStatus::Left);
        statuses.insert("!dm-c:m".to_owned(), DmPeerStatus::Joined);

        let deduped = super::dedupe_dm_rooms_by_peer(
            [
                &dm_invited,
                &normal,
                &dm_peer_left,
                &dm_peer_joined,
                &dm_other,
            ],
            &statuses,
        );
        let ids: Vec<&str> = deduped.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["!dm-c:m", normal.id.as_str(), "!dm-d:m"]);

        let invites = vec![
            PendingInvite {
                room_id: "!1:m".to_owned(),
                name: "neo31".to_owned(),
                inviter: Some("@neo31:m".to_owned()),
                inviter_display_name: None,
                is_direct: true,
                is_space: false,
            },
            PendingInvite {
                room_id: "!2:m".to_owned(),
                name: "group".to_owned(),
                inviter: None,
                inviter_display_name: None,
                is_direct: false,
                is_space: false,
            },
        ];
        assert_eq!(super::count_direct_pending_invites(&invites), 1);
        assert!(crate::composer_state::is_composer_send_blocked(
            true, false, None
        ));
        assert!(crate::composer_state::is_composer_send_blocked(
            false,
            true,
            Some(DmPeerStatus::Invited)
        ));
        assert!(!crate::composer_state::is_composer_send_blocked(
            false,
            true,
            Some(DmPeerStatus::Joined)
        ));
    }

    #[test]
    fn compute_media_hover_bar_anchor_handles_standard_narrow_sticker_ultrawide_and_compact() {
        use super::{
            compute_media_hover_bar_anchor, estimate_action_bar_width_px,
            estimate_timeline_content_width_px, MediaHoverBarAnchor, MEDIA_FRAME_CHROME_PX,
            MEDIA_HOVER_BAR_GAP_PX, MEDIA_HOVER_BAR_RIGHT_PAD_PX,
        };
        use ratrix_core::LayoutMode;

        let full_bar_w = estimate_action_bar_width_px(&[
            "Reply", "Thread", "React", "Copy", "Link", "Pin", "Edit", "Del",
        ]);
        // Desktop Layout A (1280px window -> 1280 - 296 - 96 = 888px content_col).
        let desktop_content_w = estimate_timeline_content_width_px(
            1280.0,
            LayoutMode::LayoutA,
            false,
            false,
            320.0,
            0.0,
        );
        assert_eq!(desktop_content_w, 888.0);

        // 1. Standard image attachment (420x320 -> pw=420 + 6px chrome = 426px) stays anchored
        //    beside the rendered media footprint, never pushed out by long filename lines.
        let std_media_w = 420.0 + MEDIA_FRAME_CHROME_PX;
        let std_anchor =
            compute_media_hover_bar_anchor(std_media_w, full_bar_w, desktop_content_w, false);
        assert_eq!(
            std_anchor,
            MediaHoverBarAnchor::LeftAligned {
                left_px: std_media_w + MEDIA_HOVER_BAR_GAP_PX
            }
        );

        // 2. Narrow portrait image (64x48 -> 70px): left_px >= 0 (zero left-gutter overflow).
        let narrow_media_w = 64.0 + MEDIA_FRAME_CHROME_PX;
        match compute_media_hover_bar_anchor(narrow_media_w, full_bar_w, desktop_content_w, false) {
            MediaHoverBarAnchor::LeftAligned { left_px } => {
                assert!(left_px >= 0.0);
                assert_eq!(left_px, narrow_media_w + MEDIA_HOVER_BAR_GAP_PX);
                assert!(left_px + full_bar_w <= desktop_content_w - MEDIA_HOVER_BAR_RIGHT_PAD_PX);
            }
            other => panic!("expected LeftAligned for narrow portrait, got {other:?}"),
        }

        // 3. Sticker (160x128 -> 166px): left_px >= 0 (zero left-gutter overflow).
        let sticker_media_w = 160.0 + MEDIA_FRAME_CHROME_PX;
        match compute_media_hover_bar_anchor(sticker_media_w, full_bar_w, desktop_content_w, false)
        {
            MediaHoverBarAnchor::LeftAligned { left_px } => {
                assert!(left_px >= 0.0);
                assert_eq!(left_px, sticker_media_w + MEDIA_HOVER_BAR_GAP_PX);
                assert!(left_px + full_bar_w <= desktop_content_w - MEDIA_HOVER_BAR_RIGHT_PAD_PX);
            }
            other => panic!("expected LeftAligned for sticker, got {other:?}"),
        }

        // 4. Ultra-wide image (or narrow pane) where placing beside overflows falls back cleanly.
        let ultrawide_media_w = 720.0 + MEDIA_FRAME_CHROME_PX;
        assert_eq!(
            compute_media_hover_bar_anchor(ultrawide_media_w, full_bar_w, desktop_content_w, false),
            MediaHoverBarAnchor::RightInsideContent {
                right_px: MEDIA_HOVER_BAR_RIGHT_PAD_PX
            }
        );

        // 5. Layout B compact_width drawer (260px -> content_col = 164px) falls back cleanly.
        let compact_content_w = estimate_timeline_content_width_px(
            1280.0,
            LayoutMode::LayoutB,
            true,
            false,
            260.0,
            0.0,
        );
        assert_eq!(compact_content_w, 164.0);
        assert_eq!(
            compute_media_hover_bar_anchor(narrow_media_w, full_bar_w, compact_content_w, true),
            MediaHoverBarAnchor::RightInsideContent {
                right_px: MEDIA_HOVER_BAR_RIGHT_PAD_PX
            }
        );

        // 6. Layout C without sidebars gives wider content_col and handles non-finite inputs safely.
        let layout_c_w = estimate_timeline_content_width_px(
            1000.0,
            LayoutMode::LayoutC,
            false,
            false,
            320.0,
            0.0,
        );
        assert_eq!(layout_c_w, 904.0);
        assert_eq!(
            compute_media_hover_bar_anchor(f32::NAN, full_bar_w, desktop_content_w, false),
            MediaHoverBarAnchor::RightInsideContent {
                right_px: MEDIA_HOVER_BAR_RIGHT_PAD_PX
            }
        );
    }
}
