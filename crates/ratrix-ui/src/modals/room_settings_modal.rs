//! Sharp `0px` monochrome Room Settings Modal.

use gpui::{
    div, prelude::*, px, AnyElement, App, Context, Entity, Focusable, FontWeight, MouseButton,
    SharedString, Window,
};
use ratrix_core::{
    validate_room_alias, validate_room_id, BannedMemberItem, CoreCommand, RoomAliasAction,
    RoomItem, RoomJoinRuleMode, RoomKind, RoomMembersSnapshot, RoomNotificationMode,
    RoomSettingsPermissions, RoomSettingsSnapshot, SpaceItem, SYNTHETIC_DM_SPACE_ID,
};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    components::{
        avatar_converter::{render_avatar_converter_panel, AvatarConverterState, AvatarTarget},
        text_input::{InputEvent, MonoTextInput},
    },
    layouts::shared::render_avatar_or_monogram,
    modals::power_levels_editor::{
        render_power_levels_editor, PowerLevelsEditorOwner, PowerLevelsEditorState,
    },
    shell::RatrixShell,
    style::{
        modal_scrim_bg, mono_cta_button, mono_framed_action_button, mono_ghost_button,
        mono_hairline_h, mono_modal_header, mono_rgb, mono_section_overline, mono_toggle_button,
    },
    views::account_settings::format_room_notification_mode_long,
};

/// Active tab in `RoomSettingsModal`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum RoomSettingsTab {
    #[default]
    General,
    Permissions,
}

impl RoomSettingsTab {
    pub const ALL: [Self; 2] = [Self::General, Self::Permissions];

    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Permissions => "Roles & Permissions",
        }
    }
}

/// Selectable join rule mode in the Room Settings Access section.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum JoinRuleSelectionKind {
    #[default]
    Invite,
    Restricted,
    Public,
    Unsupported,
}

impl JoinRuleSelectionKind {
    pub fn from_mode(mode: &RoomJoinRuleMode) -> Self {
        match mode {
            RoomJoinRuleMode::Invite => Self::Invite,
            RoomJoinRuleMode::Restricted { .. } => Self::Restricted,
            RoomJoinRuleMode::Public => Self::Public,
            RoomJoinRuleMode::Knock | RoomJoinRuleMode::Other(_) => Self::Unsupported,
        }
    }
}

/// Formats a human-readable label for the room's current server-side join rule.
pub fn format_join_rule_label(mode: &RoomJoinRuleMode) -> String {
    match mode {
        RoomJoinRuleMode::Invite => "Invite Only".to_owned(),
        RoomJoinRuleMode::Restricted { allow_space_id } => {
            if allow_space_id.is_empty() {
                "Space Restricted".to_owned()
            } else {
                format!("Space Restricted ({allow_space_id})")
            }
        }
        RoomJoinRuleMode::Public => "Public".to_owned(),
        RoomJoinRuleMode::Knock => "Knock".to_owned(),
        RoomJoinRuleMode::Other(raw) => {
            if raw.trim().is_empty() {
                "Custom".to_owned()
            } else {
                format!("Custom ({raw})")
            }
        }
    }
}

/// Pure, GPUI-free form, hydration, validation, and confirmation state for the Room Settings modal.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RoomSettingsFormState {
    pub room_id: String,
    pub active_tab: RoomSettingsTab,
    pub initial_name: String,
    pub initial_topic: String,
    pub profile_hydrated_from_snapshot: bool,
    pub profile_dirty: bool,
    pub profile_error: Option<String>,
    pub profile_notice: Option<String>,
    pub avatar_notice: Option<String>,
    pub selected_join_rule_kind: JoinRuleSelectionKind,
    pub selected_allow_space_id: String,
    pub join_rule_dirty: bool,
    pub join_rule_error: Option<String>,
    pub join_rule_notice: Option<String>,
    pub alias_error: Option<String>,
    pub alias_notice: Option<String>,
    pub confirm_enable_e2ee: bool,
    pub e2ee_error: Option<String>,
    pub confirm_leave: bool,
    pub power_levels_editor: PowerLevelsEditorState,
}

impl RoomSettingsFormState {
    /// Computes the preferred default Space ID for Space-restricted join rules.
    pub fn default_parent_space_id(room: Option<&RoomItem>, spaces: &[SpaceItem]) -> String {
        if let Some(r) = room {
            let candidate = r.space_id.trim();
            if !candidate.is_empty()
                && candidate != SYNTHETIC_DM_SPACE_ID
                && spaces
                    .iter()
                    .any(|s| s.id == candidate && !s.is_synthetic_dm_bucket)
            {
                return candidate.to_owned();
            }
        }
        spaces
            .iter()
            .find(|s| !s.is_synthetic_dm_bucket && s.id != SYNTHETIC_DM_SPACE_ID)
            .map(|s| s.id.clone())
            .unwrap_or_default()
    }

    /// Initializes the modal state for `room_id`, using a cached snapshot if available or
    /// falling back to basic `RoomItem` metadata while the snapshot is loading.
    ///
    /// Returns `(initial_name, initial_topic, initial_restricted_space_id)` to populate inputs.
    pub fn open_for_room(
        &mut self,
        room_id: String,
        room: Option<&RoomItem>,
        snapshot: Option<&RoomSettingsSnapshot>,
        spaces: &[SpaceItem],
    ) -> (String, String, String) {
        self.reset();
        self.room_id = room_id;
        let fallback_space_id = Self::default_parent_space_id(room, spaces);

        if let Some(snap) = snapshot {
            self.profile_hydrated_from_snapshot = true;
            self.initial_name = snap.name.trim().to_owned();
            self.initial_topic = snap.topic.trim().to_owned();
            self.selected_join_rule_kind = JoinRuleSelectionKind::from_mode(&snap.join_rule);
            self.selected_allow_space_id = match &snap.join_rule {
                RoomJoinRuleMode::Restricted { allow_space_id } if !allow_space_id.is_empty() => {
                    allow_space_id.clone()
                }
                _ => fallback_space_id,
            };
            self.power_levels_editor
                .hydrate_from_policy(&snap.power_levels);
        } else {
            self.profile_hydrated_from_snapshot = false;
            self.initial_name = room.map(|r| r.name.trim().to_owned()).unwrap_or_default();
            self.initial_topic = room.map(|r| r.topic.trim().to_owned()).unwrap_or_default();
            self.selected_join_rule_kind = JoinRuleSelectionKind::Invite;
            self.selected_allow_space_id = fallback_space_id;
        }

        (
            self.initial_name.clone(),
            self.initial_topic.clone(),
            self.selected_allow_space_id.clone(),
        )
    }

