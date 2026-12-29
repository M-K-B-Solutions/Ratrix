//! Shared monochrome room header, virtualized unboxed message feed, and interactive composer.

mod chat_pane;
mod geometry;
mod media_and_popups;
mod popovers;
mod sidebar;
#[cfg(test)]
mod tests;
mod timeline_row;

pub use chat_pane::{render_room_chat_pane, show_failed_message_actions};
pub use geometry::{
    can_join_call_in_room, clamp_layout_b_drawer_width, clamp_stage_split_ratio,
    compute_dragged_layout_b_drawer_width, compute_dragged_stage_split_ratio,
    compute_media_hover_bar_anchor, estimate_action_bar_width_px,
    estimate_timeline_content_width_px, format_live_call_badge, format_room_header_call_cta,
    resolve_call_room_display_name, resolve_room_header_call_button_state, CallUiVisibility,
    JoinCallButtonState, MediaHoverBarAnchor, DEFAULT_LAYOUT_B_DRAWER_WIDTH_PX,
    DEFAULT_STAGE_SPLIT_RATIO, MAX_LAYOUT_B_DRAWER_WIDTH_PX, MAX_STAGE_SPLIT_RATIO,
    MEDIA_FRAME_CHROME_PX, MEDIA_HOVER_BAR_GAP_PX, MEDIA_HOVER_BAR_RIGHT_PAD_PX,
    MIN_LAYOUT_B_DRAWER_WIDTH_PX, MIN_STAGE_SPLIT_RATIO, RESIZE_SPLITTER_THICKNESS_PX,
};
#[allow(unused_imports)]
use geometry::{docked_voice_status_label, is_raw_matrix_room_id};
#[allow(unused_imports)]
use media_and_popups::{clamp_preview_box, clamp_sticker_box};
pub use media_and_popups::{
    render_avatar_or_monogram, render_bottom_user_bar, render_mention_autocomplete_popup,
    render_mxc_image_box, render_shortcode_autocomplete_popup, resolve_sender_avatar_url,
};
pub use popovers::{
    render_profile_popover, render_room_header_actions_popover, render_sidebar_room_context_menu,
    render_space_header_actions_popover, render_voice_details_popover,
};
pub use sidebar::{
    count_direct_pending_invites, dedupe_dm_rooms_by_peer, format_dm_peer_status_notice,
    should_show_pending_invites, sort_dm_rooms_three_tier,
};
pub(crate) use sidebar::{
    format_room_label, render_pending_invites_section, render_sidebar_active_call_pill,
    render_sidebar_incoming_call_badge, render_sidebar_nested_call_participants,
    render_sidebar_quick_join_button, render_sidebar_quick_switcher_trigger,
    render_sidebar_section,
};
pub use timeline_row::render_timeline_event_row;
#[allow(unused_imports)]
use timeline_row::render_timeline_event_row_inner;
