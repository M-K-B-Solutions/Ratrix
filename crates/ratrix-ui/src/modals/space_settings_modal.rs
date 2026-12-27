//! Sharp `0px` monochrome Space Settings Modal (`Profile & Avatar` + `Channels` management).

use gpui::{
    div, prelude::*, px, AnyElement, App, Context, Entity, Focusable, FontWeight, MouseButton,
    SharedString, Window,
};
use ratrix_core::{
    extract_server_name_from_user_id, parse_custom_power_level, parse_server_acl_patterns,
    server_acl_allows_server, validate_join_rule_for_room_version, validate_room_id,
    validate_room_server_acl, BannedMemberItem, CoreCommand, RoomHistoryVisibility, RoomItem,
    RoomJoinRuleMode, RoomKind, RoomMemberItem, RoomMemberMembership, RoomMemberRole,
    RoomMembersSnapshot, RoomServerAcl, SpaceCascadeReport, SpaceChannelAccess, SpaceChannelKind,
    SpaceChildInfo, SpaceItem, SpaceModerationAction, SpaceSettingsSnapshot, SYNTHETIC_DM_SPACE_ID,
};
use ratrix_theme::{palette, semantic, spacing, typography, SemanticHue};

use crate::{
    components::{
        avatar_converter::{render_avatar_converter_panel, AvatarConverterState, AvatarTarget},
        text_input::{InputEvent, MonoTextInput},
    },
    layouts::shared::render_avatar_or_monogram,
    modals::{
        power_levels_editor::{
            render_power_levels_editor, PowerLevelsEditorOwner, PowerLevelsEditorState,
        },
        room_settings_modal::{format_join_rule_label, format_server_acl_list},
    },
    shell::RatrixShell,
    style::{
        modal_scrim_bg, mono_cta_button, mono_framed_action_button, mono_ghost_button,
        mono_hairline_h, mono_modal_header, mono_rgb, mono_section_overline, mono_toggle_button,
        semantic_badge, semantic_rgb,
    },
    views::members_panel::group_room_members,
};

const SPACE_SETTINGS_MODAL_WIDTH: f32 = 740.0;
const SPACE_SETTINGS_MODAL_HEIGHT: f32 = 560.0;
const SPACE_SETTINGS_NAV_WIDTH: f32 = 176.0;
const MAX_SPACE_NAME_CHARS: usize = 128;
const MAX_CHANNEL_NAME_CHARS: usize = 128;

/// Active navigation tab in `SpaceSettingsModal`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SpaceSettingsTab {
    #[default]
    Profile,
    Channels,
    Members,
    Security,
    Permissions,
}

impl SpaceSettingsTab {
    pub const ALL: [Self; 5] = [
        Self::Profile,
        Self::Channels,
        Self::Members,
        Self::Security,
        Self::Permissions,
    ];

    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Profile => "Profile & Avatar",
            Self::Channels => "Channels",
            Self::Members => "Members & Roles",
            Self::Security => "Security & Privacy",
            Self::Permissions => "Roles & Permissions",
        }
    }
}

/// Pending confirmation inside the Space Settings `Members & Roles` tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingSpaceMemberAction {
    SelfDemote {
        user_id: String,
        target_level: i64,
    },
    Moderate {
        user_id: String,
        display_name: String,
        action: SpaceModerationAction,
        is_invited: bool,
        also_remove_recent_messages: bool,
    },
}

/// Returns `true` when the cached snapshot has an in-flight Space mutation/fetch.
#[inline]
pub fn is_space_settings_busy(snapshot: Option<&SpaceSettingsSnapshot>) -> bool {
    snapshot.is_some_and(|s| s.busy)
}

/// Returns `true` when the user has permission to edit Space profile/avatar and no op is busy.
#[inline]
pub fn can_edit_space_profile(snapshot: Option<&SpaceSettingsSnapshot>) -> bool {
    snapshot.is_some_and(|s| s.can_edit_profile && !s.busy)
}

/// Returns `true` when the user has permission to manage `m.space.child` entries and no op is busy.
#[inline]
pub fn can_manage_space_children(snapshot: Option<&SpaceSettingsSnapshot>) -> bool {
    snapshot.is_some_and(|s| s.can_manage_children && !s.busy)
}

/// Returns `true` when the Space header quick-action `[+ CREATE CHANNEL]` should be enabled.
///
/// Enabled when permissions are not yet fetched (`None` or the initial `FetchSpaceSettings`
/// placeholder before `SpaceSettingsLoaded` arrives), and respects `can_manage_children` once loaded.
#[inline]
pub fn can_quick_create_channel(snapshot: Option<&SpaceSettingsSnapshot>) -> bool {
    match snapshot {
        None => true,
        Some(s)
            if s.busy && !s.can_manage_children && !s.can_edit_profile && s.children.is_empty() =>
        {
            true
        }
        Some(s) => s.can_manage_children,
    }
}

/// Returns `true` when the child at `idx` can be moved up (`idx > 0`, permitted, not busy).
#[inline]
pub const fn can_move_child_up(idx: usize, can_manage: bool, busy: bool) -> bool {
    can_manage && !busy && idx > 0
}

/// Returns `true` when the child at `idx` can be moved down (`idx + 1 < len`, permitted, not busy).
#[inline]
pub const fn can_move_child_down(idx: usize, len: usize, can_manage: bool, busy: bool) -> bool {
    can_manage && !busy && idx + 1 < len
}

/// Target index when moving child at `idx` up by one slot.
#[inline]
pub const fn reorder_up_target(idx: usize) -> Option<usize> {
    idx.checked_sub(1)
}

/// Target index when moving child at `idx` down by one slot.
#[inline]
pub const fn reorder_down_target(idx: usize, len: usize) -> Option<usize> {
    if idx + 1 < len {
        Some(idx + 1)
    } else {
        None
    }
}

/// Filters joined non-DM, non-invited rooms that are candidates to add to `space_id`:
/// excludes `space_id` itself, any other Space ID in `spaces`, and any room already in `current_children`.
pub fn filter_addable_existing_rooms<'a>(
    space_id: &str,
    spaces: &[SpaceItem],
    rooms: &'a [RoomItem],
    current_children: &[SpaceChildInfo],
) -> Vec<&'a RoomItem> {
    let mut candidates: Vec<&'a RoomItem> = rooms
        .iter()
        .filter(|room| {
            !room.is_direct
                && !room.is_invited
                && room.id != space_id
                && !spaces.iter().any(|s| s.id == room.id)
                && !current_children.iter().any(|c| c.room_id == room.id)
        })
        .collect();
    candidates.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    candidates
}

/// Pure, GPUI-free form, hydration, validation, and confirmation state for `SpaceSettingsModal`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceSettingsFormState {
    pub space_id: String,
    pub active_tab: SpaceSettingsTab,
    pub initial_name: String,
    pub initial_topic: String,
    pub profile_hydrated_from_snapshot: bool,
    pub profile_dirty: bool,
    pub profile_error: Option<String>,
    pub profile_notice: Option<String>,
    pub avatar_notice: Option<String>,
    pub confirm_leave: bool,
    pub new_channel_kind: SpaceChannelKind,
    pub new_channel_encrypted: bool,
    pub new_channel_suggested: bool,
    pub new_channel_access: SpaceChannelAccess,
    pub create_channel_error: Option<String>,
    pub awaiting_channel_create_clear: bool,
    pub add_existing_suggested: bool,
    pub add_existing_error: Option<String>,
    pub pending_remove_child_id: Option<String>,
    pub cascade_to_children: bool,
    pub custom_pl_target_user_id: Option<String>,
    pub pending_member_action: Option<PendingSpaceMemberAction>,
    pub members_error: Option<String>,
    pub server_acl_hydrated_from_snapshot: bool,
    pub server_acl_allow_ip_literals: bool,
    pub server_acl_dirty: bool,
    pub server_acl_error: Option<String>,
    pub server_acl_notice: Option<String>,
    pub security_error: Option<String>,
    pub security_notice: Option<String>,
    pub power_levels_editor: PowerLevelsEditorState,
}

impl Default for SpaceSettingsFormState {
    fn default() -> Self {
        Self {
            space_id: String::new(),
            active_tab: SpaceSettingsTab::Profile,
            initial_name: String::new(),
            initial_topic: String::new(),
            profile_hydrated_from_snapshot: false,
            profile_dirty: false,
            profile_error: None,
            profile_notice: None,
            avatar_notice: None,
            confirm_leave: false,
            new_channel_kind: SpaceChannelKind::Text,
            new_channel_encrypted: true,
            new_channel_suggested: false,
            new_channel_access: SpaceChannelAccess::SpaceMembers,
            create_channel_error: None,
            awaiting_channel_create_clear: false,
            add_existing_suggested: false,
            add_existing_error: None,
            pending_remove_child_id: None,
            cascade_to_children: false,
            custom_pl_target_user_id: None,
            pending_member_action: None,
            members_error: None,
            server_acl_hydrated_from_snapshot: false,
            server_acl_allow_ip_literals: true,
            server_acl_dirty: false,
            server_acl_error: None,
            server_acl_notice: None,
            security_error: None,
            security_notice: None,
            power_levels_editor: PowerLevelsEditorState::new(true),
        }
    }
}

impl SpaceSettingsFormState {
    /// Initializes modal state for `space_id`, using a cached snapshot if available or falling back
    /// to Space metadata while `FetchSpaceSettings` loads. Returns `(initial_name, initial_topic)`.
    pub fn open_for_space(
        &mut self,
        space_id: String,
        initial_tab: SpaceSettingsTab,
        space: Option<&SpaceItem>,
        space_topic: &str,
        snapshot: Option<&SpaceSettingsSnapshot>,
    ) -> (String, String) {
        self.reset();
        self.space_id = space_id;
        self.active_tab = initial_tab;

        if let Some(snap) = snapshot {
            self.profile_hydrated_from_snapshot = !snap.busy;
            self.initial_name = snap.name.trim().to_owned();
            self.initial_topic = snap.topic.trim().to_owned();
            self.server_acl_hydrated_from_snapshot = !snap.busy;
            self.server_acl_allow_ip_literals = snap
                .server_acl
                .as_ref()
                .is_none_or(|acl| acl.allow_ip_literals);
            if !snap.busy {
                self.power_levels_editor
                    .hydrate_from_policy(&snap.power_levels);
            }
        } else {
            self.profile_hydrated_from_snapshot = false;
            self.initial_name = space.map(|s| s.name.trim().to_owned()).unwrap_or_default();
            self.initial_topic = space_topic.trim().to_owned();
            self.server_acl_hydrated_from_snapshot = false;
            self.server_acl_allow_ip_literals = true;
        }

        (self.initial_name.clone(), self.initial_topic.clone())
    }

    /// Hydrates live server state from a fresh `SpaceSettingsSnapshot`.
    ///
    /// Returns `Some((name, topic))` when profile inputs should be updated (first non-busy snapshot
    /// arrival or when the user has not dirtied the inputs), and `None` when dirty user edits
    /// should be preserved.
    pub fn hydrate_from_snapshot(
        &mut self,
        snapshot: &SpaceSettingsSnapshot,
    ) -> Option<(String, String)> {
        if self.space_id.is_empty() || self.space_id != snapshot.space_id {
            return None;
        }

        if let Some(ref pending_id) = self.pending_remove_child_id {
            if !snapshot.children.iter().any(|c| &c.room_id == pending_id) {
                self.pending_remove_child_id = None;
            }
        }

        if snapshot.busy {
            return None;
        }

        if snapshot.last_error.is_some() {
            // Server rejected a mutation — clear optimistic "sent" notices and keep drafts intact.
            self.profile_notice = None;
            self.avatar_notice = None;
            self.server_acl_notice = None;
            self.security_notice = None;
            self.awaiting_channel_create_clear = false;
            self.power_levels_editor.on_server_error();
            return None;
        }

        if !self.server_acl_hydrated_from_snapshot || !self.server_acl_dirty {
            self.server_acl_hydrated_from_snapshot = true;
            self.server_acl_allow_ip_literals = snapshot
                .server_acl
                .as_ref()
                .is_none_or(|acl| acl.allow_ip_literals);
            self.server_acl_notice = None;
        }
        self.security_notice = None;

        self.power_levels_editor
            .hydrate_from_policy(&snapshot.power_levels);

        let should_hydrate = !self.profile_hydrated_from_snapshot || !self.profile_dirty;
        self.profile_hydrated_from_snapshot = true;
        if should_hydrate {
            self.initial_name = snapshot.name.trim().to_owned();
            self.initial_topic = snapshot.topic.trim().to_owned();
            self.profile_notice = None;
            self.avatar_notice = None;
            Some((self.initial_name.clone(), self.initial_topic.clone()))
        } else {
            None
        }
    }

    /// Switches the active tab and clears transient confirmation/error states.
    pub fn switch_tab(&mut self, tab: SpaceSettingsTab) {
        self.active_tab = tab;
        self.confirm_leave = false;
        self.pending_remove_child_id = None;
        self.custom_pl_target_user_id = None;
        self.pending_member_action = None;
        self.profile_error = None;
        self.profile_notice = None;
        self.create_channel_error = None;
        self.add_existing_error = None;
        self.members_error = None;
        self.server_acl_error = None;
        self.server_acl_notice = None;
        self.security_error = None;
        self.security_notice = None;
        self.power_levels_editor.editing_custom_target = None;
    }

    /// Marks Space Server ACL inputs as user-edited.
    pub fn on_server_acl_field_changed(&mut self) {
        self.server_acl_dirty = true;
        self.server_acl_error = None;
        self.server_acl_notice = None;
    }

    /// Validates Space join rule update (Invite / Knock / Public) with room-version awareness.
    pub fn prepare_update_join_rule(
        &mut self,
        join_rule: RoomJoinRuleMode,
        snapshot: Option<&SpaceSettingsSnapshot>,
        busy: bool,
    ) -> Result<CoreCommand, String> {
        if busy {
            let err = "Wait for the current Space operation to finish.".to_owned();
            self.security_error = Some(err.clone());
            self.security_notice = None;
            return Err(err);
        }
        let Some(snap) = snapshot else {
            let err = "Space settings are still loading.".to_owned();
            self.security_error = Some(err.clone());
            return Err(err);
        };
        if !snap.can_edit_join_rules {
            let err = "You do not have permission to edit Space join rules.".to_owned();
            self.security_error = Some(err.clone());
            self.security_notice = None;
            return Err(err);
        }
        let validated = match validate_join_rule_for_room_version(
            join_rule,
            snap.room_version.as_deref(),
            snap.supports_knock,
            snap.supports_knock_restricted,
        ) {
            Ok(rule) => rule,
            Err(err) => {
                self.security_error = Some(err.clone());
                self.security_notice = None;
                return Err(err);
            }
        };
        self.security_error = None;
        self.security_notice = Some("Space join rule update sent.".to_owned());
        Ok(CoreCommand::UpdateRoomJoinRule {
            room_id: self.space_id.clone(),
            join_rule: validated,
        })
    }