    /// Hydrates live server state from a fresh `RoomSettingsSnapshot` for the open room.
    ///
    /// Returns `Some((name, topic))` when profile inputs should be updated (first snapshot arrival
    /// or when the user has not dirtied the profile inputs), and `None` when dirty user edits
    /// should be preserved.
    pub fn hydrate_from_snapshot(
        &mut self,
        snapshot: &RoomSettingsSnapshot,
        fallback_space_id: &str,
    ) -> Option<(String, String)> {
        if self.room_id.is_empty() || self.room_id != snapshot.room_id {
            return None;
        }

        if snapshot.is_encrypted {
            self.confirm_enable_e2ee = false;
            self.e2ee_error = None;
        }
        self.power_levels_editor
            .hydrate_from_policy(&snapshot.power_levels);

        if !self.join_rule_dirty {
            self.selected_join_rule_kind = JoinRuleSelectionKind::from_mode(&snapshot.join_rule);
            self.selected_allow_space_id = match &snapshot.join_rule {
                RoomJoinRuleMode::Restricted { allow_space_id } if !allow_space_id.is_empty() => {
                    allow_space_id.clone()
                }
                _ => fallback_space_id.to_owned(),
            };
        }

        let should_hydrate_profile = !self.profile_hydrated_from_snapshot || !self.profile_dirty;
        self.profile_hydrated_from_snapshot = true;
        if should_hydrate_profile {
            self.initial_name = snapshot.name.trim().to_owned();
            self.initial_topic = snapshot.topic.trim().to_owned();
            self.profile_notice = None;
            self.avatar_notice = None;
            Some((self.initial_name.clone(), self.initial_topic.clone()))
        } else {
            None
        }
    }

    /// Clears stale optimistic "sent" notices when the homeserver rejects a room settings change.
    pub fn on_server_error(&mut self) {
        self.profile_notice = None;
        self.avatar_notice = None;
        self.join_rule_notice = None;
        self.alias_notice = None;
        self.power_levels_editor.on_server_error();
    }

    /// Resets all form, confirmation, and validation state.
    pub fn reset(&mut self) {
        self.room_id.clear();
        self.active_tab = RoomSettingsTab::General;
        self.initial_name.clear();
        self.initial_topic.clear();
        self.profile_hydrated_from_snapshot = false;
        self.profile_dirty = false;
        self.profile_error = None;
        self.profile_notice = None;
        self.avatar_notice = None;
        self.selected_join_rule_kind = JoinRuleSelectionKind::Invite;
        self.selected_allow_space_id.clear();
        self.join_rule_dirty = false;
        self.join_rule_error = None;
        self.join_rule_notice = None;
        self.alias_error = None;
        self.alias_notice = None;
        self.confirm_enable_e2ee = false;
        self.e2ee_error = None;
        self.confirm_leave = false;
        self.power_levels_editor.reset();
    }

    /// Marks profile inputs as user-edited and clears stale profile errors/notices.
    pub fn on_profile_field_changed(&mut self) {
        self.profile_dirty = true;
        self.profile_error = None;
        self.profile_notice = None;
    }

    /// Validates profile inputs and produces `CoreCommand::UpdateRoomProfile`.
    pub fn prepare_save_profile(
        &mut self,
        name_raw: &str,
        topic_raw: &str,
    ) -> Result<CoreCommand, String> {
        if self.room_id.trim().is_empty() {
            let err = "No room selected.".to_owned();
            self.profile_error = Some(err.clone());
            self.profile_notice = None;
            return Err(err);
        }

        let trimmed_name = name_raw.trim();
        if trimmed_name.is_empty() {
            let err = "Room name cannot be empty.".to_owned();
            self.profile_error = Some(err.clone());
            self.profile_notice = None;
            return Err(err);
        }

        let trimmed_topic = topic_raw.trim();
        let topic = (!trimmed_topic.is_empty()).then(|| trimmed_topic.to_owned());

        // Keep `initial_name`/`initial_topic` anchored until `RoomSettingsUpdated` confirms.
        self.profile_dirty = false;
        self.profile_error = None;
        self.profile_notice = Some("Saving room profile...".to_owned());

        Ok(CoreCommand::UpdateRoomProfile {
            room_id: self.room_id.clone(),
            name: trimmed_name.to_owned(),
            topic,
        })
    }

    /// Selects a join rule mode in the UI.
    pub fn select_join_rule_kind(&mut self, kind: JoinRuleSelectionKind) {
        self.selected_join_rule_kind = kind;
        self.join_rule_dirty = true;
        self.join_rule_error = None;
        self.join_rule_notice = None;
    }

    /// Selects a Space ID for `RoomJoinRuleMode::Restricted`.
    pub fn select_restricted_space(&mut self, space_id: String) {
        self.selected_join_rule_kind = JoinRuleSelectionKind::Restricted;
        self.selected_allow_space_id = space_id;
        self.join_rule_dirty = true;
        self.join_rule_error = None;
        self.join_rule_notice = None;
    }

    /// Marks the fallback restricted Space ID input as edited.
    pub fn on_restricted_space_input_changed(&mut self, text: &str) {
        self.selected_allow_space_id = text.trim().to_owned();
        self.join_rule_dirty = true;
        self.join_rule_error = None;
        self.join_rule_notice = None;
    }

    /// Validates the selected join rule (and restricted Space ID if applicable) and emits
    /// `CoreCommand::UpdateRoomJoinRule`.
    pub fn prepare_apply_join_rule(
        &mut self,
        fallback_space_id_raw: &str,
    ) -> Result<CoreCommand, String> {
        if self.room_id.trim().is_empty() {
            let err = "No room selected.".to_owned();
            self.join_rule_error = Some(err.clone());
            self.join_rule_notice = None;
            return Err(err);
        }

        let join_rule = match self.selected_join_rule_kind {
            JoinRuleSelectionKind::Invite => RoomJoinRuleMode::Invite,
            JoinRuleSelectionKind::Public => RoomJoinRuleMode::Public,
            JoinRuleSelectionKind::Restricted => {
                let candidate = if !fallback_space_id_raw.trim().is_empty() {
                    fallback_space_id_raw.trim()
                } else {
                    self.selected_allow_space_id.trim()
                };
                match validate_room_id(candidate) {
                    Ok(valid_space_id) => {
                        self.selected_allow_space_id = valid_space_id.clone();
                        RoomJoinRuleMode::Restricted {
                            allow_space_id: valid_space_id,
                        }
                    }
                    Err(err) => {
                        self.join_rule_error = Some(err.clone());
                        self.join_rule_notice = None;
                        return Err(err);
                    }
                }
            }
            JoinRuleSelectionKind::Unsupported => {
                let err = "Select Invite Only, Space Restricted, or Public.".to_owned();
                self.join_rule_error = Some(err.clone());
                self.join_rule_notice = None;
                return Err(err);
            }
        };

        self.join_rule_dirty = false;
        self.join_rule_error = None;
        self.join_rule_notice = Some("Join rule update sent.".to_owned());

        Ok(CoreCommand::UpdateRoomJoinRule {
            room_id: self.room_id.clone(),
            join_rule,
        })
    }

