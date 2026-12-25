//! Call-stage geometry, split/drawer clamping, hover-bar anchoring, and call CTA helpers.

use ratrix_core::{AppState, LayoutMode, RoomKind};
use ratrix_theme::spacing;

use crate::{
    rtc_bridge::UiCallConnectionState,
    views::call_stage::{
        resolve_call_stage_presentation, CallStageOverride, CallStagePresentation,
    },
};

#[inline]
pub(super) fn is_raw_matrix_room_id(value: &str) -> bool {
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
pub(super) fn docked_voice_status_label(state: &UiCallConnectionState) -> &'static str {
    match state {
        UiCallConnectionState::Idle => "IDLE",
        UiCallConnectionState::DiscoveringFocus | UiCallConnectionState::Joining => "CONNECTING...",
        UiCallConnectionState::Connected => "VOICE CONNECTED",
        UiCallConnectionState::Reconnecting => "RECONNECTING...",
        UiCallConnectionState::Failed(_) => "VOICE FAILED",
    }
}