    /// Validates Space Server ACLs with the mandatory self-lockout guard.
    pub fn prepare_apply_server_acl(
        &mut self,
        allow_raw: &str,
        deny_raw: &str,
        own_user_id: Option<&str>,
        can_edit: bool,
        busy: bool,
    ) -> Result<CoreCommand, String> {
        if busy {
            let err = "Wait for the current Space operation to finish.".to_owned();
            self.server_acl_error = Some(err.clone());
            self.server_acl_notice = None;
            return Err(err);
        }
        if !can_edit {
            let err = "You do not have permission to edit Server ACLs in this Space.".to_owned();
            self.server_acl_error = Some(err.clone());
            self.server_acl_notice = None;
            return Err(err);
        }
        if self.space_id.trim().is_empty() || self.space_id == SYNTHETIC_DM_SPACE_ID {
            let err = "Select a valid Matrix Space.".to_owned();
            self.server_acl_error = Some(err.clone());
            self.server_acl_notice = None;
            return Err(err);
        }
        let Some(own_server) = own_user_id.and_then(extract_server_name_from_user_id) else {
            let err = "Unable to verify your own homeserver name — refusing to save Server ACL."
                .to_owned();
            self.server_acl_error = Some(err.clone());
            self.server_acl_notice = None;
            return Err(err);
        };
        let proposed = RoomServerAcl {
            allow: parse_server_acl_patterns(allow_raw),
            deny: parse_server_acl_patterns(deny_raw),
            allow_ip_literals: self.server_acl_allow_ip_literals,
        };
        let validated = match validate_room_server_acl(&proposed, own_server) {
            Ok(acl) => acl,
            Err(err) => {
                self.server_acl_error = Some(err.clone());
                self.server_acl_notice = None;
                return Err(err);
            }
        };
        self.server_acl_dirty = false;
        self.server_acl_error = None;
        self.server_acl_notice = Some("Space Server ACL update sent.".to_owned());
        Ok(CoreCommand::UpdateRoomServerAcl {
            room_id: self.space_id.clone(),
            allow: validated.allow,
            deny: validated.deny,
            allow_ip_literals: validated.allow_ip_literals,
        })
    }

    /// Resets all form, confirmation, and validation state.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Marks profile inputs as user-edited and clears stale profile errors/notices.
    pub fn on_profile_field_changed(&mut self) {
        self.profile_dirty = true;
        self.profile_error = None;
        self.profile_notice = None;
    }

    /// Validates profile inputs and produces `CoreCommand::UpdateSpaceProfile`.
    pub fn prepare_save_profile(
        &mut self,
        name_raw: &str,
        topic_raw: &str,
        can_edit_profile: bool,
        busy: bool,
    ) -> Result<CoreCommand, String> {
        if busy {
            let err = "Wait for the current Space operation to finish.".to_owned();
            self.profile_error = Some(err.clone());
            self.profile_notice = None;
            return Err(err);
        }
        if !can_edit_profile {
            let err = "You do not have permission to edit this Space profile.".to_owned();
            self.profile_error = Some(err.clone());
            self.profile_notice = None;
            return Err(err);
        }
        if self.space_id.trim().is_empty() || self.space_id == SYNTHETIC_DM_SPACE_ID {
            let err = "Select a valid Matrix Space to update.".to_owned();
            self.profile_error = Some(err.clone());
            self.profile_notice = None;
            return Err(err);
        }

        let trimmed_name = name_raw.trim();
        if trimmed_name.is_empty() {
            let err = "Space name cannot be empty.".to_owned();
            self.profile_error = Some(err.clone());
            self.profile_notice = None;
            return Err(err);
        }
        if trimmed_name.chars().count() > MAX_SPACE_NAME_CHARS {
            let err = format!("Space name must be {MAX_SPACE_NAME_CHARS} characters or fewer.");
            self.profile_error = Some(err.clone());
            self.profile_notice = None;
            return Err(err);
        }

        let trimmed_topic = topic_raw.trim();
        let name_changed = trimmed_name != self.initial_name;
        let topic_changed = trimmed_topic != self.initial_topic;

        if !name_changed && !topic_changed {
            let notice = "No profile changes to save.".to_owned();
            self.profile_error = None;
            self.profile_notice = Some(notice.clone());
            return Err(notice);
        }

        let name = name_changed.then(|| trimmed_name.to_owned());
        let topic = topic_changed.then(|| trimmed_topic.to_owned());

        // Keep `initial_name`/`initial_topic` anchored to confirmed server values until
        // `SpaceSettingsLoaded` confirms the update, so retries work after server failures.
        self.profile_dirty = false;
        self.profile_error = None;
        self.profile_notice = Some("Saving Space profile...".to_owned());

        Ok(CoreCommand::UpdateSpaceProfile {
            space_id: self.space_id.clone(),
            name,
            topic,
        })
    }

    /// Validates Create Channel inputs and produces `CoreCommand::CreateSpaceChannel`.
    pub fn prepare_create_channel(
        &mut self,
        name_raw: &str,
        topic_raw: &str,
        can_manage_children: bool,
        busy: bool,
    ) -> Result<CoreCommand, String> {
        if busy {
            let err = "Wait for the current Space operation to finish.".to_owned();
            self.create_channel_error = Some(err.clone());
            return Err(err);
        }
        if !can_manage_children {
            let err = "You do not have permission to create channels in this Space.".to_owned();
            self.create_channel_error = Some(err.clone());
            return Err(err);
        }
        if self.space_id.trim().is_empty() || self.space_id == SYNTHETIC_DM_SPACE_ID {
            let err = "Select a valid Matrix Space.".to_owned();
            self.create_channel_error = Some(err.clone());
            return Err(err);
        }

        let trimmed_name = name_raw.trim();
        if trimmed_name.is_empty() {
            let err = "Channel name cannot be empty.".to_owned();
            self.create_channel_error = Some(err.clone());
            return Err(err);
        }
        if trimmed_name.chars().count() > MAX_CHANNEL_NAME_CHARS {
            let err = format!("Channel name must be {MAX_CHANNEL_NAME_CHARS} characters or fewer.");
            self.create_channel_error = Some(err.clone());
            return Err(err);
        }

        let topic_trimmed = topic_raw.trim();
        let topic = (!topic_trimmed.is_empty()).then(|| topic_trimmed.to_owned());
        self.create_channel_error = None;
        self.awaiting_channel_create_clear = true;

        Ok(CoreCommand::CreateSpaceChannel {
            space_id: self.space_id.clone(),
            name: trimmed_name.to_owned(),
            topic,
            kind: self.new_channel_kind,
            encrypted: self.new_channel_encrypted,
            suggested: self.new_channel_suggested,
            access: self.new_channel_access,
        })
    }

    /// Validates a room ID and produces `CoreCommand::AddSpaceChild`.
    pub fn prepare_add_existing_room(
        &mut self,
        room_id_raw: &str,
        spaces: &[SpaceItem],
        current_children: &[SpaceChildInfo],
        can_manage_children: bool,
        busy: bool,
    ) -> Result<CoreCommand, String> {
        if busy {
            let err = "Wait for the current Space operation to finish.".to_owned();
            self.add_existing_error = Some(err.clone());
            return Err(err);
        }
        if !can_manage_children {
            let err = "You do not have permission to add channels to this Space.".to_owned();
            self.add_existing_error = Some(err.clone());
            return Err(err);
        }
        if self.space_id.trim().is_empty() || self.space_id == SYNTHETIC_DM_SPACE_ID {
            let err = "Select a valid Matrix Space.".to_owned();
            self.add_existing_error = Some(err.clone());
            return Err(err);
        }

        let valid_child_id = match validate_room_id(room_id_raw) {
            Ok(id) => id,
            Err(err) => {
                self.add_existing_error = Some(err.clone());
                return Err(err);
            }
        };
        if valid_child_id == self.space_id || spaces.iter().any(|s| s.id == valid_child_id) {
            let err = "A Space cannot be added as a channel child here.".to_owned();
            self.add_existing_error = Some(err.clone());
            return Err(err);
        }
        if current_children.iter().any(|c| c.room_id == valid_child_id) {
            let err = "Room is already a child of this Space.".to_owned();
            self.add_existing_error = Some(err.clone());
            return Err(err);
        }

        self.add_existing_error = None;
        Ok(CoreCommand::AddSpaceChild {
            space_id: self.space_id.clone(),
            child_room_id: valid_child_id,
            suggested: self.add_existing_suggested,
        })
    }

    /// First step of two-step Leave Space confirmation.
    pub fn request_leave_confirmation(&mut self, busy: bool) -> bool {
        if busy {
            return false;
        }
        self.confirm_leave = true;
        self.profile_error = None;
        true
    }

    /// Cancels a pending Leave Space confirmation.
    pub fn cancel_leave_confirmation(&mut self) {
        self.confirm_leave = false;
    }

    /// Second step of two-step Leave Space confirmation: emits `CoreCommand::LeaveSpace`.
    pub fn confirm_leave_command(&mut self, busy: bool) -> Result<CoreCommand, String> {
        if busy {
            let err = "Wait for the current Space operation to finish.".to_owned();
            self.profile_error = Some(err.clone());
            return Err(err);
        }
        if !self.confirm_leave {
            let err = "Confirm leaving this Space before proceeding.".to_owned();
            self.profile_error = Some(err.clone());
            return Err(err);
        }
        if self.space_id.trim().is_empty() || self.space_id == SYNTHETIC_DM_SPACE_ID {
            let err = "Select a valid Matrix Space to leave.".to_owned();
            self.profile_error = Some(err.clone());
            self.confirm_leave = false;
            return Err(err);
        }
        self.confirm_leave = false;
        self.profile_error = None;
        Ok(CoreCommand::LeaveSpace {
            space_id: self.space_id.clone(),
        })
    }

    /// First step of two-step Remove Child confirmation.
    pub fn request_remove_child(&mut self, child_room_id: String, can_manage: bool, busy: bool) {
        if can_manage && !busy {
            self.pending_remove_child_id = Some(child_room_id);
        }
    }

    /// Cancels a pending Remove Child confirmation.
    pub fn cancel_remove_child(&mut self) {
        self.pending_remove_child_id = None;
    }

    /// Second step of two-step Remove Child confirmation: emits `CoreCommand::RemoveSpaceChild`.
    pub fn confirm_remove_child_command(
        &mut self,
        can_manage: bool,
        busy: bool,
    ) -> Result<CoreCommand, String> {
        if busy || !can_manage {
            return Err("Cannot remove channel right now.".to_owned());
        }
        let Some(child_room_id) = self.pending_remove_child_id.take() else {
            return Err("No channel selected for removal.".to_owned());
        };
        if self.space_id.trim().is_empty() || self.space_id == SYNTHETIC_DM_SPACE_ID {
            return Err("Select a valid Matrix Space.".to_owned());
        }
        Ok(CoreCommand::RemoveSpaceChild {
            space_id: self.space_id.clone(),
            child_room_id,
        })
    }

    /// Validates a Space power-level change for `target`, either staging a self-demotion
    /// confirmation prompt (`Ok(None)`) or returning the `CoreCommand::SetUserPowerLevel` (`Ok(Some)`).
    pub fn prepare_set_member_power_level(
        &mut self,
        snapshot: &RoomMembersSnapshot,
        local_user_id: Option<&str>,
        target: &RoomMemberItem,
        new_level: i64,
        joined_child_room_ids: Vec<String>,
        busy: bool,
    ) -> Result<Option<CoreCommand>, String> {
        if busy {
            let err = "Wait for the current Space operation to finish.".to_owned();
            self.members_error = Some(err.clone());
            return Err(err);
        }
        if self.space_id.trim().is_empty() || self.space_id == SYNTHETIC_DM_SPACE_ID {
            let err = "Select a valid Matrix Space.".to_owned();
            self.members_error = Some(err.clone());
            return Err(err);
        }
        if let Err(err) = snapshot.can_set_power_level(local_user_id, target, new_level) {
            self.members_error = Some(err.clone());
            return Err(err);
        }
        if target.power_level == new_level {
            self.members_error = None;
            self.custom_pl_target_user_id = None;
            return Ok(None);
        }
        self.members_error = None;
        if snapshot.is_self_demotion(local_user_id, target, new_level) {
            self.pending_member_action = Some(PendingSpaceMemberAction::SelfDemote {
                user_id: target.user_id.clone(),
                target_level: new_level,
            });
            return Ok(None);
        }
        self.custom_pl_target_user_id = None;
        self.pending_member_action = None;
        let cascade_child_room_ids = if self.cascade_to_children {
            joined_child_room_ids
        } else {
            Vec::new()
        };
        Ok(Some(CoreCommand::SetUserPowerLevel {
            room_id: self.space_id.clone(),
            user_id: target.user_id.clone(),
            power_level: new_level,
            cascade_child_room_ids,
        }))
    }

    /// Parses custom power level text and delegates to `prepare_set_member_power_level`.
    pub fn prepare_set_member_custom_power_level(
        &mut self,
        snapshot: &RoomMembersSnapshot,
        local_user_id: Option<&str>,
        target: &RoomMemberItem,
        raw_level: &str,
        joined_child_room_ids: Vec<String>,
        busy: bool,
    ) -> Result<Option<CoreCommand>, String> {
        let level = parse_custom_power_level(raw_level).inspect_err(|err| {
            self.members_error = Some(err.clone());
        })?;
        self.prepare_set_member_power_level(
            snapshot,
            local_user_id,
            target,
            level,
            joined_child_room_ids,
            busy,
        )
    }

    /// Confirms a pending self-demotion or Kick/Ban/Unban action inside Space Settings.
    pub fn confirm_pending_member_action(
        &mut self,
        joined_child_room_ids: Vec<String>,
        busy: bool,
    ) -> Result<Vec<CoreCommand>, String> {
        if busy {
            let err = "Wait for the current Space operation to finish.".to_owned();
            self.members_error = Some(err.clone());
            return Err(err);
        }
        let Some(action) = self.pending_member_action.take() else {
            return Err("No pending member action to confirm.".to_owned());
        };
        self.custom_pl_target_user_id = None;
        self.members_error = None;
        let cascade_child_room_ids = if self.cascade_to_children {
            joined_child_room_ids
        } else {
            Vec::new()
        };
        match action {
            PendingSpaceMemberAction::SelfDemote {
                user_id,
                target_level,
            } => Ok(vec![CoreCommand::SetUserPowerLevel {
                room_id: self.space_id.clone(),
                user_id,
                power_level: target_level,
                cascade_child_room_ids,
            }]),
            PendingSpaceMemberAction::Moderate {
                user_id,
                action,
                is_invited,
                also_remove_recent_messages,
                ..
            } => {
                let mut cmds = vec![CoreCommand::SpaceModerateUser {
                    space_id: self.space_id.clone(),
                    user_id: user_id.clone(),
                    action,
                    reason: None,
                    cascade_child_room_ids: cascade_child_room_ids.clone(),
                }];
                if also_remove_recent_messages
                    && !is_invited
                    && matches!(
                        action,
                        SpaceModerationAction::Kick | SpaceModerationAction::Ban
                    )
                {
                    for child_id in cascade_child_room_ids {
                        cmds.push(CoreCommand::RedactUserRecentMessages {
                            room_id: child_id,
                            user_id: user_id.clone(),
                            limit: None,
                            reason: None,
                        });
                    }
                }
                Ok(cmds)
            }
        }
    }
}

/// Interactive GPUI modal state for `SpaceSettingsModal`.
pub struct SpaceSettingsModalState {
    pub logic: SpaceSettingsFormState,
    pub avatar_converter: AvatarConverterState,
    pub name_input: Entity<MonoTextInput>,
    pub topic_input: Entity<MonoTextInput>,
    pub new_channel_name_input: Entity<MonoTextInput>,
    pub new_channel_topic_input: Entity<MonoTextInput>,
    pub add_room_id_input: Entity<MonoTextInput>,
    pub custom_pl_input: Entity<MonoTextInput>,
    pub custom_policy_pl_input: Entity<MonoTextInput>,
    pub acl_allow_input: Entity<MonoTextInput>,
    pub acl_deny_input: Entity<MonoTextInput>,
}

impl SpaceSettingsModalState {
    pub fn new(cx: &mut Context<RatrixShell>) -> Self {
        Self {
            logic: SpaceSettingsFormState::default(),
            avatar_converter: AvatarConverterState::new(),
            name_input: cx.new(|cx| MonoTextInput::new("Space name", false, true, cx)),
            topic_input: cx.new(|cx| MonoTextInput::new("Optional Space topic", false, true, cx)),
            new_channel_name_input: cx
                .new(|cx| MonoTextInput::new("Channel name (e.g. engineering)", false, true, cx)),
            new_channel_topic_input: cx
                .new(|cx| MonoTextInput::new("Optional channel topic", false, true, cx)),
            add_room_id_input: cx.new(|cx| MonoTextInput::new("!room_id:server", false, true, cx)),
            custom_pl_input: cx
                .new(|cx| MonoTextInput::new("PL (e.g. 25, 50, 100)", false, true, cx)),
            custom_policy_pl_input: cx
                .new(|cx| MonoTextInput::new("Custom PL (e.g. 25, 50, 100)", false, true, cx)),
            acl_allow_input: cx
                .new(|cx| MonoTextInput::new("* (comma-separated globs)", false, true, cx)),
            acl_deny_input: cx
                .new(|cx| MonoTextInput::new("bad.server.org, *.spam.net", false, true, cx)),
        }
    }