    /// Clears stale alias errors/notices when the user edits the alias input.
    pub fn on_alias_field_changed(&mut self) {
        self.alias_error = None;
        self.alias_notice = None;
    }

    /// Validates a `#room:server` alias and produces `CoreCommand::ManageRoomAlias` (`Add`).
    pub fn prepare_add_alias(&mut self, alias_raw: &str) -> Result<CoreCommand, String> {
        if self.room_id.trim().is_empty() {
            let err = "No room selected.".to_owned();
            self.alias_error = Some(err.clone());
            self.alias_notice = None;
            return Err(err);
        }
        let valid_alias = match validate_room_alias(alias_raw) {
            Ok(alias) => alias,
            Err(err) => {
                self.alias_error = Some(err.clone());
                self.alias_notice = None;
                return Err(err);
            }
        };
        self.alias_error = None;
        self.alias_notice = Some("Room alias update sent.".to_owned());
        Ok(CoreCommand::ManageRoomAlias {
            room_id: self.room_id.clone(),
            action: RoomAliasAction::Add { alias: valid_alias },
        })
    }

    /// First step of the two-step Enable E2EE confirmation.
    pub fn request_enable_e2ee_confirmation(
        &mut self,
        is_encrypted: bool,
        can_enable_encryption: bool,
    ) -> Result<(), String> {
        if is_encrypted {
            let err = "End-to-end encryption is already active for this room.".to_owned();
            self.e2ee_error = Some(err.clone());
            self.confirm_enable_e2ee = false;
            return Err(err);
        }
        if !can_enable_encryption {
            let err = "You do not have permission to enable encryption.".to_owned();
            self.e2ee_error = Some(err.clone());
            self.confirm_enable_e2ee = false;
            return Err(err);
        }
        self.confirm_enable_e2ee = true;
        self.e2ee_error = None;
        Ok(())
    }

    /// Cancels a pending Enable E2EE confirmation.
    pub fn cancel_enable_e2ee_confirmation(&mut self) {
        self.confirm_enable_e2ee = false;
        self.e2ee_error = None;
    }

    /// Second step of the two-step Enable E2EE confirmation: emits `CoreCommand::EnableRoomEncryption`.
    pub fn confirm_enable_e2ee_command(
        &mut self,
        is_encrypted: bool,
        can_enable_encryption: bool,
    ) -> Result<CoreCommand, String> {
        if !self.confirm_enable_e2ee {
            let err = "Confirm enabling E2EE before proceeding.".to_owned();
            self.e2ee_error = Some(err.clone());
            return Err(err);
        }
        if is_encrypted {
            self.confirm_enable_e2ee = false;
            let err = "End-to-end encryption is already active for this room.".to_owned();
            self.e2ee_error = Some(err.clone());
            return Err(err);
        }
        if !can_enable_encryption {
            self.confirm_enable_e2ee = false;
            let err = "You do not have permission to enable encryption.".to_owned();
            self.e2ee_error = Some(err.clone());
            return Err(err);
        }
        if self.room_id.trim().is_empty() {
            self.confirm_enable_e2ee = false;
            let err = "No room selected.".to_owned();
            self.e2ee_error = Some(err.clone());
            return Err(err);
        }
        self.confirm_enable_e2ee = false;
        self.e2ee_error = None;
        Ok(CoreCommand::EnableRoomEncryption {
            room_id: self.room_id.clone(),
        })
    }

    /// First step of the two-step Leave Room confirmation.
    pub fn request_leave_confirmation(&mut self) {
        self.confirm_leave = true;
    }

    /// Cancels a pending Leave Room confirmation.
    pub fn cancel_leave_confirmation(&mut self) {
        self.confirm_leave = false;
    }

    /// Second step of the two-step Leave Room confirmation: emits `CoreCommand::LeaveRoom`.
    pub fn confirm_leave_command(&mut self) -> Result<CoreCommand, String> {
        if !self.confirm_leave || self.room_id.trim().is_empty() {
            return Err("Confirm leaving this room before proceeding.".to_owned());
        }
        self.confirm_leave = false;
        Ok(CoreCommand::LeaveRoom {
            room_id: self.room_id.clone(),
        })
    }
}

/// Interactive GPUI modal state for Room Settings.
pub struct RoomSettingsModalState {
    pub logic: RoomSettingsFormState,
    pub avatar_converter: AvatarConverterState,
    pub name_input: Entity<MonoTextInput>,
    pub topic_input: Entity<MonoTextInput>,
    pub restricted_space_input: Entity<MonoTextInput>,
    pub alias_input: Entity<MonoTextInput>,
    pub custom_policy_pl_input: Entity<MonoTextInput>,
}

impl RoomSettingsModalState {
    pub fn new(cx: &mut Context<RatrixShell>) -> Self {
        Self {
            logic: RoomSettingsFormState::default(),
            avatar_converter: AvatarConverterState::new(),
            name_input: cx.new(|cx| MonoTextInput::new("Room name", false, true, cx)),
            topic_input: cx.new(|cx| MonoTextInput::new("Optional room topic", false, true, cx)),
            restricted_space_input: cx
                .new(|cx| MonoTextInput::new("!space_id:server", false, true, cx)),
            alias_input: cx.new(|cx| MonoTextInput::new("#room:matrix.org", false, true, cx)),
            custom_policy_pl_input: cx
                .new(|cx| MonoTextInput::new("Custom PL (e.g. 25, 50, 100)", false, true, cx)),
        }
    }

    pub fn open_for_room(
        &mut self,
        room_id: String,
        room: Option<&RoomItem>,
        snapshot: Option<&RoomSettingsSnapshot>,
        spaces: &[SpaceItem],
        cx: &mut Context<RatrixShell>,
    ) {
        self.avatar_converter.clear(None, cx);
        let (name, topic, restricted_space_id) =
            self.logic.open_for_room(room_id, room, snapshot, spaces);
        self.name_input.update(cx, |inp, cx| inp.set_text(name, cx));
        self.topic_input
            .update(cx, |inp, cx| inp.set_text(topic, cx));
        self.restricted_space_input
            .update(cx, |inp, cx| inp.set_text(restricted_space_id, cx));
        self.alias_input.update(cx, |inp, cx| inp.clear(cx));
        self.custom_policy_pl_input
            .update(cx, |inp, cx| inp.clear(cx));
    }

    pub fn hydrate_from_snapshot(
        &mut self,
        snapshot: &RoomSettingsSnapshot,
        fallback_space_id: &str,
        cx: &mut Context<RatrixShell>,
    ) {
        let prev_allow = self.logic.selected_allow_space_id.clone();
        if let Some((name, topic)) = self
            .logic
            .hydrate_from_snapshot(snapshot, fallback_space_id)
        {
            self.name_input.update(cx, |inp, cx| inp.set_text(name, cx));
            self.topic_input
                .update(cx, |inp, cx| inp.set_text(topic, cx));
        }
        if !self.logic.join_rule_dirty && self.logic.selected_allow_space_id != prev_allow {
            let allow = self.logic.selected_allow_space_id.clone();
            self.restricted_space_input
                .update(cx, |inp, cx| inp.set_text(allow, cx));
        }
    }

    pub fn focus_initial(&self, window: &mut Window, cx: &mut App) {
        let handle = self.name_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    pub fn reset(&mut self, cx: &mut Context<RatrixShell>) {
        self.logic.reset();
        self.avatar_converter.clear(None, cx);
        self.name_input.update(cx, |inp, cx| inp.clear(cx));
        self.topic_input.update(cx, |inp, cx| inp.clear(cx));
        self.restricted_space_input
            .update(cx, |inp, cx| inp.clear(cx));
        self.alias_input.update(cx, |inp, cx| inp.clear(cx));
        self.custom_policy_pl_input
            .update(cx, |inp, cx| inp.clear(cx));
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
}

pub fn render_room_settings_modal(
    shell: &mut RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let room_id = shell.room_settings_form.logic.room_id.clone();
    let room = shell
        .state()
        .rooms
        .iter()
        .find(|r| r.id == room_id)
        .cloned();
    let snapshot = shell.state().room_settings_for(&room_id).cloned();
    let is_loading = shell.state().loading_room_settings_id.as_deref() == Some(room_id.as_str());

    let display_name = snapshot
        .as_ref()
        .map(|s| s.name.clone())
        .filter(|n| !n.trim().is_empty())
        .or_else(|| room.as_ref().map(|r| r.name.clone()))
        .unwrap_or_else(|| shell.room_settings_form.logic.initial_name.clone());
    let display_topic = snapshot
        .as_ref()
        .map(|s| s.topic.clone())
        .or_else(|| room.as_ref().map(|r| r.topic.clone()))
        .unwrap_or_else(|| shell.room_settings_form.logic.initial_topic.clone());

    let prefix = match room.as_ref().map(|r| (r.is_direct, r.kind)) {
        Some((true, _)) => "@",
        Some((false, RoomKind::Voice)) => "◈",
        _ => "#",
    };
    let room_header_label = if display_name.trim().is_empty() {
        room_id.clone()
    } else {
        format!("{prefix} {display_name}")
    };

    let permissions = snapshot
        .as_ref()
        .map(|s| s.permissions.clone())
        .unwrap_or_default();
    let is_encrypted = snapshot
        .as_ref()
        .map(|s| s.is_encrypted)
        .or_else(|| room.as_ref().map(|r| r.is_encrypted))
        .unwrap_or(false);
    let current_join_rule = snapshot
        .as_ref()
        .map(|s| s.join_rule.clone())
        .unwrap_or(RoomJoinRuleMode::Invite);
    let avatar_url = snapshot
        .as_ref()
        .and_then(|s| s.avatar_url.clone())
        .or_else(|| shell.state().room_avatar_url(&room_id).map(str::to_owned));
    let canonical_alias = snapshot.as_ref().and_then(|s| s.canonical_alias.clone());
    let alt_aliases = snapshot
        .as_ref()
        .map(|s| s.alt_aliases.clone())
        .unwrap_or_default();

    let real_spaces: Vec<SpaceItem> = shell
        .state()
        .spaces
        .iter()
        .filter(|s| !s.is_synthetic_dm_bucket && s.id != SYNTHETIC_DM_SPACE_ID)
        .cloned()
        .collect();
    let real_space_refs: Vec<&SpaceItem> = real_spaces.iter().collect();

    let avatar_monogram = SpaceItem::derive_code(&display_name);
    let notification_mode = shell.state().room_notification_mode_for(&room_id);
    let server_error = shell.state().room_settings_last_error.clone();
    let members_snapshot = shell.state().room_members_for(&room_id).cloned();
    let own_user_id = shell.state().auth.user_id().map(str::to_owned);
    let active_tab = shell.room_settings_form.logic.active_tab;
    let local_power_level = snapshot
        .as_ref()
        .map(|s| s.local_power_level)
        .or_else(|| members_snapshot.as_ref().map(|m| m.local_power_level))
        .unwrap_or(0);
    let tab_buttons: Vec<AnyElement> = RoomSettingsTab::ALL
        .into_iter()
        .map(|tab| {
            let active = tab == active_tab;
            mono_toggle_button(
                SharedString::from(format!("room-settings-tab-{tab:?}")),
                tab.label(),
                active,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.room_settings_form.logic.active_tab = tab;
                this.room_settings_form
                    .logic
                    .power_levels_editor
                    .editing_custom_target = None;
                cx.notify();
            }))
            .into_any_element()
        })
        .collect();

    div()
        .id("room-settings-modal-backdrop")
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
                .id("room-settings-modal-panel")
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .w(px(640.0))
                .max_h_full()
                .overflow_y_scroll()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_BRIGHT))
                .flex()
                .flex_col()
                .child(mono_modal_header(
                    SharedString::from(format!("ROOM SETTINGS · {room_header_label}")),
                    "room-settings-modal-close-btn",
                    cx.listener(|this, _, window, cx| {
                        this.close_modal(window, cx);
                    }),
                ))
                // Top tab switcher
                .child(
                    div()
                        .px(px(spacing::SPACE_4))
                        .py(px(spacing::SPACE_2))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_b_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .children(tab_buttons),
                )
                .when(is_loading, |panel| {
                    panel.child(
                        div()
                            .px(px(spacing::SPACE_4))
                            .py(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::BG_BASE))
                            .border_b_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child("Loading live room state from homeserver..."),
                    )
                })
                .when_some(server_error, |panel, err| {
                    panel.child(
                        div()
                            .px(px(spacing::SPACE_4))
                            .py(px(spacing::SPACE_2))
                            .bg(mono_rgb(palette::BG_BASE))
                            .border_b_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .child(render_validation_error_box(err)),
                    )
                })
                .child(match active_tab {
                    RoomSettingsTab::General => {
                        let profile_section = render_profile_section(
                            shell,
                            &room_id,
                            &permissions,
                            &display_name,
                            &display_topic,
                            avatar_monogram,
                            avatar_url.as_deref(),
                            cx,
                        );
                        let form = &shell.room_settings_form;
                        div()
                            .p(px(spacing::SPACE_4))
                            .flex()
                            .flex_col()
                            .gap(px(spacing::SPACE_3))
                            // 1. Profile Section (Avatar, Name, Topic)
                            .child(profile_section)
                            .child(mono_hairline_h())
                            // 2. Notifications Section (Available to all joined members)
                            .child(render_notifications_section(
                                &room_id,
                                notification_mode,
                                cx,
                            ))
                            .child(mono_hairline_h())
                            // 3. Access / Join Rules Section
                            .child(render_join_rules_section(
                                form,
                                &permissions,
                                &current_join_rule,
                                &real_space_refs,
                                cx,
                            ))
                            .child(mono_hairline_h())
                            // 4. Room Aliases Section
                            .child(render_aliases_section(
                                form,
                                &permissions,
                                canonical_alias.as_deref(),
                                &alt_aliases,
                                cx,
                            ))
                            .child(mono_hairline_h())
                            // 5. Encryption (E2EE) Section
                            .child(render_encryption_section(
                                form,
                                &permissions,
                                is_encrypted,
                                cx,
                            ))
                            .child(mono_hairline_h())
                            // 6. Danger Zone (Two-Step Leave Room)
                            .child(render_danger_zone_section(form, cx))
                            .into_any_element()
                    }
                    RoomSettingsTab::Permissions => div()
                        .p(px(spacing::SPACE_4))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_3))
                        .child(render_power_levels_editor(
                            PowerLevelsEditorOwner::RoomSettings,
                            &shell.room_settings_form.logic.power_levels_editor,
                            &shell.room_settings_form.custom_policy_pl_input,
                            local_power_level,
                            is_loading,
                            cx,
                        ))
                        .child(mono_hairline_h())
                        .child(render_permissions_and_bans_section(
                            &room_id,
                            members_snapshot.as_ref(),
                            own_user_id.as_deref(),
                            cx,
                        ))
                        .into_any_element(),
                }),
        )
        .into_any_element()
}