    pub fn open_for_space(
        &mut self,
        space_id: String,
        initial_tab: SpaceSettingsTab,
        space: Option<&SpaceItem>,
        space_topic: &str,
        snapshot: Option<&SpaceSettingsSnapshot>,
        cx: &mut Context<RatrixShell>,
    ) {
        self.avatar_converter.clear(None, cx);
        let (name, topic) =
            self.logic
                .open_for_space(space_id, initial_tab, space, space_topic, snapshot);
        let default_acl = RoomServerAcl::default_allow_all();
        let acl = snapshot
            .and_then(|s| s.server_acl.as_ref())
            .unwrap_or(&default_acl);
        let allow_text = format_server_acl_list(&acl.allow);
        let deny_text = format_server_acl_list(&acl.deny);
        self.name_input.update(cx, |inp, cx| inp.set_text(name, cx));
        self.topic_input
            .update(cx, |inp, cx| inp.set_text(topic, cx));
        self.new_channel_name_input
            .update(cx, |inp, cx| inp.clear(cx));
        self.new_channel_topic_input
            .update(cx, |inp, cx| inp.clear(cx));
        self.add_room_id_input.update(cx, |inp, cx| inp.clear(cx));
        self.custom_pl_input.update(cx, |inp, cx| inp.clear(cx));
        self.custom_policy_pl_input
            .update(cx, |inp, cx| inp.clear(cx));
        self.acl_allow_input
            .update(cx, |inp, cx| inp.set_text(allow_text, cx));
        self.acl_deny_input
            .update(cx, |inp, cx| inp.set_text(deny_text, cx));
    }

    pub fn hydrate_from_snapshot(
        &mut self,
        snapshot: &SpaceSettingsSnapshot,
        cx: &mut Context<RatrixShell>,
    ) {
        let clear_new_channel_inputs = self.logic.awaiting_channel_create_clear
            && !snapshot.busy
            && snapshot.last_error.is_none();
        let should_hydrate_acl = !snapshot.busy
            && snapshot.last_error.is_none()
            && (!self.logic.server_acl_hydrated_from_snapshot || !self.logic.server_acl_dirty);
        if let Some((name, topic)) = self.logic.hydrate_from_snapshot(snapshot) {
            self.name_input.update(cx, |inp, cx| inp.set_text(name, cx));
            self.topic_input
                .update(cx, |inp, cx| inp.set_text(topic, cx));
        }
        if should_hydrate_acl {
            let default_acl = RoomServerAcl::default_allow_all();
            let acl = snapshot.server_acl.as_ref().unwrap_or(&default_acl);
            let allow_text = format_server_acl_list(&acl.allow);
            let deny_text = format_server_acl_list(&acl.deny);
            self.acl_allow_input
                .update(cx, |inp, cx| inp.set_text(allow_text, cx));
            self.acl_deny_input
                .update(cx, |inp, cx| inp.set_text(deny_text, cx));
        }
        if clear_new_channel_inputs {
            self.logic.awaiting_channel_create_clear = false;
            self.new_channel_name_input
                .update(cx, |inp, cx| inp.clear(cx));
            self.new_channel_topic_input
                .update(cx, |inp, cx| inp.clear(cx));
        }
    }

    pub fn focus_profile(&self, window: &mut Window, cx: &mut App) {
        let handle = self.name_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    pub fn focus_create_channel(&self, window: &mut Window, cx: &mut App) {
        let handle = self.new_channel_name_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    pub fn reset(&mut self, cx: &mut Context<RatrixShell>) {
        self.logic.reset();
        self.avatar_converter.clear(None, cx);
        self.name_input.update(cx, |inp, cx| inp.clear(cx));
        self.topic_input.update(cx, |inp, cx| inp.clear(cx));
        self.new_channel_name_input
            .update(cx, |inp, cx| inp.clear(cx));
        self.new_channel_topic_input
            .update(cx, |inp, cx| inp.clear(cx));
        self.add_room_id_input.update(cx, |inp, cx| inp.clear(cx));
        self.custom_pl_input.update(cx, |inp, cx| inp.clear(cx));
        self.custom_policy_pl_input
            .update(cx, |inp, cx| inp.clear(cx));
        self.acl_allow_input.update(cx, |inp, cx| inp.clear(cx));
        self.acl_deny_input.update(cx, |inp, cx| inp.clear(cx));
    }

    pub fn handle_profile_field_event(
        &mut self,
        idx: usize,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<RatrixShell>,
    ) -> bool {
        match event {
            InputEvent::Changed => {
                self.logic.on_profile_field_changed();
                false
            }
            InputEvent::TabNext | InputEvent::TabPrev => {
                let next = (idx + 1) % 2;
                let handle = if next == 0 {
                    self.name_input.read(cx).focus_handle(cx)
                } else {
                    self.topic_input.read(cx).focus_handle(cx)
                };
                window.focus(&handle, cx);
                false
            }
            InputEvent::Submit => true,
            _ => false,
        }
    }

    pub fn handle_create_channel_field_event(
        &mut self,
        idx: usize,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<RatrixShell>,
    ) -> bool {
        match event {
            InputEvent::Changed => {
                self.logic.create_channel_error = None;
                false
            }
            InputEvent::TabNext | InputEvent::TabPrev => {
                let next = (idx + 1) % 2;
                let handle = if next == 0 {
                    self.new_channel_name_input.read(cx).focus_handle(cx)
                } else {
                    self.new_channel_topic_input.read(cx).focus_handle(cx)
                };
                window.focus(&handle, cx);
                false
            }
            InputEvent::Submit => true,
            _ => false,
        }
    }
}

pub fn render_space_settings_modal(
    shell: &mut RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let space_id = shell.space_settings_form.logic.space_id.clone();
    let space = shell
        .state()
        .spaces
        .iter()
        .find(|s| s.id == space_id)
        .cloned();
    let snapshot = shell.state().space_settings_for(&space_id).cloned();
    let busy = is_space_settings_busy(snapshot.as_ref());
    let can_edit_profile = snapshot.as_ref().is_some_and(|s| s.can_edit_profile);
    let can_manage_children = snapshot.as_ref().is_some_and(|s| s.can_manage_children);
    let last_error = snapshot.as_ref().and_then(|s| s.last_error.clone());

    let display_name = snapshot
        .as_ref()
        .map(|s| s.name.clone())
        .filter(|n| !n.trim().is_empty())
        .or_else(|| space.as_ref().map(|s| s.name.clone()))
        .unwrap_or_else(|| shell.space_settings_form.logic.initial_name.clone());
    let display_topic = snapshot
        .as_ref()
        .map(|s| s.topic.clone())
        .or_else(|| shell.state().space_topic(&space_id).map(str::to_owned))
        .unwrap_or_else(|| shell.space_settings_form.logic.initial_topic.clone());
    let avatar_url = snapshot
        .as_ref()
        .and_then(|s| s.avatar_url.clone())
        .or_else(|| shell.state().space_avatar_url(&space_id).map(str::to_owned));
    let space_code = space
        .as_ref()
        .map(|s| s.code.clone())
        .unwrap_or_else(|| SpaceItem::derive_code(&display_name));
    let children_count = snapshot.as_ref().map_or(0, |s| s.children.len());
    let members_snapshot = shell.state().room_members_for(&space_id).cloned();
    let members_count = members_snapshot.as_ref().map_or(0, |s| s.members.len());

    let active_tab = shell.space_settings_form.logic.active_tab;
    let nav_items: Vec<AnyElement> = SpaceSettingsTab::ALL
        .into_iter()
        .map(|tab| {
            let label = match tab {
                SpaceSettingsTab::Channels if snapshot.is_some() => {
                    format!("{} ({children_count})", tab.label())
                }
                SpaceSettingsTab::Members if members_snapshot.is_some() => {
                    format!("{} ({members_count})", tab.label())
                }
                _ => tab.label().to_owned(),
            };
            render_nav_tab_item(
                SharedString::from(format!("space-settings-tab-{tab:?}")),
                label,
                tab == active_tab,
                cx.listener(move |this, _, window, cx| {
                    this.space_settings_form.logic.switch_tab(tab);
                    this.space_settings_form
                        .custom_pl_input
                        .update(cx, |inp, cx| inp.clear(cx));
                    match tab {
                        SpaceSettingsTab::Profile => {
                            this.space_settings_form.focus_profile(window, cx);
                        }
                        SpaceSettingsTab::Channels => {
                            this.space_settings_form.focus_create_channel(window, cx);
                        }
                        SpaceSettingsTab::Members => {
                            let sid = this.space_settings_form.logic.space_id.clone();
                            if !sid.is_empty() {
                                this.dispatch(CoreCommand::FetchRoomMembers { room_id: sid });
                            }
                        }
                        SpaceSettingsTab::Security | SpaceSettingsTab::Permissions => {
                            let sid = this.space_settings_form.logic.space_id.clone();
                            if !sid.is_empty() && this.state().space_settings_for(&sid).is_none() {
                                this.dispatch(CoreCommand::FetchSpaceSettings { space_id: sid });
                            }
                        }
                    }
                    cx.notify();
                }),
            )
        })
        .collect();

    let tab_body = match active_tab {
        SpaceSettingsTab::Profile => render_profile_tab(
            shell,
            &space_id,
            snapshot.as_ref(),
            &display_name,
            &display_topic,
            space_code,
            avatar_url.as_deref(),
            can_edit_profile,
            busy,
            cx,
        ),
        SpaceSettingsTab::Channels => render_channels_tab(
            shell,
            &shell.space_settings_form,
            snapshot.as_ref(),
            can_manage_children,
            busy,
            cx,
        ),
        SpaceSettingsTab::Members => render_members_tab(
            shell,
            &shell.space_settings_form,
            members_snapshot.as_ref(),
            busy,
            cx,
        ),
        SpaceSettingsTab::Security => render_security_tab(
            shell,
            &shell.space_settings_form,
            snapshot.as_ref(),
            busy,
            cx,
        ),
        SpaceSettingsTab::Permissions => {
            let local_pl = snapshot
                .as_ref()
                .map(|s| s.local_power_level)
                .or_else(|| members_snapshot.as_ref().map(|m| m.local_power_level))
                .unwrap_or(0);
            render_power_levels_editor(
                PowerLevelsEditorOwner::SpaceSettings,
                &shell.space_settings_form.logic.power_levels_editor,
                &shell.space_settings_form.custom_policy_pl_input,
                local_pl,
                busy,
                cx,
            )
        }
    };

    let perm_profile_tag = if snapshot.is_none() {
        "..."
    } else if can_edit_profile {
        "EDIT"
    } else {
        "RO"
    };
    let perm_children_tag = if snapshot.is_none() {
        "..."
    } else if can_manage_children {
        "MANAGE"
    } else {
        "RO"
    };

    div()
        .id("space-settings-modal-backdrop")
        .occlude()
        .absolute()
        .inset_0()
        .bg(modal_scrim_bg())
        .flex()
        .items_center()
        .justify_center()
        .p(px(spacing::SPACE_6))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                this.close_modal(window, cx);
            }),
        )
        .child(
            div()
                .id("space-settings-modal-panel")
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .w(px(SPACE_SETTINGS_MODAL_WIDTH))
                .h(px(SPACE_SETTINGS_MODAL_HEIGHT))
                .max_w_full()
                .max_h_full()
                .overflow_hidden()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_BRIGHT))
                .flex()
                .flex_col()
                .child(div().flex_shrink_0().child(mono_modal_header(
                    SharedString::from(format!("SPACE SETTINGS · {display_name}")),
                    "space-settings-modal-close-btn",
                    cx.listener(|this, _, window, cx| {
                        this.close_modal(window, cx);
                    }),
                )))
                .when(busy, |panel| {
                    panel.child(
                        div()
                            .flex_shrink_0()
                            .px(px(spacing::SPACE_4))
                            .py(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::BG_BASE))
                            .border_b_1()
                            .border_color(mono_rgb(palette::BORDER_STRONG))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .child("WORKING..."),
                    )
                })
                .when_some(last_error, |panel, err| {
                    panel.child(
                        div()
                            .flex_shrink_0()
                            .px(px(spacing::SPACE_4))
                            .py(px(spacing::SPACE_2))
                            .bg(mono_rgb(palette::BG_BASE))
                            .border_b_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .child(render_error_banner(err)),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        // Left Navigation Rail
                        .child(
                            div()
                                .w(px(SPACE_SETTINGS_NAV_WIDTH))
                                .flex_shrink_0()
                                .h_full()
                                .bg(mono_rgb(palette::BG_BASE))
                                .border_r_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .flex()
                                .flex_col()
                                .justify_between()
                                .child(
                                    div()
                                        .p(px(spacing::SPACE_2))
                                        .flex()
                                        .flex_col()
                                        .gap(px(spacing::SPACE_1))
                                        .children(nav_items),
                                )
                                .child(
                                    div()
                                        .p(px(spacing::SPACE_3))
                                        .border_t_1()
                                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                        .flex()
                                        .flex_col()
                                        .gap(px(spacing::SPACE_MICRO))
                                        .child(
                                            div()
                                                .truncate()
                                                .font_family(typography::FONT_TABULAR_MONO)
                                                .text_size(px(typography::TEXT_2XS))
                                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                                .child(SharedString::from(space_id)),
                                        )
                                        .child(
                                            div()
                                                .font_family(typography::FONT_TABULAR_MONO)
                                                .text_size(px(typography::TEXT_2XS))
                                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                                .child(SharedString::from(format!(
                                                    "PROFILE: {perm_profile_tag}"
                                                ))),
                                        )
                                        .child(
                                            div()
                                                .font_family(typography::FONT_TABULAR_MONO)
                                                .text_size(px(typography::TEXT_2XS))
                                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                                .child(SharedString::from(format!(
                                                    "CHANNELS: {perm_children_tag}"
                                                ))),
                                        ),
                                ),
                        )
                        // Scrollable Right Content Pane
                        .child(
                            div()
                                .id("space-settings-content-scroll")
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .overflow_y_scroll()
                                .p(px(spacing::SPACE_4))
                                .child(tab_body),
                        ),
                ),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_profile_tab(
    shell: &mut RatrixShell,
    space_id: &str,
    snapshot: Option<&SpaceSettingsSnapshot>,
    display_name: &str,
    display_topic: &str,
    space_code: String,
    avatar_url: Option<&str>,
    can_edit_profile: bool,
    busy: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let can_save = can_edit_space_profile(snapshot);
    let avatar_subtitle = avatar_url
        .map(|url| format!("Active: {url}"))
        .unwrap_or_else(|| "PNG, JPEG, GIF, WebP, BMP, ICO, TGA, PNM, QOI, or SVG".to_owned());
    let avatar_el = render_avatar_or_monogram(
        shell,
        SharedString::from(format!("space-settings-avatar-{space_id}")),
        avatar_url,
        &space_code,
        40.0,
    );
    let form = &shell.space_settings_form;
    let converter_panel = render_avatar_converter_panel(
        AvatarTarget::Space(space_id.to_owned()),
        &form.avatar_converter,
        can_edit_profile,
        busy,
        cx,
    );

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_3))
        .child(mono_section_overline("SPACE AVATAR"))
        .child(
            div()
                .p(px(spacing::SPACE_2))
                .bg(mono_rgb(palette::BG_BASE))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_3))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(avatar_el)
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_MICRO))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_SM))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .truncate()
                                        .child(SharedString::from(display_name.to_owned())),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .truncate()
                                        .child(SharedString::from(avatar_subtitle)),
                                ),
                        ),
                )
                .when(can_save, |row| {
                    row.child(
                        mono_framed_action_button(
                            "space-settings-change-avatar-btn",
                            "[CHANGE AVATAR]",
                        )
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.pick_space_settings_avatar(cx);
                        })),
                    )
                })
                .when(!can_save, |row| {
                    row.child(if busy && can_edit_profile {
                        render_disabled_mono_button(
                            "space-settings-change-avatar-disabled",
                            "[CHANGE AVATAR]",
                        )
                    } else {
                        div()
                            .flex_shrink_0()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child("Read-only")
                            .into_any_element()
                    })
                }),
        )
        .when_some(converter_panel, |col, panel| col.child(panel))
        .when_some(form.logic.avatar_notice.clone(), |col, notice| {
            col.child(render_status_notice_box(notice))
        })
        .child(mono_hairline_h())
        .child(mono_section_overline("SPACE PROFILE"))
        .when(snapshot.is_some() && !can_edit_profile && !busy, |col| {
            col.child(render_status_notice_box(
                "Read-only: you lack power level to edit Space name, topic, or avatar.".to_owned(),
            ))
        })
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(render_field_label("SPACE NAME"))
                .when(can_edit_profile, |f| f.child(form.name_input.clone()))
                .when(!can_edit_profile, |f| {
                    f.child(render_readonly_field_box(if display_name.is_empty() {
                        "—"
                    } else {
                        display_name
                    }))
                }),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(render_field_label("SPACE TOPIC"))
                .when(can_edit_profile, |f| f.child(form.topic_input.clone()))
                .when(!can_edit_profile, |f| {
                    f.child(render_readonly_field_box(
                        if display_topic.trim().is_empty() {
                            "No topic set."
                        } else {
                            display_topic
                        },
                    ))
                }),
        )
        .when_some(form.logic.profile_error.clone(), |col, err| {
            col.child(render_error_banner(err))
        })
        .when_some(form.logic.profile_notice.clone(), |col, notice| {
            col.child(render_status_notice_box(notice))
        })
        .when(can_edit_profile, |col| {
            let save_btn = if can_save {
                mono_cta_button("space-settings-save-profile-btn", "[SAVE PROFILE]", true)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.submit_space_settings_profile(cx);
                    }))
                    .into_any_element()
            } else {
                mono_cta_button("space-settings-save-profile-btn", "[SAVE PROFILE]", false)
                    .into_any_element()
            };
            col.child(div().flex().items_center().justify_end().child(save_btn))
        })
        .child(mono_hairline_h())
        .child(render_danger_zone_section(form, busy, cx))
        .into_any_element()
}

fn render_danger_zone_section(
    form: &SpaceSettingsModalState,
    busy: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let confirm_leave = form.logic.confirm_leave;

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_2))
        .child(mono_section_overline("DANGER ZONE"))
        .when(!confirm_leave, |col| {
            let leave_btn = if busy {
                render_disabled_mono_button("space-settings-leave-btn", "[LEAVE SPACE]")
            } else {
                mono_framed_action_button("space-settings-leave-btn", "[LEAVE SPACE]")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let busy = this
                            .state()
                            .space_settings_for(&this.space_settings_form.logic.space_id)
                            .is_some_and(|s| s.busy);
                        this.space_settings_form
                            .logic
                            .request_leave_confirmation(busy);
                        cx.notify();
                    }))
                    .into_any_element()
            };
            col.child(
                div()
                    .p(px(spacing::SPACE_2))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .font_family(typography::FONT_UI_SANS)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child("Leave this Space. Joined child rooms stay in your room list."),
                    )
                    .child(leave_btn),
            )
        })
        .when(confirm_leave, |col| {
            col.child(
                div()
                    .p(px(spacing::SPACE_2))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_l_2()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .child("Confirm leaving this Space?"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                mono_ghost_button("space-settings-leave-cancel-btn", "[CANCEL]")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.space_settings_form.logic.cancel_leave_confirmation();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                mono_cta_button(
                                    "space-settings-leave-confirm-btn",
                                    "[CONFIRM LEAVE]",
                                    !busy,
                                )
                                .when(!busy, |btn| {
                                    btn.on_click(cx.listener(|this, _, window, cx| {
                                        this.confirm_leave_space_settings(window, cx);
                                    }))
                                }),
                            ),
                    ),
            )
        })
        .into_any_element()
}

fn render_channels_tab(
    shell: &RatrixShell,
    form: &SpaceSettingsModalState,
    snapshot: Option<&SpaceSettingsSnapshot>,
    can_manage_children: bool,
    busy: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state();
    let space_id = form.logic.space_id.clone();
    let children = snapshot.map(|s| s.children.as_slice()).unwrap_or(&[]);
    let children_len = children.len();
    let pending_remove_id = form.logic.pending_remove_child_id.as_deref();

    let child_rows: Vec<AnyElement> = children
        .iter()
        .enumerate()
        .map(|(idx, child)| {
            render_child_row(
                idx,
                children_len,
                child,
                can_manage_children,
                busy,
                pending_remove_id == Some(child.room_id.as_str()),
                cx,
            )
        })
        .collect();

    let candidates =
        filter_addable_existing_rooms(&space_id, &state.spaces, &state.rooms, children);

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_3))
        .when(snapshot.is_some() && !can_manage_children && !busy, |col| {
            col.child(render_status_notice_box(
                "Read-only: you lack power level to manage m.space.child entries.".to_owned(),
            ))
        })
        // 1. Current Children (m.space.child)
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
                        .gap(px(spacing::SPACE_2))
                        .child(mono_section_overline("SPACE CHANNELS (M.SPACE.CHILD)"))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(SharedString::from(format!("{children_len} total"))),
                        ),
                )
                .child(
                    div()
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .flex_col()
                        .when(child_rows.is_empty(), |box_el| {
                            box_el.child(
                                div()
                                    .p(px(spacing::SPACE_3))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child(if snapshot.is_none() || busy {
                                        "Loading Space channels..."
                                    } else {
                                        "No channels in this Space yet."
                                    }),
                            )
                        })
                        .when(!child_rows.is_empty(), |box_el| box_el.children(child_rows)),
                ),
        )
        .when(can_manage_children, |col| {
            col.child(mono_hairline_h())
                .child(render_create_channel_panel(form, busy, cx))
                .child(mono_hairline_h())
                .child(render_add_existing_room_panel(form, &candidates, busy, cx))
        })
        .into_any_element()
}

fn render_child_row(
    idx: usize,
    total_len: usize,
    child: &SpaceChildInfo,
    can_manage: bool,
    busy: bool,
    confirm_remove: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let kind_badge = if child.is_voice { "[VOICE]" } else { "[TEXT]" };
    let meta_line = match child.order.as_deref() {
        Some(ord) if !ord.is_empty() => format!("{} · order: {ord}", child.room_id),
        _ => child.room_id.clone(),
    };
    let can_up = can_move_child_up(idx, can_manage, busy);
    let can_down = can_move_child_down(idx, total_len, can_manage, busy);

    let room_id_up = child.room_id.clone();
    let room_id_down = child.room_id.clone();
    let room_id_suggested = child.room_id.clone();
    let next_suggested = !child.suggested;
    let room_id_remove = child.room_id.clone();

    div()
        .id(SharedString::from(format!(
            "space-settings-child-row-{idx}"
        )))
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_2))
        .border_b_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_1))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex_shrink_0()
                                .px(px(spacing::SPACE_1))
                                .border_1()
                                .border_color(mono_rgb(palette::BORDER_STRONG))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child(kind_badge),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .truncate()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .child(SharedString::from(child.name.clone())),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child(SharedString::from(meta_line)),
                                ),
                        ),
                )
                .when(!can_manage && child.suggested, |row| {
                    row.child(
                        div()
                            .flex_shrink_0()
                            .px(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::PURE_WHITE))
                            .text_color(mono_rgb(palette::INVERT_FG))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .child("[SUGGESTED]"),
                    )
                })
                .when(can_manage, |row| {
                    let up_btn = if can_up {
                        if let Some(target_idx) = reorder_up_target(idx) {
                            mono_framed_action_button(
                                SharedString::from(format!("space-child-up-{idx}")),
                                "[↑]",
                            )
                            .px(px(spacing::SPACE_1))
                            .on_click(cx.listener(move |this, _, _, _| {
                                this.dispatch_space_reorder_child(room_id_up.clone(), target_idx);
                            }))
                            .into_any_element()
                        } else {
                            render_disabled_mono_button(
                                SharedString::from(format!("space-child-up-{idx}")),
                                "[↑]",
                            )
                        }
                    } else {
                        render_disabled_mono_button(
                            SharedString::from(format!("space-child-up-{idx}")),
                            "[↑]",
                        )
                    };

                    let down_btn = if can_down {
                        if let Some(target_idx) = reorder_down_target(idx, total_len) {
                            mono_framed_action_button(
                                SharedString::from(format!("space-child-down-{idx}")),
                                "[↓]",
                            )
                            .px(px(spacing::SPACE_1))
                            .on_click(cx.listener(move |this, _, _, _| {
                                this.dispatch_space_reorder_child(room_id_down.clone(), target_idx);
                            }))
                            .into_any_element()
                        } else {
                            render_disabled_mono_button(
                                SharedString::from(format!("space-child-down-{idx}")),
                                "[↓]",
                            )
                        }
                    } else {
                        render_disabled_mono_button(
                            SharedString::from(format!("space-child-down-{idx}")),
                            "[↓]",
                        )
                    };

                    let suggested_btn = if busy {
                        render_disabled_mono_button(
                            SharedString::from(format!("space-child-sugg-{idx}")),
                            "[SUGGESTED]",
                        )
                    } else {
                        mono_toggle_button(
                            SharedString::from(format!("space-child-sugg-{idx}")),
                            "[SUGGESTED]",
                            child.suggested,
                        )
                        .px(px(spacing::SPACE_1))
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.dispatch_space_toggle_child_suggested(
                                room_id_suggested.clone(),
                                next_suggested,
                            );
                        }))
                        .into_any_element()
                    };

                    let remove_controls = if confirm_remove {
                        div()
                            .flex()
                            .items_center()
                            .gap(px(spacing::SPACE_1))
                            .child(
                                mono_ghost_button(
                                    SharedString::from(format!("space-child-rem-cancel-{idx}")),
                                    "[CANCEL]",
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.space_settings_form.logic.cancel_remove_child();
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                mono_cta_button(
                                    SharedString::from(format!("space-child-rem-confirm-{idx}")),
                                    "[CONFIRM]",
                                    !busy,
                                )
                                .when(!busy, |btn| {
                                    btn.on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_space_remove_child(cx);
                                    }))
                                }),
                            )
                            .into_any_element()
                    } else if busy {
                        render_disabled_mono_button(
                            SharedString::from(format!("space-child-remove-{idx}")),
                            "[REMOVE]",
                        )
                    } else {
                        mono_ghost_button(
                            SharedString::from(format!("space-child-remove-{idx}")),
                            "[REMOVE]",
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.space_settings_form.logic.request_remove_child(
                                room_id_remove.clone(),
                                true,
                                false,
                            );
                            cx.notify();
                        }))
                        .into_any_element()
                    };

                    row.child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(spacing::SPACE_1))
                            .child(up_btn)
                            .child(down_btn)
                            .child(suggested_btn)
                            .child(remove_controls),
                    )
                }),
        )
        .into_any_element()
}

fn render_create_channel_panel(
    form: &SpaceSettingsModalState,
    busy: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let kind = form.logic.new_channel_kind;
    let encrypted = form.logic.new_channel_encrypted;
    let suggested = form.logic.new_channel_suggested;
    let access = form.logic.new_channel_access;

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_2))
        .child(mono_section_overline("CREATE CHANNEL"))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .child(
                    mono_toggle_button(
                        "space-settings-new-chan-text",
                        "[TEXT]",
                        kind == SpaceChannelKind::Text,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.space_settings_form.logic.new_channel_kind = SpaceChannelKind::Text;
                        this.space_settings_form.logic.create_channel_error = None;
                        cx.notify();
                    })),
                )
                .child(
                    mono_toggle_button(
                        "space-settings-new-chan-voice",
                        "[VOICE]",
                        kind == SpaceChannelKind::Voice,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.space_settings_form.logic.new_channel_kind = SpaceChannelKind::Voice;
                        this.space_settings_form.logic.create_channel_error = None;
                        cx.notify();
                    })),
                )
                .child(
                    mono_toggle_button(
                        "space-settings-new-chan-e2ee",
                        if encrypted {
                            "[E2EE: ON]"
                        } else {
                            "[E2EE: OFF]"
                        },
                        encrypted,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        let cur = this.space_settings_form.logic.new_channel_encrypted;
                        this.space_settings_form.logic.new_channel_encrypted = !cur;
                        cx.notify();
                    })),
                )
                .child(
                    mono_toggle_button(
                        "space-settings-new-chan-suggested",
                        if suggested {
                            "[SUGGESTED: ON]"
                        } else {
                            "[SUGGESTED: OFF]"
                        },
                        suggested,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        let cur = this.space_settings_form.logic.new_channel_suggested;
                        this.space_settings_form.logic.new_channel_suggested = !cur;
                        cx.notify();
                    })),
                ),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .child(render_field_label("ACCESS:"))
                .child(
                    mono_toggle_button(
                        "space-settings-new-chan-access-space",
                        "[SPACE MEMBERS]",
                        access == SpaceChannelAccess::SpaceMembers,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.space_settings_form.logic.new_channel_access =
                            SpaceChannelAccess::SpaceMembers;
                        cx.notify();
                    })),
                )
                .child(
                    mono_toggle_button(
                        "space-settings-new-chan-access-invite",
                        "[INVITE ONLY]",
                        access == SpaceChannelAccess::InviteOnly,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.space_settings_form.logic.new_channel_access =
                            SpaceChannelAccess::InviteOnly;
                        cx.notify();
                    })),
                )
                .child(
                    mono_toggle_button(
                        "space-settings-new-chan-access-public",
                        "[PUBLIC]",
                        access == SpaceChannelAccess::Public,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.space_settings_form.logic.new_channel_access =
                            SpaceChannelAccess::Public;
                        cx.notify();
                    })),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(render_field_label("CHANNEL NAME (REQUIRED)"))
                .child(form.new_channel_name_input.clone()),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(render_field_label("CHANNEL TOPIC (OPTIONAL)"))
                .child(form.new_channel_topic_input.clone()),
        )
        .when_some(form.logic.create_channel_error.clone(), |col, err| {
            col.child(render_error_banner(err))
        })
        .child(
            div().flex().items_center().justify_end().child(
                mono_cta_button(
                    "space-settings-create-channel-btn",
                    "[CREATE CHANNEL]",
                    !busy,
                )
                .when(!busy, |btn| {
                    btn.on_click(cx.listener(|this, _, _, cx| {
                        this.submit_space_settings_create_channel(cx);
                    }))
                }),
            ),
        )
        .into_any_element()
}