fn render_notifications_section(
    room_id: &str,
    active_mode: RoomNotificationMode,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let modes = [
        RoomNotificationMode::All,
        RoomNotificationMode::MentionsOnly,
        RoomNotificationMode::Muted,
    ];
    let buttons: Vec<AnyElement> = modes
        .into_iter()
        .map(|mode| {
            let rid = room_id.to_owned();
            let active = mode == active_mode;
            mono_toggle_button(
                SharedString::from(format!("room-settings-notif-{mode:?}")),
                format_room_notification_mode_long(mode),
                active,
            )
            .on_click(cx.listener(move |this, _, _, _| {
                this.dispatch(CoreCommand::SetRoomNotificationMode {
                    room_id: rid.clone(),
                    mode,
                });
            }))
            .into_any_element()
        })
        .collect();

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_2))
        .child(mono_section_overline("NOTIFICATIONS"))
        .child(
            div()
                .font_family(typography::FONT_UI_SANS)
                .text_size(px(typography::TEXT_XS))
                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                .child("Control desktop notifications and unread alerts for this room."),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .children(buttons),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_profile_section(
    shell: &mut RatrixShell,
    room_id: &str,
    permissions: &RoomSettingsPermissions,
    display_name: &str,
    display_topic: &str,
    avatar_monogram: String,
    avatar_url: Option<&str>,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let can_save_profile = permissions.can_edit_name || permissions.can_edit_topic;
    let avatar_subtitle = if let Some(url) = avatar_url {
        format!("Active: {url}")
    } else {
        "PNG, JPEG, GIF, WebP, BMP, ICO, TGA, PNM, QOI, or SVG".to_owned()
    };
    let avatar_el = render_avatar_or_monogram(
        shell,
        SharedString::from(format!("room-settings-avatar-{room_id}")),
        avatar_url,
        &avatar_monogram,
        36.0,
    );
    let form = &shell.room_settings_form;
    let converter_panel = render_avatar_converter_panel(
        AvatarTarget::Room(room_id.to_owned()),
        &form.avatar_converter,
        permissions.can_edit_avatar,
        false,
        cx,
    );

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_2))
        .child(mono_section_overline("ROOM PROFILE"))
        // Avatar tile + action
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
                .when(permissions.can_edit_avatar, |row| {
                    row.child(
                        mono_framed_action_button(
                            "room-settings-change-avatar-btn",
                            "[CHANGE AVATAR]",
                        )
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.pick_room_avatar(cx);
                        })),
                    )
                })
                .when(!permissions.can_edit_avatar, |row| {
                    row.child(
                        div()
                            .flex_shrink_0()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child("Read-only"),
                    )
                }),
        )
        .when_some(converter_panel, |col, panel| col.child(panel))
        .when_some(form.logic.avatar_notice.clone(), |col, notice| {
            col.child(render_status_notice_box(notice))
        })
        // Room Name
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(render_field_label("ROOM NAME"))
                .when(permissions.can_edit_name, |f| {
                    f.child(form.name_input.clone())
                })
                .when(!permissions.can_edit_name, |f| {
                    f.child(render_readonly_field_box(if display_name.is_empty() {
                        "—"
                    } else {
                        display_name
                    }))
                }),
        )
        // Room Topic
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(render_field_label("ROOM TOPIC"))
                .when(permissions.can_edit_topic, |f| {
                    f.child(form.topic_input.clone())
                })
                .when(!permissions.can_edit_topic, |f| {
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
            col.child(render_validation_error_box(err))
        })
        .when_some(form.logic.profile_notice.clone(), |col, notice| {
            col.child(render_status_notice_box(notice))
        })
        .when(can_save_profile, |col| {
            col.child(div().flex().items_center().justify_end().child(
                mono_cta_button("room-settings-save-profile-btn", "[SAVE PROFILE]", true).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.submit_room_settings_profile(cx);
                    }),
                ),
            ))
        })
        .into_any_element()
}

fn render_join_rules_section(
    form: &RoomSettingsModalState,
    permissions: &RoomSettingsPermissions,
    current_join_rule: &RoomJoinRuleMode,
    real_spaces: &[&SpaceItem],
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let current_label = format_join_rule_label(current_join_rule);
    let selected_kind = form.logic.selected_join_rule_kind;
    let selected_space_id = form.logic.selected_allow_space_id.clone();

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
                .child(mono_section_overline("ACCESS / JOIN RULES"))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .truncate()
                        .child(SharedString::from(format!("Current: {current_label}"))),
                ),
        )
        .when(!permissions.can_edit_join_rules, |col| {
            col.child(render_readonly_field_box(&format!(
                "{current_label} — Requires room permission to change."
            )))
        })
        .when(permissions.can_edit_join_rules, |col| {
            col.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        mono_toggle_button(
                            "room-settings-join-invite-btn",
                            "[INVITE ONLY]",
                            selected_kind == JoinRuleSelectionKind::Invite,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.room_settings_form
                                .logic
                                .select_join_rule_kind(JoinRuleSelectionKind::Invite);
                            cx.notify();
                        })),
                    )
                    .child(
                        mono_toggle_button(
                            "room-settings-join-restricted-btn",
                            "[SPACE RESTRICTED]",
                            selected_kind == JoinRuleSelectionKind::Restricted,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.room_settings_form
                                .logic
                                .select_join_rule_kind(JoinRuleSelectionKind::Restricted);
                            cx.notify();
                        })),
                    )
                    .child(
                        mono_toggle_button(
                            "room-settings-join-public-btn",
                            "[PUBLIC]",
                            selected_kind == JoinRuleSelectionKind::Public,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.room_settings_form
                                .logic
                                .select_join_rule_kind(JoinRuleSelectionKind::Public);
                            cx.notify();
                        })),
                    ),
            )
            .when(selected_kind == JoinRuleSelectionKind::Restricted, |col| {
                let space_buttons: Vec<AnyElement> = real_spaces
                    .iter()
                    .enumerate()
                    .map(|(idx, space)| {
                        let is_selected = selected_space_id == space.id;
                        let target_space_id = space.id.clone();
                        let label = format!("{} ({})", space.name, space.id);
                        mono_toggle_button(
                            SharedString::from(format!("room-settings-space-choice-{idx}")),
                            SharedString::from(label),
                            is_selected,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let id = target_space_id.clone();
                            this.room_settings_form
                                .logic
                                .select_restricted_space(id.clone());
                            this.room_settings_form
                                .restricted_space_input
                                .update(cx, |inp, cx| inp.set_text(id, cx));
                            cx.notify();
                        }))
                        .into_any_element()
                    })
                    .collect();

                col.child(
                    div()
                        .p(px(spacing::SPACE_2))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_2))
                        .child(render_field_label("ALLOWED SPACE (!space_id:server)"))
                        .when(!space_buttons.is_empty(), |box_el| {
                            box_el.child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap(px(spacing::SPACE_1))
                                    .children(space_buttons),
                            )
                        })
                        .child(form.restricted_space_input.clone()),
                )
            })
            .when_some(form.logic.join_rule_error.clone(), |col, err| {
                col.child(render_validation_error_box(err))
            })
            .when_some(form.logic.join_rule_notice.clone(), |col, notice| {
                col.child(render_status_notice_box(notice))
            })
            .child(
                div().flex().items_center().justify_end().child(
                    mono_framed_action_button(
                        "room-settings-apply-join-rule-btn",
                        "[APPLY JOIN RULE]",
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.submit_room_settings_join_rule(cx);
                    })),
                ),
            )
        })
        .into_any_element()
}

fn render_aliases_section(
    form: &RoomSettingsModalState,
    permissions: &RoomSettingsPermissions,
    canonical_alias: Option<&str>,
    alt_aliases: &[String],
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let can_edit = permissions.can_edit_aliases;

    let alt_rows: Vec<AnyElement> = alt_aliases
        .iter()
        .enumerate()
        .map(|(idx, alias)| {
            let alias_for_canonical = alias.clone();
            let alias_for_remove = alias.clone();
            div()
                .id(SharedString::from(format!("room-settings-alt-alias-{idx}")))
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
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .child(SharedString::from(alias.clone())),
                )
                .when(can_edit, |row| {
                    row.child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(spacing::SPACE_1))
                            .child(
                                mono_framed_action_button(
                                    SharedString::from(format!(
                                        "room-settings-set-canonical-{idx}"
                                    )),
                                    "[SET CANONICAL]",
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.dispatch_room_alias_action(
                                            RoomAliasAction::SetCanonical {
                                                alias: Some(alias_for_canonical.clone()),
                                            },
                                            cx,
                                        );
                                    },
                                )),
                            )
                            .child(
                                mono_ghost_button(
                                    SharedString::from(format!("room-settings-remove-alias-{idx}")),
                                    "[REMOVE]",
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.dispatch_room_alias_action(
                                            RoomAliasAction::Remove {
                                                alias: alias_for_remove.clone(),
                                            },
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    )
                })
                .into_any_element()
        })
        .collect();

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_2))
        .child(mono_section_overline("ROOM ALIASES"))
        // Canonical alias row
        .child(match canonical_alias {
            Some(canonical) => {
                let canonical_owned = canonical.to_owned();
                div()
                    .px(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_1))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_STRONG))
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
                                    .bg(mono_rgb(palette::PURE_WHITE))
                                    .text_color(mono_rgb(palette::INVERT_FG))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .font_weight(FontWeight::BOLD)
                                    .child("[CANONICAL]"),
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
                                    .child(SharedString::from(canonical_owned.clone())),
                            ),
                    )
                    .when(can_edit, |row| {
                        let canonical_for_remove = canonical_owned.clone();
                        row.child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_1))
                                .child(
                                    mono_ghost_button(
                                        "room-settings-unset-canonical-btn",
                                        "[UNSET CANONICAL]",
                                    )
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.dispatch_room_alias_action(
                                                RoomAliasAction::SetCanonical { alias: None },
                                                cx,
                                            );
                                        },
                                    )),
                                )
                                .child(
                                    mono_ghost_button(
                                        "room-settings-remove-canonical-btn",
                                        "[REMOVE]",
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.dispatch_room_alias_action(
                                                RoomAliasAction::Remove {
                                                    alias: canonical_for_remove.clone(),
                                                },
                                                cx,
                                            );
                                        },
                                    )),
                                ),
                        )
                    })
                    .into_any_element()
            }
            None => render_readonly_field_box("Canonical alias: None"),
        })
        // Alt aliases
        .when(!alt_rows.is_empty(), |col| {
            col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_1))
                    .children(alt_rows),
            )
        })
        // Add alias input (permission-gated)
        .when(can_edit, |col| {
            col.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(spacing::SPACE_2))
                    .child(div().flex_1().min_w_0().child(form.alias_input.clone()))
                    .child(
                        mono_framed_action_button("room-settings-add-alias-btn", "[+ ADD ALIAS]")
                            .flex_shrink_0()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.submit_room_settings_add_alias(cx);
                            })),
                    ),
            )
        })
        .when(!can_edit, |col| {
            col.child(
                div()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child("Requires room permission to manage aliases."),
            )
        })
        .when_some(form.logic.alias_error.clone(), |col, err| {
            col.child(render_validation_error_box(err))
        })
        .when_some(form.logic.alias_notice.clone(), |col, notice| {
            col.child(render_status_notice_box(notice))
        })
        .into_any_element()
}

fn render_encryption_section(
    form: &RoomSettingsModalState,
    permissions: &RoomSettingsPermissions,
    is_encrypted: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let confirm_e2ee = form.logic.confirm_enable_e2ee;
    let can_enable = permissions.can_enable_encryption;

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_2))
        .child(mono_section_overline("ENCRYPTION (E2EE)"))
        .when(is_encrypted, |col| {
            col.child(
                div()
                    .p(px(spacing::SPACE_2))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_STRONG))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .px(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::PURE_WHITE))
                            .text_color(mono_rgb(palette::INVERT_FG))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .child("[E2EE: ENABLED]"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .font_family(typography::FONT_UI_SANS)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child("End-to-end encryption is permanently active for this room."),
                    ),
            )
        })
        .when(!is_encrypted && !can_enable, |col| {
            col.child(
                div()
                    .p(px(spacing::SPACE_2))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .flex()
                    .items_center()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .px(px(spacing::SPACE_1))
                            .border_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child("[E2EE: OFF]"),
                    )
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child("Requires room permission to enable encryption."),
                    ),
            )
        })
        .when(!is_encrypted && can_enable && !confirm_e2ee, |col| {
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
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child("[E2EE: OFF]"),
                    )
                    .child(
                        mono_framed_action_button("room-settings-enable-e2ee-btn", "[ENABLE E2EE]")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.request_room_settings_enable_e2ee(cx);
                            })),
                    ),
            )
        })
        .when(!is_encrypted && can_enable && confirm_e2ee, |col| {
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
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .child("Warning: Enabling E2EE is permanent and cannot be undone."),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                mono_ghost_button(
                                    "room-settings-enable-e2ee-cancel-btn",
                                    "[CANCEL]",
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.room_settings_form
                                            .logic
                                            .cancel_enable_e2ee_confirmation();
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                mono_cta_button(
                                    "room-settings-enable-e2ee-confirm-btn",
                                    "[CONFIRM ENABLE E2EE]",
                                    true,
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.confirm_room_settings_enable_e2ee(cx);
                                    },
                                )),
                            ),
                    ),
            )
        })
        .when_some(form.logic.e2ee_error.clone(), |col, err| {
            col.child(render_validation_error_box(err))
        })
        .into_any_element()
}