fn render_add_existing_room_panel(
    form: &SpaceSettingsModalState,
    candidates: &[&RoomItem],
    busy: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let suggested = form.logic.add_existing_suggested;
    let candidate_rows: Vec<AnyElement> = candidates
        .iter()
        .enumerate()
        .map(|(idx, room)| {
            let badge = if room.kind == RoomKind::Voice {
                "[VOICE]"
            } else {
                "[TEXT]"
            };
            let room_id = room.id.clone();
            let add_btn = if busy {
                render_disabled_mono_button(
                    SharedString::from(format!("space-settings-add-cand-{idx}")),
                    "[ADD TO SPACE]",
                )
            } else {
                mono_framed_action_button(
                    SharedString::from(format!("space-settings-add-cand-{idx}")),
                    "[ADD TO SPACE]",
                )
                .flex_shrink_0()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.dispatch_space_add_existing_room(room_id.clone(), cx);
                }))
                .into_any_element()
            };

            div()
                .id(SharedString::from(format!(
                    "space-settings-candidate-row-{idx}"
                )))
                .px(px(spacing::SPACE_2))
                .py(px(spacing::SPACE_1))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child(badge),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .child(SharedString::from(room.name.clone())),
                        )
                        .child(
                            div()
                                .max_w(px(160.0))
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(SharedString::from(room.id.clone())),
                        ),
                )
                .child(add_btn)
                .into_any_element()
        })
        .collect();

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_2))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(mono_section_overline("ADD EXISTING ROOM"))
                .child(
                    mono_toggle_button(
                        "space-settings-add-existing-suggested",
                        if suggested {
                            "[SUGGESTED: ON]"
                        } else {
                            "[SUGGESTED: OFF]"
                        },
                        suggested,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        let cur = this.space_settings_form.logic.add_existing_suggested;
                        this.space_settings_form.logic.add_existing_suggested = !cur;
                        cx.notify();
                    })),
                ),
        )
        .child(
            div()
                .id("space-settings-candidates-scroll")
                .max_h(px(150.0))
                .overflow_y_scroll()
                .bg(mono_rgb(palette::BG_BASE))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                .when(candidate_rows.is_empty(), |box_el| {
                    box_el.child(
                        div()
                            .p(px(spacing::SPACE_2))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child("No other joined rooms available to add."),
                    )
                })
                .when(!candidate_rows.is_empty(), |box_el| {
                    box_el.children(candidate_rows)
                }),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(form.add_room_id_input.clone()),
                )
                .child(if busy {
                    render_disabled_mono_button("space-settings-add-raw-room-btn", "[ADD TO SPACE]")
                } else {
                    mono_framed_action_button("space-settings-add-raw-room-btn", "[ADD TO SPACE]")
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.submit_space_settings_add_raw_room(cx);
                        }))
                        .into_any_element()
                }),
        )
        .when_some(form.logic.add_existing_error.clone(), |col, err| {
            col.child(render_error_banner(err))
        })
        .into_any_element()
}

fn format_space_member_pl_badge(member: &RoomMemberItem) -> String {
    if member.is_privileged_creator() {
        "CREATOR".to_owned()
    } else if member.membership == RoomMemberMembership::Invited {
        "INVITED".to_owned()
    } else {
        match member.role {
            RoomMemberRole::Admin => format!("ADMIN ({})", member.power_level),
            RoomMemberRole::Moderator => format!("MOD ({})", member.power_level),
            RoomMemberRole::Member => format!("PL {}", member.power_level),
        }
    }
}

fn render_members_tab(
    shell: &RatrixShell,
    form: &SpaceSettingsModalState,
    members_snapshot: Option<&RoomMembersSnapshot>,
    busy: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state();
    let space_id = form.logic.space_id.clone();
    let own_user_id = state.auth.user_id();
    let is_loading = state.loading_members_room_id.as_deref() == Some(space_id.as_str());
    let joined_child_count = state
        .rooms
        .iter()
        .filter(|r| !r.is_direct && !r.is_invited && r.space_id == space_id)
        .count();
    let cascade = form.logic.cascade_to_children;
    let cascade_report: Option<SpaceCascadeReport> = state
        .last_space_cascade_report
        .as_ref()
        .filter(|r| r.space_id == space_id)
        .cloned();
    let pending_action = form.logic.pending_member_action.clone();
    let custom_pl_target = form.logic.custom_pl_target_user_id.as_deref();

    let scope_label = if cascade {
        format!("[SCOPE: SPACE + {joined_child_count} CHANNELS]")
    } else {
        "[SCOPE: SPACE ONLY]".to_owned()
    };

    let Some(snap) = members_snapshot else {
        return div()
            .flex()
            .flex_col()
            .gap(px(spacing::SPACE_3))
            .child(mono_section_overline("SPACE MEMBERS & POWER LEVELS"))
            .child(render_status_notice_box(if is_loading {
                "Loading Space members and power levels...".to_owned()
            } else {
                "No member snapshot loaded yet.".to_owned()
            }))
            .child(div().flex().items_center().justify_end().child(
                mono_framed_action_button("space-members-retry-btn", "[REFRESH MEMBERS]").on_click(
                    cx.listener(move |this, _, _, _| {
                        let sid = this.space_settings_form.logic.space_id.clone();
                        if !sid.is_empty() {
                            this.dispatch(CoreCommand::FetchRoomMembers { room_id: sid });
                        }
                    }),
                ),
            ))
            .into_any_element();
    };

    let grouped = group_room_members(&snap.members);
    let local_pl_label = if snap.is_local_privileged_creator() {
        "CREATOR (IMMUTABLE)".to_owned()
    } else {
        format!("PL {}", snap.local_power_level)
    };
    let thresholds_line = format!(
        "Your level: {local_pl_label} · Invite ≥ {} · Kick ≥ {} · Ban ≥ {} · Roles ≥ {}",
        snap.invite_level, snap.kick_level, snap.ban_level, snap.power_levels_event_level
    );

    let mut content = div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_3))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(mono_section_overline("SPACE MEMBERS & POWER LEVELS"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .child(
                            mono_toggle_button(
                                "space-members-cascade-toggle",
                                SharedString::from(scope_label),
                                cascade,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                let cur = this.space_settings_form.logic.cascade_to_children;
                                this.space_settings_form.logic.cascade_to_children = !cur;
                                cx.notify();
                            })),
                        )
                        .child(
                            mono_ghost_button("space-members-refresh-btn", "[REFRESH]").on_click(
                                cx.listener(|this, _, _, _| {
                                    let sid = this.space_settings_form.logic.space_id.clone();
                                    if !sid.is_empty() {
                                        this.dispatch(CoreCommand::FetchRoomMembers {
                                            room_id: sid,
                                        });
                                    }
                                }),
                            ),
                        ),
                ),
        )
        .child(render_status_notice_box(thresholds_line))
        .when(cascade, |col| {
            col.child(
                div()
                    .font_family(typography::FONT_UI_SANS)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                    .child("Cascade enabled: role and moderation changes will also apply to joined child channels where you have permission (partial failures are reported below)."),
            )
        })
        .when_some(form.logic.members_error.clone(), |col, err| {
            col.child(render_error_banner(err))
        })
        .when_some(cascade_report, |col, report| {
            let border_color = if report.has_failures() {
                mono_rgb(palette::BORDER_BRIGHT)
            } else {
                mono_rgb(palette::BORDER_STRONG)
            };
            col.child(
                div()
                    .id("space-settings-cascade-report")
                    .pl(px(spacing::SPACE_3))
                    .pr(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_2))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_l_2()
                    .border_color(border_color)
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_1))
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
                                    .child(SharedString::from(report.summary)),
                            )
                            .child(
                                mono_ghost_button("space-cascade-dismiss-btn", "[DISMISS]")
                                    .on_click(cx.listener(|this, _, _, _| {
                                        this.dispatch(CoreCommand::DismissSpaceCascadeReport);
                                    })),
                            ),
                    )
                    .children(report.failed_rooms.into_iter().map(|fail| {
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .child(SharedString::from(format!(
                                "FAILED in {}: {}",
                                fail.room_name, fail.error
                            )))
                    }))
                    .children(report.skipped_rooms.into_iter().map(|skip| {
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(SharedString::from(format!("SKIPPED: {skip}")))
                    })),
            )
        })
        .when_some(pending_action, |col, action| {
            let (prompt, confirm_label, show_remove_msgs_toggle, remove_msgs_checked) =
                match &action {
                    PendingSpaceMemberAction::SelfDemote { target_level, .. } => (
                        format!(
                            "WARNING: Demoting yourself to PL {target_level} may permanently revoke your ability to manage this Space. Continue?"
                        ),
                        "[CONFIRM SELF-DEMOTE]",
                        false,
                        false,
                    ),
                    PendingSpaceMemberAction::Moderate {
                        display_name,
                        action: SpaceModerationAction::Kick,
                        is_invited: true,
                        ..
                    } => (
                        format!("Revoke pending invite for {display_name}?"),
                        "[CONFIRM REVOKE INVITE]",
                        false,
                        false,
                    ),
                    PendingSpaceMemberAction::Moderate {
                        display_name,
                        action: SpaceModerationAction::Kick,
                        is_invited: false,
                        also_remove_recent_messages,
                        ..
                    } => (
                        format!("Kick {display_name} from this Space?"),
                        "[CONFIRM KICK]",
                        cascade && snap.can_redact_others(),
                        *also_remove_recent_messages,
                    ),
                    PendingSpaceMemberAction::Moderate {
                        display_name,
                        action: SpaceModerationAction::Ban,
                        is_invited,
                        also_remove_recent_messages,
                        ..
                    } => (
                        format!("Ban {display_name} from this Space?"),
                        "[CONFIRM BAN]",
                        !*is_invited && cascade && snap.can_redact_others(),
                        *also_remove_recent_messages,
                    ),
                    PendingSpaceMemberAction::Moderate {
                        display_name,
                        action: SpaceModerationAction::Unban,
                        ..
                    } => (
                        format!("Unban {display_name}?"),
                        "[CONFIRM UNBAN]",
                        false,
                        false,
                    ),
                };
            col.child(
                div()
                    .id("space-member-action-confirm-box")
                    .p(px(spacing::SPACE_2))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_l_2()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .child(SharedString::from(prompt)),
                    )
                    .when(show_remove_msgs_toggle, |box_el| {
                        box_el.child(
                            mono_toggle_button(
                                "space-member-confirm-remove-msgs",
                                if remove_msgs_checked {
                                    "[x] Also remove recent messages in cascaded channels"
                                } else {
                                    "[ ] Also remove recent messages in cascaded channels"
                                },
                                remove_msgs_checked,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(PendingSpaceMemberAction::Moderate {
                                    also_remove_recent_messages,
                                    ..
                                }) = this.space_settings_form.logic.pending_member_action.as_mut()
                                {
                                    *also_remove_recent_messages = !*also_remove_recent_messages;
                                    cx.notify();
                                }
                            })),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                mono_ghost_button("space-member-confirm-cancel-btn", "[CANCEL]")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.space_settings_form.logic.pending_member_action = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                mono_cta_button(
                                    "space-member-confirm-ok-btn",
                                    confirm_label,
                                    !busy,
                                )
                                .when(!busy, |btn| {
                                    btn.on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_space_settings_member_action(cx);
                                    }))
                                }),
                            ),
                    ),
            )
        });

    if !snap.knocked_members.is_empty() {
        let knock_rows: Vec<AnyElement> = snap
            .knocked_members
            .iter()
            .enumerate()
            .map(|(row_idx, knocked)| {
                let can_approve = snap.can_approve_knock(own_user_id, knocked);
                let can_deny = snap.can_deny_knock(own_user_id, knocked);
                let can_ban = snap.can_ban_knock(own_user_id, knocked);
                let sid_approve = space_id.clone();
                let uid_approve = knocked.user_id.clone();
                let sid_deny = space_id.clone();
                let uid_deny = knocked.user_id.clone();
                let sid_ban = space_id.clone();
                let uid_ban = knocked.user_id.clone();
                div()
                    .id(SharedString::from(format!("space-knock-row-{row_idx}")))
                    .px(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_2))
                    .border_b_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_1))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .truncate()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(mono_rgb(palette::PURE_WHITE))
                                            .child(SharedString::from(
                                                knocked.display_name.clone(),
                                            )),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_2XS))
                                            .text_color(mono_rgb(palette::TEXT_MUTED))
                                            .child(SharedString::from(knocked.user_id.clone())),
                                    ),
                            )
                            .child(semantic_badge("KNOCK", SemanticHue::Warn)),
                    )
                    .when_some(knocked.reason.clone(), |col, reason| {
                        col.child(
                            div()
                                .font_family(typography::FONT_UI_SANS)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child(SharedString::from(format!("Reason: {reason}"))),
                        )
                    })
                    .when(can_approve || can_deny || can_ban, |col| {
                        col.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(spacing::SPACE_1))
                                .when(can_approve, |row| {
                                    row.child(
                                        mono_cta_button(
                                            SharedString::from(format!(
                                                "space-knock-approve-{row_idx}"
                                            )),
                                            "[APPROVE]",
                                            !busy,
                                        )
                                        .when(
                                            !busy,
                                            |btn| {
                                                btn.on_click(cx.listener(move |this, _, _, _| {
                                                    let cascade_ids = if this
                                                        .space_settings_form
                                                        .logic
                                                        .cascade_to_children
                                                    {
                                                        this.state()
                                                            .rooms
                                                            .iter()
                                                            .filter(|r| {
                                                                !r.is_direct
                                                                    && !r.is_invited
                                                                    && r.space_id == sid_approve
                                                            })
                                                            .map(|r| r.id.clone())
                                                            .collect()
                                                    } else {
                                                        Vec::new()
                                                    };
                                                    if cascade_ids.is_empty() {
                                                        this.dispatch(
                                                            CoreCommand::InviteUserToRoom {
                                                                room_id: sid_approve.clone(),
                                                                user_id: uid_approve.clone(),
                                                            },
                                                        );
                                                    } else {
                                                        this.dispatch(
                                                            CoreCommand::InviteUserToSpace {
                                                                space_id: sid_approve.clone(),
                                                                user_id: uid_approve.clone(),
                                                                child_room_ids: cascade_ids,
                                                            },
                                                        );
                                                    }
                                                }))
                                            },
                                        ),
                                    )
                                })
                                .when(can_deny, |row| {
                                    row.child(
                                        mono_framed_action_button(
                                            SharedString::from(format!(
                                                "space-knock-deny-{row_idx}"
                                            )),
                                            "[DENY]",
                                        )
                                        .when(
                                            !busy,
                                            |btn| {
                                                btn.on_click(cx.listener(move |this, _, _, _| {
                                                    this.dispatch(CoreCommand::KickUser {
                                                        room_id: sid_deny.clone(),
                                                        user_id: uid_deny.clone(),
                                                        reason: Some(
                                                            "Join request denied".to_owned(),
                                                        ),
                                                    });
                                                }))
                                            },
                                        ),
                                    )
                                })
                                .when(can_ban, |row| {
                                    row.child(
                                        mono_ghost_button(
                                            SharedString::from(format!(
                                                "space-knock-ban-{row_idx}"
                                            )),
                                            "[BAN]",
                                        )
                                        .when(
                                            !busy,
                                            |btn| {
                                                btn.on_click(cx.listener(move |this, _, _, _| {
                                                    this.dispatch(CoreCommand::BanUser {
                                                        room_id: sid_ban.clone(),
                                                        user_id: uid_ban.clone(),
                                                        reason: None,
                                                    });
                                                }))
                                            },
                                        ),
                                    )
                                }),
                        )
                    })
                    .into_any_element()
            })
            .collect();

        content = content.child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(mono_section_overline(format!(
                    "JOIN REQUESTS — {}",
                    snap.knocked_members.len()
                )))
                .child(
                    div()
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_STRONG))
                        .flex()
                        .flex_col()
                        .children(knock_rows),
                ),
        );
    }

    let sections: [(&str, &[&RoomMemberItem]); 4] = [
        ("CREATORS & ADMINS", &grouped.admins),
        ("MODERATORS", &grouped.moderators),
        ("MEMBERS", &grouped.members),
        ("INVITED", &grouped.invited),
    ];

    for (sec_idx, (title, list)) in sections.into_iter().enumerate() {
        if list.is_empty() {
            continue;
        }
        let rows: Vec<AnyElement> = list
            .iter()
            .enumerate()
            .map(|(row_idx, member)| {
                render_space_member_row(
                    sec_idx,
                    row_idx,
                    form,
                    snap,
                    member,
                    own_user_id,
                    state.is_user_ignored(&member.user_id),
                    custom_pl_target == Some(member.user_id.as_str()),
                    busy,
                    cx,
                )
            })
            .collect();
        content = content.child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(mono_section_overline(format!("{title} — {}", list.len())))
                .child(
                    div()
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .flex_col()
                        .children(rows),
                ),
        );
    }

    // Banned Users section
    content = content
        .child(mono_hairline_h())
        .child(render_space_banned_section(snap, own_user_id, busy, cx));

    content.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_space_member_row(
    sec_idx: usize,
    row_idx: usize,
    form: &SpaceSettingsModalState,
    snap: &RoomMembersSnapshot,
    member: &RoomMemberItem,
    own_user_id: Option<&str>,
    is_ignored: bool,
    editing_custom_pl: bool,
    busy: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let is_self = own_user_id == Some(member.user_id.as_str());
    let is_creator = member.is_privileged_creator();
    let is_invited = member.membership == RoomMemberMembership::Invited;
    let is_muted = !is_invited && snap.is_member_muted(member);
    let can_edit_pl = snap.can_change_power_level(own_user_id, member);
    let can_mute = !is_invited && snap.can_mute_member(own_user_id, member);
    let can_unmute = !is_invited && snap.can_unmute_member(own_user_id, member);
    let can_kick = snap.can_kick(own_user_id, member);
    let can_ban = snap.can_ban(own_user_id, member);
    let mute_pl = snap.mute_power_level();
    let unmute_pl = snap.unmute_power_level();

    let badge = format_space_member_pl_badge(member);
    let name_line = if is_self {
        format!("{} (you)", member.display_name)
    } else {
        member.display_name.clone()
    };

    let member_admin = member.clone();
    let member_mod = member.clone();
    let member_mem = member.clone();
    let member_mute = member.clone();
    let member_unmute = member.clone();
    let member_custom = member.clone();
    let member_custom_submit = member.clone();
    let uid_kick = member.user_id.clone();
    let name_kick = member.display_name.clone();
    let uid_ban = member.user_id.clone();
    let name_ban = member.display_name.clone();
    let uid_ignore = member.user_id.clone();

    let can_set_admin = can_edit_pl
        && !busy
        && !is_invited
        && member.power_level != 100
        && snap.can_set_power_level(own_user_id, member, 100).is_ok();
    let can_set_mod = can_edit_pl
        && !busy
        && !is_invited
        && member.power_level != 50
        && snap.can_set_power_level(own_user_id, member, 50).is_ok();
    let can_set_member = can_edit_pl
        && !busy
        && !is_invited
        && member.power_level != 0
        && snap.can_set_power_level(own_user_id, member, 0).is_ok();

    div()
        .id(SharedString::from(format!(
            "space-member-row-{sec_idx}-{row_idx}"
        )))
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_2))
        .border_b_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_1))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_2))
                                .min_w_0()
                                .child(
                                    div()
                                        .truncate()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .child(SharedString::from(name_line)),
                                )
                                .child(if is_creator {
                                    semantic_badge("CREATOR", SemanticHue::Ok).into_any_element()
                                } else {
                                    div()
                                        .flex_shrink_0()
                                        .px(px(spacing::SPACE_1))
                                        .border_1()
                                        .border_color(mono_rgb(palette::BORDER_STRONG))
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                        .child(SharedString::from(badge))
                                        .into_any_element()
                                })
                                .when(is_muted, |row| {
                                    row.child(semantic_badge("MUTED", SemanticHue::Warn))
                                }),
                        )
                        .child(
                            div()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(SharedString::from(member.user_id.clone())),
                        ),
                )
                .when(is_creator, |row| {
                    row.child(
                        div()
                            .flex_shrink_0()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child("IMMUTABLE"),
                    )
                })
                .when(
                    !is_creator
                        && (can_edit_pl
                            || can_mute
                            || can_unmute
                            || can_kick
                            || can_ban
                            || !is_self),
                    |row| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(spacing::SPACE_1))
                                .when(can_set_admin, |actions| {
                                    actions.child(
                                        mono_framed_action_button(
                                            SharedString::from(format!(
                                                "space-mem-admin-{sec_idx}-{row_idx}"
                                            )),
                                            "[ADMIN]",
                                        )
                                        .px(px(spacing::SPACE_1))
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.set_space_settings_member_power_level(
                                                    member_admin.clone(),
                                                    100,
                                                    cx,
                                                );
                                            }),
                                        ),
                                    )
                                })
                                .when(can_set_mod, |actions| {
                                    actions.child(
                                        mono_framed_action_button(
                                            SharedString::from(format!(
                                                "space-mem-mod-{sec_idx}-{row_idx}"
                                            )),
                                            "[MOD]",
                                        )
                                        .px(px(spacing::SPACE_1))
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.set_space_settings_member_power_level(
                                                    member_mod.clone(),
                                                    50,
                                                    cx,
                                                );
                                            }),
                                        ),
                                    )
                                })
                                .when(can_set_member, |actions| {
                                    actions.child(
                                        mono_ghost_button(
                                            SharedString::from(format!(
                                                "space-mem-member-{sec_idx}-{row_idx}"
                                            )),
                                            "[MEMBER]",
                                        )
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.set_space_settings_member_power_level(
                                                    member_mem.clone(),
                                                    0,
                                                    cx,
                                                );
                                            }),
                                        ),
                                    )
                                })
                                .when(can_edit_pl && !busy && !is_invited, |actions| {
                                    actions.child(
                                        mono_ghost_button(
                                            SharedString::from(format!(
                                                "space-mem-custom-{sec_idx}-{row_idx}"
                                            )),
                                            "[PL]",
                                        )
                                        .on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                this.open_space_member_custom_pl(
                                                    member_custom.user_id.clone(),
                                                    member_custom.power_level,
                                                    window,
                                                    cx,
                                                );
                                            }),
                                        ),
                                    )
                                })
                                .when(can_mute && !busy, |actions| {
                                    actions.child(
                                        mono_ghost_button(
                                            SharedString::from(format!(
                                                "space-mem-mute-{sec_idx}-{row_idx}"
                                            )),
                                            "[MUTE]",
                                        )
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.set_space_settings_member_power_level(
                                                    member_mute.clone(),
                                                    mute_pl,
                                                    cx,
                                                );
                                            }),
                                        ),
                                    )
                                })
                                .when(can_unmute && !busy, |actions| {
                                    actions.child(
                                        mono_framed_action_button(
                                            SharedString::from(format!(
                                                "space-mem-unmute-{sec_idx}-{row_idx}"
                                            )),
                                            "[UNMUTE]",
                                        )
                                        .px(px(spacing::SPACE_1))
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.set_space_settings_member_power_level(
                                                    member_unmute.clone(),
                                                    unmute_pl,
                                                    cx,
                                                );
                                            }),
                                        ),
                                    )
                                })
                                .when(!is_self && !busy, |actions| {
                                    let label = if is_ignored { "[UNIGNORE]" } else { "[IGNORE]" };
                                    actions.child(
                                        mono_ghost_button(
                                            SharedString::from(format!(
                                                "space-mem-ignore-{sec_idx}-{row_idx}"
                                            )),
                                            label,
                                        )
                                        .on_click(
                                            cx.listener(move |this, _, _, _| {
                                                let cmd = if is_ignored {
                                                    CoreCommand::UnignoreUser {
                                                        user_id: uid_ignore.clone(),
                                                    }
                                                } else {
                                                    CoreCommand::IgnoreUser {
                                                        user_id: uid_ignore.clone(),
                                                    }
                                                };
                                                this.dispatch(cmd);
                                            }),
                                        ),
                                    )
                                })
                                .when(can_kick && !busy, |actions| {
                                    let kick_label = if is_invited {
                                        "[REVOKE INVITE]"
                                    } else {
                                        "[KICK]"
                                    };
                                    actions.child(
                                        mono_ghost_button(
                                            SharedString::from(format!(
                                                "space-mem-kick-{sec_idx}-{row_idx}"
                                            )),
                                            kick_label,
                                        )
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.space_settings_form
                                                    .logic
                                                    .pending_member_action =
                                                    Some(PendingSpaceMemberAction::Moderate {
                                                        user_id: uid_kick.clone(),
                                                        display_name: name_kick.clone(),
                                                        action: SpaceModerationAction::Kick,
                                                        is_invited,
                                                        also_remove_recent_messages: false,
                                                    });
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                })
                                .when(can_ban && !busy, |actions| {
                                    actions.child(
                                        mono_ghost_button(
                                            SharedString::from(format!(
                                                "space-mem-ban-{sec_idx}-{row_idx}"
                                            )),
                                            "[BAN]",
                                        )
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.space_settings_form
                                                    .logic
                                                    .pending_member_action =
                                                    Some(PendingSpaceMemberAction::Moderate {
                                                        user_id: uid_ban.clone(),
                                                        display_name: name_ban.clone(),
                                                        action: SpaceModerationAction::Ban,
                                                        is_invited,
                                                        also_remove_recent_messages: false,
                                                    });
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                }),
                        )
                    },
                ),
        )
        .when(editing_custom_pl && can_edit_pl, |row| {
            row.child(
                div()
                    .pt(px(spacing::SPACE_1))
                    .flex()
                    .items_center()
                    .gap(px(spacing::SPACE_1))
                    .child(div().flex_1().min_w_0().child(form.custom_pl_input.clone()))
                    .child(
                        mono_cta_button(
                            SharedString::from(format!(
                                "space-mem-custom-apply-{sec_idx}-{row_idx}"
                            )),
                            "[APPLY PL]",
                            !busy,
                        )
                        .when(!busy, |btn| {
                            btn.on_click(cx.listener(move |this, _, _, cx| {
                                this.submit_space_member_custom_pl(
                                    member_custom_submit.clone(),
                                    cx,
                                );
                            }))
                        }),
                    )
                    .child(
                        mono_ghost_button(
                            SharedString::from(format!(
                                "space-mem-custom-cancel-{sec_idx}-{row_idx}"
                            )),
                            "[CANCEL]",
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.space_settings_form.logic.custom_pl_target_user_id = None;
                            this.space_settings_form
                                .custom_pl_input
                                .update(cx, |inp, cx| inp.clear(cx));
                            cx.notify();
                        })),
                    ),
            )
        })
        .into_any_element()
}