fn render_permissions_and_bans_section(
    room_id: &str,
    members_snapshot: Option<&RoomMembersSnapshot>,
    own_user_id: Option<&str>,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let rid_refresh = room_id.to_owned();
    let Some(snap) = members_snapshot else {
        return div()
            .flex()
            .flex_col()
            .gap(px(spacing::SPACE_2))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(mono_section_overline("PERMISSIONS & BANNED USERS"))
                    .child(
                        mono_ghost_button("room-settings-load-members-btn", "[LOAD]").on_click(
                            cx.listener(move |this, _, _, _| {
                                this.dispatch(CoreCommand::FetchRoomMembers {
                                    room_id: rid_refresh.clone(),
                                });
                            }),
                        ),
                    ),
            )
            .child(render_readonly_field_box(
                "Loading room member roles and ban list...",
            ))
            .into_any_element();
    };

    let local_pl = if snap.is_local_privileged_creator() {
        "CREATOR (IMMUTABLE)".to_owned()
    } else {
        format!("PL {}", snap.local_power_level)
    };
    let summary = format!(
        "Your level: {local_pl} · Invite ≥ {} · Kick ≥ {} · Ban ≥ {} · Roles ≥ {}",
        snap.invite_level, snap.kick_level, snap.ban_level, snap.power_levels_event_level
    );

    let banned_rows: Vec<AnyElement> = snap
        .banned_members
        .iter()
        .enumerate()
        .map(|(idx, banned): (usize, &BannedMemberItem)| {
            let can_unban = snap.can_unban(own_user_id, banned);
            let rid = room_id.to_owned();
            let uid = banned.user_id.clone();
            let sub = match banned.reason.as_deref() {
                Some(r) => format!("{} · {r}", banned.user_id),
                None => banned.user_id.clone(),
            };
            div()
                .id(SharedString::from(format!("room-settings-banned-{idx}")))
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
                    row.child(
                        mono_framed_action_button(
                            SharedString::from(format!("room-settings-unban-{idx}")),
                            "[UNBAN]",
                        )
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.dispatch(CoreCommand::UnbanUser {
                                room_id: rid.clone(),
                                user_id: uid.clone(),
                                reason: None,
                            });
                        })),
                    )
                })
                .into_any_element()
        })
        .collect();

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_2))
        .child(mono_section_overline("PERMISSIONS & BANNED USERS"))
        .child(render_readonly_field_box(&summary))
        .when(banned_rows.is_empty(), |col| {
            col.child(
                div()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child("No banned users. Manage member roles in the Members panel."),
            )
        })
        .when(!banned_rows.is_empty(), |col| {
            col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_1))
                    .children(banned_rows),
            )
        })
        .into_any_element()
}

fn render_danger_zone_section(
    form: &RoomSettingsModalState,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let confirm_leave = form.logic.confirm_leave;

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_2))
        .child(mono_section_overline("DANGER ZONE"))
        .when(!confirm_leave, |col| {
            col.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        mono_ghost_button("room-settings-leave-btn", "[LEAVE ROOM]").on_click(
                            cx.listener(|this, _, _, cx| {
                                this.room_settings_form.logic.request_leave_confirmation();
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        mono_ghost_button("room-settings-close-footer-btn", "[CLOSE]").on_click(
                            cx.listener(|this, _, window, cx| {
                                this.close_modal(window, cx);
                            }),
                        ),
                    ),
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
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .child("Leave this room? You may need an invite to rejoin."),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                mono_ghost_button("room-settings-leave-cancel-btn", "[CANCEL]")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.room_settings_form.logic.cancel_leave_confirmation();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                mono_cta_button(
                                    "room-settings-leave-confirm-btn",
                                    "[CONFIRM LEAVE]",
                                    true,
                                )
                                .on_click(cx.listener(
                                    |this, _, window, cx| {
                                        this.confirm_leave_room_from_settings(window, cx);
                                    },
                                )),
                            ),
                    ),
            )
        })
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

fn render_readonly_field_box(text: &str) -> AnyElement {
    div()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .bg(mono_rgb(palette::BG_BASE))
        .border_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_XS))
        .text_color(mono_rgb(palette::TEXT_SECONDARY))
        .child(SharedString::from(text.to_owned()))
        .into_any_element()
}