fn render_space_banned_section(
    snap: &RoomMembersSnapshot,
    own_user_id: Option<&str>,
    busy: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let banned_rows: Vec<AnyElement> = snap
        .banned_members
        .iter()
        .enumerate()
        .map(|(idx, banned): (usize, &BannedMemberItem)| {
            let can_unban = snap.can_unban(own_user_id, banned);
            let uid = banned.user_id.clone();
            let name = banned.display_name.clone();
            let sub = match banned.reason.as_deref() {
                Some(reason) => format!("{} · Reason: {reason}", banned.user_id),
                None => banned.user_id.clone(),
            };
            div()
                .id(SharedString::from(format!("space-banned-row-{idx}")))
                .px(px(spacing::SPACE_2))
                .py(px(spacing::SPACE_2))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child(SharedString::from(banned.display_name.clone())),
                        )
                        .child(
                            div()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(SharedString::from(sub)),
                        ),
                )
                .when(can_unban, |row| {
                    if busy {
                        row.child(
                            div()
                                .id(SharedString::from(format!("space-unban-btn-{idx}")))
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_MICRO))
                                .border_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child("[UNBAN...]"),
                        )
                    } else {
                        row.child(
                            mono_framed_action_button(
                                SharedString::from(format!("space-unban-btn-{idx}")),
                                "[UNBAN]",
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.space_settings_form.logic.pending_member_action =
                                        Some(PendingSpaceMemberAction::Moderate {
                                            user_id: uid.clone(),
                                            display_name: name.clone(),
                                            action: SpaceModerationAction::Unban,
                                            is_invited: false,
                                            also_remove_recent_messages: false,
                                        });
                                    cx.notify();
                                },
                            )),
                        )
                    }
                })
                .into_any_element()
        })
        .collect();

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_1))
        .child(mono_section_overline(format!(
            "BANNED ({})",
            snap.banned_members.len()
        )))
        .child(
            div()
                .bg(mono_rgb(palette::BG_BASE))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                .when(banned_rows.is_empty(), |box_el| {
                    box_el.child(
                        div()
                            .p(px(spacing::SPACE_2))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child("No banned users in this Space."),
                    )
                })
                .when(!banned_rows.is_empty(), |box_el| {
                    box_el.children(banned_rows)
                }),
        )
        .into_any_element()
}

fn render_security_tab(
    shell: &RatrixShell,
    form: &SpaceSettingsModalState,
    snapshot: Option<&SpaceSettingsSnapshot>,
    busy: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state();
    let own_user_id = state.auth.user_id();
    let own_server = own_user_id.and_then(extract_server_name_from_user_id);

    let Some(snap) = snapshot else {
        return div()
            .flex()
            .flex_col()
            .gap(px(spacing::SPACE_3))
            .child(mono_section_overline("SPACE SECURITY & PRIVACY"))
            .child(render_status_notice_box(
                "Loading Space security settings from homeserver...".to_owned(),
            ))
            .into_any_element();
    };

    let current_join_label = format_join_rule_label(&snap.join_rule);
    let version_tag = snap
        .room_version
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(|v| format!(" · Room v{v}"))
        .unwrap_or_default();

    let allow_ip_literals = form.logic.server_acl_allow_ip_literals;
    let allow_text = form.acl_allow_input.read(cx).text().to_owned();
    let deny_text = form.acl_deny_input.read(cx).text().to_owned();
    let parsed_allow = parse_server_acl_patterns(&allow_text);
    let parsed_deny = parse_server_acl_patterns(&deny_text);
    let proposed = RoomServerAcl {
        allow: parsed_allow.clone(),
        deny: parsed_deny.clone(),
        allow_ip_literals,
    };
    let lockout_warning = if parsed_allow.is_empty() {
        Some(
            "LOCKOUT GUARD: `allow` list is empty — saving is blocked because an empty allow list permanently bricks the Space for every server."
                .to_owned(),
        )
    } else if let Some(hs) = own_server {
        if !server_acl_allows_server(&proposed, hs) {
            Some(format!(
                "LOCKOUT GUARD: Your own homeserver `{hs}` would be blocked by these ACL rules — saving is refused."
            ))
        } else {
            None
        }
    } else {
        None
    };

    let current_acl_summary = match snap.server_acl.as_ref() {
        Some(acl) => format!(
            "Active ACL · allow: [{}] · deny: [{}] · IP literals: {}",
            if acl.allow.is_empty() {
                "none".to_owned()
            } else {
                acl.allow.join(", ")
            },
            if acl.deny.is_empty() {
                "none".to_owned()
            } else {
                acl.deny.join(", ")
            },
            if acl.allow_ip_literals {
                "allowed"
            } else {
                "blocked"
            }
        ),
        None => {
            "No Server ACL set (all federated servers allowed · new ACL defaults to allow: [\"*\"])"
                .to_owned()
        }
    };

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_3))
        // 1. Space Access / Join Rules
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
                        .gap(px(spacing::SPACE_2))
                        .child(mono_section_overline("SPACE ACCESS / JOIN RULES"))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child(SharedString::from(format!(
                                    "Current: {current_join_label}{version_tag}"
                                ))),
                        ),
                )
                .when(snap.can_edit_join_rules, |col| {
                    col.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                mono_toggle_button(
                                    "space-settings-join-invite-btn",
                                    "[INVITE ONLY]",
                                    snap.join_rule == RoomJoinRuleMode::Invite,
                                )
                                .when(!busy, |btn| {
                                    btn.on_click(cx.listener(|this, _, _, cx| {
                                        this.submit_space_settings_join_rule(
                                            RoomJoinRuleMode::Invite,
                                            cx,
                                        );
                                    }))
                                }),
                            )
                            .child(
                                mono_toggle_button(
                                    "space-settings-join-knock-btn",
                                    if snap.supports_knock {
                                        "[ASK TO JOIN]"
                                    } else {
                                        "[ASK TO JOIN · v7+]"
                                    },
                                    snap.join_rule == RoomJoinRuleMode::Knock,
                                )
                                .when(!busy, |btn| {
                                    btn.on_click(cx.listener(|this, _, _, cx| {
                                        this.submit_space_settings_join_rule(
                                            RoomJoinRuleMode::Knock,
                                            cx,
                                        );
                                    }))
                                }),
                            )
                            .child(
                                mono_toggle_button(
                                    "space-settings-join-public-btn",
                                    "[PUBLIC]",
                                    snap.join_rule == RoomJoinRuleMode::Public,
                                )
                                .when(!busy, |btn| {
                                    btn.on_click(cx.listener(|this, _, _, cx| {
                                        this.submit_space_settings_join_rule(
                                            RoomJoinRuleMode::Public,
                                            cx,
                                        );
                                    }))
                                }),
                            ),
                    )
                })
                .when(!snap.can_edit_join_rules, |col| {
                    col.child(render_readonly_field_box(
                        "Requires Space permission (`m.room.join_rules`) to change.",
                    ))
                })
                .when_some(form.logic.security_error.clone(), |col, err| {
                    col.child(render_error_banner(err))
                })
                .when_some(form.logic.security_notice.clone(), |col, notice| {
                    col.child(render_status_notice_box(notice))
                }),
        )
        // 2. Guest Access (shown when Space is Public)
        .when(snap.join_rule == RoomJoinRuleMode::Public, |col| {
            col.child(mono_hairline_h()).child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_2))
                    .child(mono_section_overline("GUEST ACCESS"))
                    .when(snap.can_edit_guest_access, |box_el| {
                        box_el.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    mono_toggle_button(
                                        "space-settings-guest-allow-btn",
                                        "[ALLOW GUESTS]",
                                        snap.guest_access,
                                    )
                                    .when(!busy, |btn| {
                                        btn.on_click(cx.listener(|this, _, _, cx| {
                                            this.submit_space_settings_guest_access(true, cx);
                                        }))
                                    }),
                                )
                                .child(
                                    mono_toggle_button(
                                        "space-settings-guest-forbid-btn",
                                        "[FORBID GUESTS]",
                                        !snap.guest_access,
                                    )
                                    .when(!busy, |btn| {
                                        btn.on_click(cx.listener(|this, _, _, cx| {
                                            this.submit_space_settings_guest_access(false, cx);
                                        }))
                                    }),
                                ),
                        )
                    })
                    .when(!snap.can_edit_guest_access, |box_el| {
                        box_el.child(render_readonly_field_box(if snap.guest_access {
                            "Guests can join (Read-only)"
                        } else {
                            "Guests forbidden (Read-only)"
                        }))
                    }),
            )
        })
        .child(mono_hairline_h())
        // 3. Space History Visibility
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(mono_section_overline("HISTORY VISIBILITY"))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_1))
                        .children(RoomHistoryVisibility::ALL.into_iter().map(|vis| {
                            let active = vis == snap.history_visibility;
                            if snap.can_edit_history_visibility {
                                mono_toggle_button(
                                    SharedString::from(format!("space-settings-history-{vis:?}")),
                                    vis.label(),
                                    active,
                                )
                                .when(!busy, |btn| {
                                    btn.on_click(cx.listener(move |this, _, _, cx| {
                                        this.submit_space_settings_history_visibility(vis, cx);
                                    }))
                                })
                                .into_any_element()
                            } else {
                                render_readonly_field_box(if active {
                                    vis.label()
                                } else {
                                    ""
                                })
                            }
                        })),
                )
                .child(
                    div()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child(RoomHistoryVisibility::FUTURE_MESSAGES_NOTE),
                ),
        )
        .child(mono_hairline_h())
        // 4. Space Server ACLs (`m.room.server_acl`)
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
                        .gap(px(spacing::SPACE_2))
                        .child(mono_section_overline("SERVER ACLs (m.room.server_acl)"))
                        .when_some(own_server, |row, hs| {
                            row.child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child(SharedString::from(format!("Own server: {hs}"))),
                            )
                        }),
                )
                .child(
                    div()
                        .pl(px(spacing::SPACE_3))
                        .pr(px(spacing::SPACE_2))
                        .py(px(spacing::SPACE_2))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_l_2()
                        .border_color(semantic_rgb(semantic::WARN_BORDER))
                        .flex()
                        .items_start()
                        .gap(px(spacing::SPACE_2))
                        .child(semantic_badge("WARN", SemanticHue::Warn))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .font_family(typography::FONT_UI_SANS)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .child("WARNING: Misconfigured Server ACLs can permanently sever federation or lock servers out of this Space. New ACLs default to allow: [\"*\"]."),
                        ),
                )
                .child(render_readonly_field_box(&current_acl_summary))
                .when(snap.can_edit_server_acl, |col| {
                    col.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(spacing::SPACE_1))
                            .child(render_field_label(
                                "ALLOW SERVERS (comma or newline separated; default `*`)",
                            ))
                            .child(form.acl_allow_input.clone())
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child(SharedString::from(if parsed_allow.is_empty() {
                                        "Parsed allow: (empty)".to_owned()
                                    } else {
                                        format!("Parsed allow: {}", parsed_allow.join(" · "))
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(spacing::SPACE_1))
                            .child(render_field_label(
                                "DENY SERVERS (comma or newline separated; overrides allow)",
                            ))
                            .child(form.acl_deny_input.clone())
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child(SharedString::from(if parsed_deny.is_empty() {
                                        "Parsed deny: (empty)".to_owned()
                                    } else {
                                        format!("Parsed deny: {}", parsed_deny.join(" · "))
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                mono_toggle_button(
                                    "space-settings-acl-ip-toggle",
                                    if allow_ip_literals {
                                        "[ALLOW IP LITERALS: ON]"
                                    } else {
                                        "[ALLOW IP LITERALS: OFF]"
                                    },
                                    allow_ip_literals,
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.space_settings_form.logic.server_acl_allow_ip_literals =
                                        !this
                                            .space_settings_form
                                            .logic
                                            .server_acl_allow_ip_literals;
                                    this.space_settings_form
                                        .logic
                                        .on_server_acl_field_changed();
                                    cx.notify();
                                })),
                            )
                            .child(
                                mono_cta_button(
                                    "space-settings-save-acl-btn",
                                    "[SAVE SERVER ACL]",
                                    !busy && lockout_warning.is_none(),
                                )
                                .when(!busy && lockout_warning.is_none(), |btn| {
                                    btn.on_click(cx.listener(|this, _, _, cx| {
                                        this.submit_space_settings_server_acl(cx);
                                    }))
                                }),
                            ),
                    )
                    .when_some(lockout_warning, |col, warn| {
                        col.child(
                            div()
                                .pl(px(spacing::SPACE_3))
                                .pr(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_2))
                                .bg(mono_rgb(palette::BG_BASE))
                                .border_l_2()
                                .border_color(semantic_rgb(semantic::DANGER_BORDER))
                                .flex()
                                .items_start()
                                .gap(px(spacing::SPACE_2))
                                .child(semantic_badge("BLOCKED", SemanticHue::Danger))
                                .child(
                                    div()
                                        .flex_1()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .child(SharedString::from(warn)),
                                ),
                        )
                    })
                })
                .when(!snap.can_edit_server_acl, |col| {
                    col.child(render_readonly_field_box(
                        "Requires Space permission (`m.room.server_acl`) to modify.",
                    ))
                })
                .when_some(form.logic.server_acl_error.clone(), |col, err| {
                    col.child(render_error_banner(err))
                })
                .when_some(form.logic.server_acl_notice.clone(), |col, notice| {
                    col.child(render_status_notice_box(notice))
                }),
        )
        .into_any_element()
}

fn render_nav_tab_item(
    id: SharedString,
    label: String,
    active: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let base = div()
        .id(id)
        .cursor_pointer()
        .w_full()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_2))
        .border_1()
        .on_click(on_click);

    if active {
        base.bg(mono_rgb(palette::PURE_WHITE))
            .text_color(mono_rgb(palette::INVERT_FG))
            .border_color(mono_rgb(palette::BORDER_BRIGHT))
            .child(
                div()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .font_weight(FontWeight::BOLD)
                    .child(SharedString::from(label)),
            )
            .into_any_element()
    } else {
        base.bg(mono_rgb(palette::BG_BASE))
            .text_color(mono_rgb(palette::TEXT_SECONDARY))
            .border_color(mono_rgb(palette::BORDER_SUBTLE))
            .hover(|s| {
                s.bg(mono_rgb(palette::BG_HOVER))
                    .text_color(mono_rgb(palette::PURE_WHITE))
                    .border_color(mono_rgb(palette::BORDER_STRONG))
            })
            .child(
                div()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .font_weight(FontWeight::MEDIUM)
                    .child(SharedString::from(label)),
            )
            .into_any_element()
    }
}

fn render_disabled_mono_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
) -> AnyElement {
    div()
        .id(id.into())
        .flex_shrink_0()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .bg(mono_rgb(palette::BG_ELEVATED))
        .text_color(mono_rgb(palette::TEXT_MUTED))
        .border_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_XS))
        .font_weight(FontWeight::BOLD)
        .whitespace_nowrap()
        .child(label.into())
        .into_any_element()
}

fn render_field_label(label: &'static str) -> AnyElement {
    div()
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_2XS))
        .text_color(mono_rgb(palette::TEXT_SECONDARY))
        .child(label)
        .into_any_element()
}

fn render_readonly_field_box(value: &str) -> AnyElement {
    div()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .bg(mono_rgb(palette::BG_BASE))
        .border_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_XS))
        .text_color(mono_rgb(palette::TEXT_SECONDARY))
        .child(SharedString::from(value.to_owned()))
        .into_any_element()
}

fn render_error_banner(msg: String) -> AnyElement {
    div()
        .pl(px(spacing::SPACE_3))
        .pr(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(palette::BG_BASE))
        .border_l_2()
        .border_color(mono_rgb(palette::BORDER_BRIGHT))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_XS))
        .text_color(mono_rgb(palette::PURE_WHITE))
        .child(SharedString::from(format!("[ERROR] {msg}")))
        .into_any_element()
}