fn render_validation_error_box(msg: String) -> AnyElement {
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
        .child(SharedString::from(format!("Error: {msg}")))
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

    fn sample_room(id: &str, space_id: &str, name: &str, topic: &str) -> RoomItem {
        RoomItem {
            id: id.to_owned(),
            space_id: space_id.to_owned(),
            name: name.to_owned(),
            topic: topic.to_owned(),
            kind: RoomKind::Text,
            is_direct: false,
            dm_peer_mxid: None,
            is_encrypted: false,
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
        }
    }

    fn sample_space(id: &str, name: &str) -> SpaceItem {
        SpaceItem {
            id: id.to_owned(),
            name: name.to_owned(),
            code: SpaceItem::derive_code(name),
            is_synthetic_dm_bucket: false,
            child_room_ids: Vec::new(),
        }
    }

    fn sample_snapshot(room_id: &str) -> RoomSettingsSnapshot {
        RoomSettingsSnapshot {
            room_id: room_id.to_owned(),
            name: "Engineering".to_owned(),
            topic: "Build & ship".to_owned(),
            avatar_url: Some("mxc://matrix.org/avatar".to_owned()),
            join_rule: RoomJoinRuleMode::Restricted {
                allow_space_id: "!space:matrix.org".to_owned(),
            },
            canonical_alias: Some("#eng:matrix.org".to_owned()),
            alt_aliases: vec!["#dev:matrix.org".to_owned()],
            is_encrypted: false,
            permissions: RoomSettingsPermissions {
                can_edit_name: true,
                can_edit_topic: true,
                can_edit_avatar: true,
                can_edit_join_rules: true,
                can_edit_aliases: true,
                can_enable_encryption: true,
                can_edit_power_levels: true,
            },
            local_power_level: 100,
            power_levels: ratrix_core::RoomPowerLevelsPolicy::default(),
        }
    }

    #[test]
    fn room_settings_form_hydrates_cleanly_and_preserves_dirty_edits() {
        let mut form = RoomSettingsFormState::default();
        let room = sample_room(
            "!r1:matrix.org",
            "!space:matrix.org",
            "Fallback",
            "Old topic",
        );
        let spaces = vec![sample_space("!space:matrix.org", "Eng Space")];

        let (init_name, init_topic, init_space) =
            form.open_for_room("!r1:matrix.org".to_owned(), Some(&room), None, &spaces);
        assert_eq!(init_name, "Fallback");
        assert_eq!(init_topic, "Old topic");
        assert_eq!(init_space, "!space:matrix.org");
        assert!(!form.profile_hydrated_from_snapshot);

        // First snapshot arrival hydrates profile inputs automatically.
        let snap1 = sample_snapshot("!r1:matrix.org");
        let hydrated = form.hydrate_from_snapshot(&snap1, "!space:matrix.org");
        assert_eq!(
            hydrated,
            Some(("Engineering".to_owned(), "Build & ship".to_owned()))
        );
        assert!(form.profile_hydrated_from_snapshot);
        assert_eq!(
            form.selected_join_rule_kind,
            JoinRuleSelectionKind::Restricted
        );

        // User edits profile input -> background snapshot refresh preserves dirty edits.
        form.on_profile_field_changed();
        let mut snap2 = snap1.clone();
        snap2.name = "Server Name".to_owned();
        snap2.topic = "Server Topic".to_owned();
        let hydrated_while_dirty = form.hydrate_from_snapshot(&snap2, "!space:matrix.org");
        assert_eq!(hydrated_while_dirty, None);

        // Reset clears everything cleanly.
        form.reset();
        assert!(form.room_id.is_empty());
        assert!(!form.profile_dirty);
        assert!(!form.confirm_enable_e2ee);
        assert!(!form.confirm_leave);
    }

    #[test]
    fn room_settings_validation_helpers_enforce_profile_alias_and_space_id() {
        let mut form = RoomSettingsFormState::default();
        let spaces = vec![sample_space("!space:matrix.org", "Eng Space")];
        form.open_for_room("!r1:matrix.org".to_owned(), None, None, &spaces);

        // Blank name rejected.
        assert!(form.prepare_save_profile("   ", "topic").is_err());
        assert!(form.profile_error.is_some());

        // Valid name + empty topic -> None.
        let cmd = form
            .prepare_save_profile("  Core Room  ", "   ")
            .expect("valid profile");
        assert_eq!(
            cmd,
            CoreCommand::UpdateRoomProfile {
                room_id: "!r1:matrix.org".to_owned(),
                name: "Core Room".to_owned(),
                topic: None,
            }
        );

        // Alias validation via validate_room_alias.
        assert!(form.prepare_add_alias("invalid_alias").is_err());
        assert!(form.alias_error.is_some());
        let alias_cmd = form
            .prepare_add_alias(" #general:matrix.org ")
            .expect("valid alias");
        assert_eq!(
            alias_cmd,
            CoreCommand::ManageRoomAlias {
                room_id: "!r1:matrix.org".to_owned(),
                action: RoomAliasAction::Add {
                    alias: "#general:matrix.org".to_owned(),
                },
            }
        );

        // Restricted join-rule Space ID validation via validate_room_id.
        form.select_join_rule_kind(JoinRuleSelectionKind::Restricted);
        assert!(form.prepare_apply_join_rule("not-a-space-id").is_err());
        assert!(form.join_rule_error.is_some());
        let join_cmd = form
            .prepare_apply_join_rule(" !space:matrix.org ")
            .expect("valid restricted space");
        assert_eq!(
            join_cmd,
            CoreCommand::UpdateRoomJoinRule {
                room_id: "!r1:matrix.org".to_owned(),
                join_rule: RoomJoinRuleMode::Restricted {
                    allow_space_id: "!space:matrix.org".to_owned(),
                },
            }
        );
    }

    #[test]
    fn room_settings_two_step_e2ee_and_leave_confirmations() {
        let mut form = RoomSettingsFormState::default();
        form.open_for_room("!r1:matrix.org".to_owned(), None, None, &[]);

        // Blocked when already encrypted or lacking permission.
        assert!(form.request_enable_e2ee_confirmation(true, true).is_err());
        assert!(!form.confirm_enable_e2ee);
        assert!(form.request_enable_e2ee_confirmation(false, false).is_err());
        assert!(!form.confirm_enable_e2ee);

        // Arm -> cancel -> arm -> confirm.
        form.request_enable_e2ee_confirmation(false, true)
            .expect("should arm");
        assert!(form.confirm_enable_e2ee);
        form.cancel_enable_e2ee_confirmation();
        assert!(!form.confirm_enable_e2ee);
        assert!(form.confirm_enable_e2ee_command(false, true).is_err());

        form.request_enable_e2ee_confirmation(false, true)
            .expect("should arm");
        let e2ee_cmd = form
            .confirm_enable_e2ee_command(false, true)
            .expect("confirm E2EE");
        assert_eq!(
            e2ee_cmd,
            CoreCommand::EnableRoomEncryption {
                room_id: "!r1:matrix.org".to_owned(),
            }
        );
        assert!(!form.confirm_enable_e2ee);

        // Leave Room two-step.
        assert!(form.confirm_leave_command().is_err());
        form.request_leave_confirmation();
        assert!(form.confirm_leave);
        form.cancel_leave_confirmation();
        assert!(!form.confirm_leave);
        form.request_leave_confirmation();
        let leave_cmd = form.confirm_leave_command().expect("confirm leave");
        assert_eq!(
            leave_cmd,
            CoreCommand::LeaveRoom {
                room_id: "!r1:matrix.org".to_owned(),
            }
        );
        assert!(!form.confirm_leave);
    }

    #[test]
    fn room_settings_roles_and_permissions_tab_hydrates_and_saves_policy() {
        let mut form = RoomSettingsFormState::default();
        let snap = sample_snapshot("!r1:matrix.org");
        form.open_for_room("!r1:matrix.org".to_owned(), None, Some(&snap), &[]);
        assert_eq!(form.active_tab, RoomSettingsTab::General);

        form.active_tab = RoomSettingsTab::Permissions;
        assert!(form
            .power_levels_editor
            .toggle_announcement_read_only(100)
            .expect("toggle read-only"));
        let cmd = form
            .power_levels_editor
            .prepare_save_command("!r1:matrix.org", 100, false)
            .expect("save policy");
        assert!(matches!(
            cmd,
            CoreCommand::UpdateRoomPowerLevelsPolicy { ref room_id, ref policy }
                if room_id == "!r1:matrix.org" && policy.events_default == 50
        ));
    }
}