fn render_status_notice_box(msg: String) -> AnyElement {
    div()
        .pl(px(spacing::SPACE_3))
        .pr(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(palette::BG_BASE))
        .border_l_2()
        .border_color(mono_rgb(palette::BORDER_STRONG))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_XS))
        .text_color(mono_rgb(palette::TEXT_SECONDARY))
        .child(SharedString::from(msg))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_space(id: &str, name: &str, child_room_ids: Vec<&str>) -> SpaceItem {
        SpaceItem {
            id: id.to_owned(),
            code: SpaceItem::derive_code(name),
            name: name.to_owned(),
            child_room_ids: child_room_ids.into_iter().map(str::to_owned).collect(),
            is_synthetic_dm_bucket: false,
        }
    }

    fn make_room(
        id: &str,
        space_id: &str,
        name: &str,
        kind: RoomKind,
        is_direct: bool,
        is_invited: bool,
    ) -> RoomItem {
        RoomItem {
            id: id.to_owned(),
            space_id: space_id.to_owned(),
            name: name.to_owned(),
            topic: String::new(),
            kind,
            is_direct,
            dm_peer_mxid: None,
            is_encrypted: true,
            is_invited,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: None,
        }
    }

    fn make_child(room_id: &str, name: &str, is_voice: bool, suggested: bool) -> SpaceChildInfo {
        SpaceChildInfo {
            room_id: room_id.to_owned(),
            name: name.to_owned(),
            is_voice,
            order: None,
            suggested,
            via: vec!["matrix.org".to_owned()],
        }
    }

    fn make_snapshot(
        space_id: &str,
        can_edit_profile: bool,
        can_manage_children: bool,
        busy: bool,
    ) -> SpaceSettingsSnapshot {
        SpaceSettingsSnapshot {
            space_id: space_id.to_owned(),
            name: "Ops".to_owned(),
            topic: "Operations".to_owned(),
            avatar_url: None,
            can_edit_profile,
            can_manage_children,
            can_edit_power_levels: can_edit_profile,
            local_power_level: if can_edit_profile { 100 } else { 0 },
            power_levels: ratrix_core::RoomPowerLevelsPolicy::default(),
            join_rule: RoomJoinRuleMode::Invite,
            can_edit_join_rules: can_edit_profile,
            history_visibility: RoomHistoryVisibility::Shared,
            can_edit_history_visibility: can_edit_profile,
            guest_access: false,
            can_edit_guest_access: can_edit_profile,
            server_acl: None,
            can_edit_server_acl: can_edit_profile,
            room_version: Some("11".to_owned()),
            supports_knock: true,
            supports_knock_restricted: true,
            children: vec![make_child("!gen:hs", "general", false, true)],
            busy,
            last_error: None,
        }
    }

    #[test]
    fn reorder_button_enablement_and_target_index_calculation() {
        // Index 0 in a 3-item list: [↑] disabled, [↓] enabled -> target 1.
        assert!(!can_move_child_up(0, true, false));
        assert_eq!(reorder_up_target(0), None);
        assert!(can_move_child_down(0, 3, true, false));
        assert_eq!(reorder_down_target(0, 3), Some(1));

        // Middle index 1 in a 3-item list: both [↑] (-> 0) and [↓] (-> 2) enabled.
        assert!(can_move_child_up(1, true, false));
        assert_eq!(reorder_up_target(1), Some(0));
        assert!(can_move_child_down(1, 3, true, false));
        assert_eq!(reorder_down_target(1, 3), Some(2));

        // Last index 2 in a 3-item list: [↑] enabled (-> 1), [↓] disabled.
        assert!(can_move_child_up(2, true, false));
        assert_eq!(reorder_up_target(2), Some(1));
        assert!(!can_move_child_down(2, 3, true, false));
        assert_eq!(reorder_down_target(2, 3), None);

        // Single-item and empty lists disable both directions.
        assert!(!can_move_child_up(0, true, false));
        assert!(!can_move_child_down(0, 1, true, false));
        assert_eq!(reorder_down_target(0, 1), None);
        assert!(!can_move_child_down(0, 0, true, false));

        // Lacking permission or busy disables all reorder buttons.
        assert!(!can_move_child_up(1, false, false));
        assert!(!can_move_child_down(1, 3, false, false));
        assert!(!can_move_child_up(1, true, true));
        assert!(!can_move_child_down(1, 3, true, true));
    }

    #[test]
    fn permission_and_busy_gating_disables_mutations() {
        assert!(!can_edit_space_profile(None));
        assert!(!can_manage_space_children(None));
        assert!(can_quick_create_channel(None));

        // Initial FetchSpaceSettings placeholder keeps quick-create enabled until loaded.
        let placeholder = SpaceSettingsSnapshot {
            space_id: "!ops:hs".to_owned(),
            name: "Ops".to_owned(),
            topic: String::new(),
            avatar_url: None,
            can_edit_profile: false,
            can_manage_children: false,
            can_edit_power_levels: false,
            local_power_level: 0,
            power_levels: ratrix_core::RoomPowerLevelsPolicy::default(),
            join_rule: RoomJoinRuleMode::Invite,
            can_edit_join_rules: false,
            history_visibility: RoomHistoryVisibility::Shared,
            can_edit_history_visibility: false,
            guest_access: false,
            can_edit_guest_access: false,
            server_acl: None,
            can_edit_server_acl: false,
            room_version: None,
            supports_knock: true,
            supports_knock_restricted: true,
            children: Vec::new(),
            busy: true,
            last_error: None,
        };
        assert!(can_quick_create_channel(Some(&placeholder)));

        // Loaded read-only snapshot disables profile, child management, and quick-create.
        let ro = make_snapshot("!ops:hs", false, false, false);
        assert!(!can_edit_space_profile(Some(&ro)));
        assert!(!can_manage_space_children(Some(&ro)));
        assert!(!can_quick_create_channel(Some(&ro)));

        // Loaded editable snapshot enables mutations when idle, disables when busy.
        let rw_idle = make_snapshot("!ops:hs", true, true, false);
        assert!(can_edit_space_profile(Some(&rw_idle)));
        assert!(can_manage_space_children(Some(&rw_idle)));
        assert!(can_quick_create_channel(Some(&rw_idle)));

        let rw_busy = make_snapshot("!ops:hs", true, true, true);
        assert!(is_space_settings_busy(Some(&rw_busy)));
        assert!(!can_edit_space_profile(Some(&rw_busy)));
        assert!(!can_manage_space_children(Some(&rw_busy)));

        // Form mutation methods reject when !can_* or busy.
        let mut form = SpaceSettingsFormState::default();
        form.open_for_space(
            "!ops:hs".to_owned(),
            SpaceSettingsTab::Profile,
            None,
            "",
            Some(&rw_idle),
        );
        assert!(form
            .prepare_save_profile("Ops New", "Operations", false, false)
            .is_err());
        assert!(form
            .prepare_save_profile("Ops New", "Operations", true, true)
            .is_err());
        assert!(form
            .prepare_create_channel("voice-1", "", false, false)
            .is_err());
        assert!(form
            .prepare_create_channel("voice-1", "", true, true)
            .is_err());
    }

    #[test]
    fn candidate_existing_room_filtering_excludes_spaces_dms_invites_and_children() {
        let spaces = vec![
            SpaceItem::synthetic_dm_bucket(vec!["!dm:hs".to_owned()]),
            make_space("!space-a:hs", "Alpha", vec!["!child1:hs"]),
            make_space("!space-b:hs", "Beta", vec!["!other:hs"]),
        ];
        let rooms = vec![
            // Excluded: Space itself & another Space
            make_room("!space-a:hs", "", "Alpha", RoomKind::Text, false, false),
            make_room("!space-b:hs", "", "Beta", RoomKind::Text, false, false),
            // Excluded: DM & invited room
            make_room(
                "!dm:hs",
                SYNTHETIC_DM_SPACE_ID,
                "Alice",
                RoomKind::Text,
                true,
                false,
            ),
            make_room(
                "!inv:hs",
                SYNTHETIC_DM_SPACE_ID,
                "Invited",
                RoomKind::Text,
                false,
                true,
            ),
            // Excluded: already a child in snapshot.children
            make_room(
                "!child1:hs",
                "!space-a:hs",
                "general",
                RoomKind::Text,
                false,
                false,
            ),
            // Included candidates
            make_room(
                "!z-room:hs",
                SYNTHETIC_DM_SPACE_ID,
                "zulu",
                RoomKind::Text,
                false,
                false,
            ),
            make_room(
                "!a-voice:hs",
                "!space-b:hs",
                "alpha-voice",
                RoomKind::Voice,
                false,
                false,
            ),
        ];
        let children = vec![make_child("!child1:hs", "general", false, false)];

        let candidates = filter_addable_existing_rooms("!space-a:hs", &spaces, &rooms, &children);
        let ids: Vec<&str> = candidates.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["!a-voice:hs", "!z-room:hs"]);
    }

    #[test]
    fn two_step_leave_space_confirmation_transitions() {
        let mut form = SpaceSettingsFormState::default();
        form.open_for_space(
            "!ops:hs".to_owned(),
            SpaceSettingsTab::Profile,
            None,
            "",
            None,
        );

        assert!(!form.confirm_leave);
        assert!(form.confirm_leave_command(false).is_err());

        // Busy blocks arming.
        assert!(!form.request_leave_confirmation(true));
        assert!(!form.confirm_leave);

        // Arm -> cancel -> re-arm -> confirm.
        assert!(form.request_leave_confirmation(false));
        assert!(form.confirm_leave);
        form.cancel_leave_confirmation();
        assert!(!form.confirm_leave);
        assert!(form.confirm_leave_command(false).is_err());

        assert!(form.request_leave_confirmation(false));
        // Busy blocks confirming while armed.
        assert!(form.confirm_leave_command(true).is_err());
        assert!(form.confirm_leave);

        let cmd = form.confirm_leave_command(false).unwrap();
        assert_eq!(
            cmd,
            CoreCommand::LeaveSpace {
                space_id: "!ops:hs".to_owned(),
            }
        );
        assert!(!form.confirm_leave);
    }

    #[test]
    fn profile_hydration_preserves_dirty_edits_and_create_channel_builds_command() {
        let mut form = SpaceSettingsFormState::default();
        let (init_name, init_topic) = form.open_for_space(
            "!ops:hs".to_owned(),
            SpaceSettingsTab::Channels,
            Some(&make_space("!ops:hs", "Ops", vec![])),
            "Initial",
            None,
        );
        assert_eq!(init_name, "Ops");
        assert_eq!(init_topic, "Initial");

        let snap = make_snapshot("!ops:hs", true, true, false);
        assert_eq!(
            form.hydrate_from_snapshot(&snap),
            Some(("Ops".to_owned(), "Operations".to_owned()))
        );

        // Dirty edits are preserved on subsequent snapshot refreshes.
        form.on_profile_field_changed();
        let mut snap2 = snap.clone();
        snap2.name = "Ops Server".to_owned();
        assert_eq!(form.hydrate_from_snapshot(&snap2), None);

        // Create voice channel command
        form.new_channel_kind = SpaceChannelKind::Voice;
        form.new_channel_encrypted = false;
        form.new_channel_suggested = true;
        let cmd = form
            .prepare_create_channel("  standup ", "  Daily sync ", true, false)
            .unwrap();
        assert_eq!(
            cmd,
            CoreCommand::CreateSpaceChannel {
                space_id: "!ops:hs".to_owned(),
                name: "standup".to_owned(),
                topic: Some("Daily sync".to_owned()),
                kind: SpaceChannelKind::Voice,
                encrypted: false,
                suggested: true,
                access: SpaceChannelAccess::SpaceMembers,
            }
        );
    }

    #[test]
    fn space_settings_members_power_levels_self_demotion_cascade_and_error_recovery() {
        let mut form = SpaceSettingsFormState::default();
        form.open_for_space(
            "!ops:hs".to_owned(),
            SpaceSettingsTab::Members,
            None,
            "",
            None,
        );

        let admin = RoomMemberItem {
            user_id: "@admin:hs".to_owned(),
            display_name: "Admin".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: 100,
            role: RoomMemberRole::Admin,
        };
        let creator = RoomMemberItem {
            user_id: "@creator:hs".to_owned(),
            display_name: "Creator".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: ratrix_core::PRIVILEGED_CREATOR_POWER_LEVEL,
            role: RoomMemberRole::Admin,
        };
        let bob = RoomMemberItem {
            user_id: "@bob:hs".to_owned(),
            display_name: "Bob".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: 0,
            role: RoomMemberRole::Member,
        };
        let snap = RoomMembersSnapshot {
            members: vec![creator.clone(), admin.clone(), bob.clone()],
            local_power_level: 100,
            power_levels_event_level: 100,
            ..Default::default()
        };

        // 1. Room v12 creator cannot be edited
        assert!(form
            .prepare_set_member_power_level(
                &snap,
                Some("@admin:hs"),
                &creator,
                50,
                vec!["!c1:hs".to_owned()],
                false,
            )
            .is_err());

        // 2. Promote Bob with Space-only scope -> empty cascade_child_room_ids
        let promote_space_only = form
            .prepare_set_member_power_level(
                &snap,
                Some("@admin:hs"),
                &bob,
                50,
                vec!["!c1:hs".to_owned()],
                false,
            )
            .expect("promote bob")
            .expect("immediate command");
        assert_eq!(
            promote_space_only,
            CoreCommand::SetUserPowerLevel {
                room_id: "!ops:hs".to_owned(),
                user_id: "@bob:hs".to_owned(),
                power_level: 50,
                cascade_child_room_ids: Vec::new(),
            }
        );

        // 3. Enable cascade -> includes child room IDs
        form.cascade_to_children = true;
        let promote_cascade = form
            .prepare_set_member_custom_power_level(
                &snap,
                Some("@admin:hs"),
                &bob,
                " 75 ",
                vec!["!c1:hs".to_owned()],
                false,
            )
            .expect("custom pl")
            .expect("command");
        assert_eq!(
            promote_cascade,
            CoreCommand::SetUserPowerLevel {
                room_id: "!ops:hs".to_owned(),
                user_id: "@bob:hs".to_owned(),
                power_level: 75,
                cascade_child_room_ids: vec!["!c1:hs".to_owned()],
            }
        );

        // 4. Self-demotion stages confirmation instead of firing immediately
        let staged = form
            .prepare_set_member_power_level(
                &snap,
                Some("@admin:hs"),
                &admin,
                50,
                vec!["!c1:hs".to_owned()],
                false,
            )
            .expect("staged self-demotion");
        assert!(staged.is_none());
        assert_eq!(
            form.pending_member_action,
            Some(PendingSpaceMemberAction::SelfDemote {
                user_id: "@admin:hs".to_owned(),
                target_level: 50,
            })
        );
        let confirmed = form
            .confirm_pending_member_action(vec!["!c1:hs".to_owned()], false)
            .expect("confirmed self-demote");
        assert_eq!(
            confirmed,
            vec![CoreCommand::SetUserPowerLevel {
                room_id: "!ops:hs".to_owned(),
                user_id: "@admin:hs".to_owned(),
                power_level: 50,
                cascade_child_room_ids: vec!["!c1:hs".to_owned()],
            }]
        );

        // 5. Profile retry after server error works because initial_name is not overwritten optimistically
        let sp = SpaceItem {
            id: "!ops:hs".to_owned(),
            code: "OP".to_owned(),
            name: "Ops".to_owned(),
            child_room_ids: Vec::new(),
            is_synthetic_dm_bucket: false,
        };
        form.open_for_space(
            "!ops:hs".to_owned(),
            SpaceSettingsTab::Profile,
            Some(&sp),
            "Old topic",
            None,
        );
        let _ = form
            .prepare_save_profile("Ops New", "Old topic", true, false)
            .expect("first save attempt");
        let mut err_snap = make_snapshot("!ops:hs", true, true, false);
        err_snap.last_error = Some("Permission denied".to_owned());
        assert!(form.hydrate_from_snapshot(&err_snap).is_none());
        assert!(form.profile_notice.is_none());
        // Retry with the exact same new name succeeds instead of saying "No profile changes"
        assert!(form
            .prepare_save_profile("Ops New", "Old topic", true, false)
            .is_ok());

        // 6. Opening a different Space resets all transient errors, confirmations, and scope flags
        form.cascade_to_children = true;
        form.members_error = Some("stale".to_owned());
        form.open_for_space(
            "!other:hs".to_owned(),
            SpaceSettingsTab::Profile,
            None,
            "",
            None,
        );
        assert_eq!(form.space_id, "!other:hs");
        assert!(!form.cascade_to_children);
        assert!(form.members_error.is_none());
        assert!(form.pending_member_action.is_none());

        // 7. Space Settings Roles & Permissions tab supports m.space.child and cascade ban+bulk-redact
        let mut space_snap = make_snapshot("!ops:hs", true, true, false);
        space_snap
            .power_levels
            .events
            .insert("m.space.child".to_owned(), 50);
        form.open_for_space(
            "!ops:hs".to_owned(),
            SpaceSettingsTab::Permissions,
            None,
            "",
            Some(&space_snap),
        );
        assert_eq!(form.active_tab, SpaceSettingsTab::Permissions);
        assert!(form.power_levels_editor.is_space);
        form.power_levels_editor
            .set_row_value(
                crate::modals::power_levels_editor::PowerLevelRowTarget::StateEvent(
                    "m.space.child",
                ),
                100,
                100,
            )
            .expect("update m.space.child");
        let pl_cmd = form
            .power_levels_editor
            .prepare_save_command("!ops:hs", 100, false)
            .expect("save space policy");
        assert!(matches!(
            pl_cmd,
            CoreCommand::UpdateRoomPowerLevelsPolicy { ref room_id, ref policy }
                if room_id == "!ops:hs" && policy.events.get("m.space.child") == Some(&100)
        ));

        form.cascade_to_children = true;
        form.pending_member_action = Some(PendingSpaceMemberAction::Moderate {
            user_id: "@spam:hs".to_owned(),
            display_name: "Spam".to_owned(),
            action: SpaceModerationAction::Ban,
            is_invited: false,
            also_remove_recent_messages: true,
        });
        let ban_cmds = form
            .confirm_pending_member_action(vec!["!c1:hs".to_owned()], false)
            .expect("confirm cascade ban + redact");
        assert_eq!(
            ban_cmds,
            vec![
                CoreCommand::SpaceModerateUser {
                    space_id: "!ops:hs".to_owned(),
                    user_id: "@spam:hs".to_owned(),
                    action: SpaceModerationAction::Ban,
                    reason: None,
                    cascade_child_room_ids: vec!["!c1:hs".to_owned()],
                },
                CoreCommand::RedactUserRecentMessages {
                    room_id: "!c1:hs".to_owned(),
                    user_id: "@spam:hs".to_owned(),
                    limit: None,
                    reason: None,
                },
            ]
        );
    }

    #[test]
    fn space_settings_security_tab_validates_knock_and_server_acl_lockout() {
        let mut form = SpaceSettingsFormState::default();
        let mut snap = make_snapshot("!ops:hs", true, true, false);
        snap.room_version = Some("6".to_owned());
        snap.supports_knock = false;
        form.open_for_space(
            "!ops:hs".to_owned(),
            SpaceSettingsTab::Security,
            None,
            "",
            Some(&snap),
        );

        // v6 rejects Knock on Space.
        assert!(form
            .prepare_update_join_rule(RoomJoinRuleMode::Knock, Some(&snap), false)
            .is_err());

        // v11 accepts Knock on Space.
        snap.room_version = Some("11".to_owned());
        snap.supports_knock = true;
        assert_eq!(
            form.prepare_update_join_rule(RoomJoinRuleMode::Knock, Some(&snap), false)
                .expect("space knock"),
            CoreCommand::UpdateRoomJoinRule {
                room_id: "!ops:hs".to_owned(),
                join_rule: RoomJoinRuleMode::Knock,
            }
        );

        // Server ACL guard blocks empty allow and self-lockout, permits safe ACL.
        assert!(form
            .prepare_apply_server_acl("", "", Some("@alice:hs"), true, false)
            .is_err());
        assert!(form
            .prepare_apply_server_acl("*", "hs", Some("@alice:hs"), true, false)
            .is_err());
        let acl_cmd = form
            .prepare_apply_server_acl(
                "*, *.partner.org",
                "bad.org",
                Some("@alice:hs"),
                true,
                false,
            )
            .expect("safe space ACL");
        assert_eq!(
            acl_cmd,
            CoreCommand::UpdateRoomServerAcl {
                room_id: "!ops:hs".to_owned(),
                allow: vec!["*".to_owned(), "*.partner.org".to_owned()],
                deny: vec!["bad.org".to_owned()],
                allow_ip_literals: true,
            }
        );

        form.reset();
        assert_eq!(form.active_tab, SpaceSettingsTab::Profile);
        assert!(!form.server_acl_dirty);
        assert!(form.server_acl_error.is_none());
    }

    #[test]
    fn space_settings_hydrate_preserves_open_custom_power_level_input() {
        let mut form = SpaceSettingsFormState::default();
        let snap = make_snapshot("!ops:hs", true, true, false);
        form.open_for_space(
            "!ops:hs".to_owned(),
            SpaceSettingsTab::Permissions,
            None,
            "",
            Some(&snap),
        );
        form.power_levels_editor.editing_custom_target = Some(
            crate::modals::power_levels_editor::PowerLevelRowTarget::StateEvent("m.space.child"),
        );
        assert!(!form.power_levels_editor.dirty);

        // Simulate repeated background state sync hydration while clean.
        form.hydrate_from_snapshot(&snap);
        form.hydrate_from_snapshot(&snap);
        assert_eq!(
            form.power_levels_editor.editing_custom_target,
            Some(
                crate::modals::power_levels_editor::PowerLevelRowTarget::StateEvent(
                    "m.space.child",
                )
            )
        );
    }
}
