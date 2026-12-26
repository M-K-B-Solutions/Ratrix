//! Shared granular `m.room.power_levels` Roles & Permissions editor for Room Settings
//! and Space Settings modals (`ratrix-ui`, pure GPUI + monochrome `ratrix-theme`).

use gpui::{div, prelude::*, px, AnyElement, Context, Entity, FontWeight, SharedString};
use ratrix_core::{
    apply_power_levels_policy_update, is_privileged_creator_power_level, parse_custom_power_level,
    CoreCommand, RoomPowerLevelsPolicy, RoomPowerLevelsPolicyUpdate, SPACE_CHILD_EVENT_TYPE,
};
use ratrix_theme::{palette, spacing, typography, SemanticHue};

use crate::{
    components::text_input::MonoTextInput,
    shell::RatrixShell,
    style::{
        mono_cta_button, mono_framed_action_button, mono_ghost_button, mono_rgb,
        mono_section_overline, mono_toggle_button, semantic_badge,
    },
};

/// Identifies a single threshold row in the granular `m.room.power_levels` policy editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PowerLevelRowTarget {
    UsersDefault,
    EventsDefault,
    StateDefault,
    Invite,
    Kick,
    Ban,
    Redact,
    NotificationsRoom,
    StateEvent(&'static str),
    /// Synchronized MatrixRTC voice/call permission (`org.matrix.msc3401.call.member` + `m.call.member`).
    CallMember,
}

/// Metadata describing a rendered permission row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerLevelRowSpec {
    pub target: PowerLevelRowTarget,
    pub label: &'static str,
    pub key_hint: &'static str,
}

pub const CORE_PERMISSION_ROWS: [PowerLevelRowSpec; 8] = [
    PowerLevelRowSpec {
        target: PowerLevelRowTarget::UsersDefault,
        label: "Default user role",
        key_hint: "users_default",
    },
    PowerLevelRowSpec {
        target: PowerLevelRowTarget::EventsDefault,
        label: "Send messages",
        key_hint: "events_default",
    },
    PowerLevelRowSpec {
        target: PowerLevelRowTarget::StateDefault,
        label: "Change settings (default)",
        key_hint: "state_default",
    },
    PowerLevelRowSpec {
        target: PowerLevelRowTarget::Invite,
        label: "Invite users",
        key_hint: "invite",
    },
    PowerLevelRowSpec {
        target: PowerLevelRowTarget::Kick,
        label: "Kick users / revoke invites",
        key_hint: "kick",
    },
    PowerLevelRowSpec {
        target: PowerLevelRowTarget::Ban,
        label: "Ban users",
        key_hint: "ban",
    },
    PowerLevelRowSpec {
        target: PowerLevelRowTarget::Redact,
        label: "Remove messages sent by others",
        key_hint: "redact",
    },
    PowerLevelRowSpec {
        target: PowerLevelRowTarget::NotificationsRoom,
        label: "Notify everyone (@room)",
        key_hint: "notifications.room",
    },
];

pub const EVENT_PERMISSION_ROWS: [PowerLevelRowSpec; 10] = [
    PowerLevelRowSpec {
        target: PowerLevelRowTarget::StateEvent("m.room.name"),
        label: "Change name",
        key_hint: "m.room.name",
    },
    PowerLevelRowSpec {
        target: PowerLevelRowTarget::StateEvent("m.room.topic"),
        label: "Change topic",
        key_hint: "m.room.topic",
    },
    PowerLevelRowSpec {
        target: PowerLevelRowTarget::StateEvent("m.room.avatar"),
        label: "Change avatar",
        key_hint: "m.room.avatar",
    },
    PowerLevelRowSpec {
        target: PowerLevelRowTarget::StateEvent("m.room.canonical_alias"),
        label: "Change canonical alias",
        key_hint: "m.room.canonical_alias",
    },
    PowerLevelRowSpec {
        target: PowerLevelRowTarget::StateEvent("m.room.history_visibility"),
        label: "Change history visibility",
        key_hint: "m.room.history_visibility",
    },
    PowerLevelRowSpec {
        target: PowerLevelRowTarget::StateEvent("m.room.power_levels"),
        label: "Change permissions",
        key_hint: "m.room.power_levels",
    },
    PowerLevelRowSpec {
        target: PowerLevelRowTarget::StateEvent("m.room.encryption"),
        label: "Enable encryption",
        key_hint: "m.room.encryption",
    },
    PowerLevelRowSpec {
        target: PowerLevelRowTarget::StateEvent("m.room.tombstone"),
        label: "Upgrade room",
        key_hint: "m.room.tombstone",
    },
    PowerLevelRowSpec {
        target: PowerLevelRowTarget::StateEvent("m.room.server_acl"),
        label: "Change server ACLs",
        key_hint: "m.room.server_acl",
    },
    PowerLevelRowSpec {
        target: PowerLevelRowTarget::StateEvent("m.room.pinned_events"),
        label: "Pin messages",
        key_hint: "m.room.pinned_events",
    },
];

pub const SPACE_CHILD_PERMISSION_ROW: PowerLevelRowSpec = PowerLevelRowSpec {
    target: PowerLevelRowTarget::StateEvent(SPACE_CHILD_EVENT_TYPE),
    label: "Manage Space channels",
    key_hint: SPACE_CHILD_EVENT_TYPE,
};

pub const CALL_MEMBER_PERMISSION_ROW: PowerLevelRowSpec = PowerLevelRowSpec {
    target: PowerLevelRowTarget::CallMember,
    label: "Start / Join Voice Calls",
    key_hint: "m.call.member + org.matrix.msc3401.call.member + m.rtc.member",
};

/// Preset power-level choices matching Element Web (`Default (0)`, `Moderator (50)`, `Admin (100)`).
pub const POWER_LEVEL_PRESETS: [(&str, i64); 3] = [
    ("Default (0)", 0),
    ("Moderator (50)", 50),
    ("Admin (100)", 100),
];

/// Pure, GPUI-free editing state for the granular `m.room.power_levels` editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerLevelsEditorState {
    pub is_space: bool,
    pub hydrated: bool,
    pub dirty: bool,
    pub baseline: RoomPowerLevelsPolicy,
    pub draft: RoomPowerLevelsPolicyUpdate,
    pub editing_custom_target: Option<PowerLevelRowTarget>,
    pub error: Option<String>,
    pub notice: Option<String>,
}

impl Default for PowerLevelsEditorState {
    fn default() -> Self {
        Self::new(false)
    }
}

impl PowerLevelsEditorState {
    pub fn new(is_space: bool) -> Self {
        let baseline = RoomPowerLevelsPolicy::default();
        let draft = baseline.to_update(is_space);
        Self {
            is_space,
            hydrated: false,
            dirty: false,
            baseline,
            draft,
            editing_custom_target: None,
            error: None,
            notice: None,
        }
    }

    pub fn reset(&mut self) {
        let is_space = self.is_space;
        *self = Self::new(is_space);
    }

    /// Hydrates from a fresh authoritative `RoomPowerLevelsPolicy` snapshot.
    /// Preserves unsaved local draft edits while `dirty` is true, and preserves an
    /// active inline `[CUSTOM]` input across background syncs even before the row is dirty.
    pub fn hydrate_from_policy(&mut self, policy: &RoomPowerLevelsPolicy) {
        self.baseline = policy.clone();
        if !self.hydrated || !self.dirty {
            self.draft = policy.to_update(self.is_space);
            self.hydrated = true;
            self.dirty = false;
            self.notice = None;
        }
    }

    /// Discards local draft changes and resets back to the last authoritative baseline.
    pub fn revert_to_baseline(&mut self) {
        self.draft = self.baseline.to_update(self.is_space);
        self.dirty = false;
        self.editing_custom_target = None;
        self.error = None;
        self.notice = None;
    }

    /// Clears stale optimistic notice on server error.
    pub fn on_server_error(&mut self) {
        self.notice = None;
    }

    /// Returns the baseline authoritative value for `target`.
    pub fn baseline_value(&self, target: PowerLevelRowTarget) -> i64 {
        match target {
            PowerLevelRowTarget::UsersDefault => self.baseline.users_default,
            PowerLevelRowTarget::EventsDefault => self.baseline.events_default,
            PowerLevelRowTarget::StateDefault => self.baseline.state_default,
            PowerLevelRowTarget::Invite => self.baseline.invite,
            PowerLevelRowTarget::Kick => self.baseline.kick,
            PowerLevelRowTarget::Ban => self.baseline.ban,
            PowerLevelRowTarget::Redact => self.baseline.redact,
            PowerLevelRowTarget::NotificationsRoom => self.baseline.notifications_room,
            PowerLevelRowTarget::StateEvent(ev) => self.baseline.effective_state_event_level(ev),
            PowerLevelRowTarget::CallMember => self.baseline.effective_call_member_level(),
        }
    }

    /// Returns the current working draft value for `target`.
    pub fn draft_value(&self, target: PowerLevelRowTarget) -> i64 {
        match target {
            PowerLevelRowTarget::UsersDefault => self.draft.users_default,
            PowerLevelRowTarget::EventsDefault => self.draft.events_default,
            PowerLevelRowTarget::StateDefault => self.draft.state_default,
            PowerLevelRowTarget::Invite => self.draft.invite,
            PowerLevelRowTarget::Kick => self.draft.kick,
            PowerLevelRowTarget::Ban => self.draft.ban,
            PowerLevelRowTarget::Redact => self.draft.redact,
            PowerLevelRowTarget::NotificationsRoom => self.draft.notifications_room,
            PowerLevelRowTarget::StateEvent(ev) => self
                .draft
                .events
                .get(ev)
                .copied()
                .unwrap_or(self.draft.state_default),
            PowerLevelRowTarget::CallMember => self
                .draft
                .call_member_level
                .unwrap_or(self.draft.state_default),
        }
    }

    /// Returns `true` when the acting user with `local_power_level` may edit `target`.
    pub fn can_edit_row(&self, local_power_level: i64, target: PowerLevelRowTarget) -> bool {
        if !self.baseline.can_edit_power_levels(local_power_level) {
            return false;
        }
        if is_privileged_creator_power_level(local_power_level) {
            return true;
        }
        self.baseline_value(target) <= local_power_level
    }

    /// Returns `true` when `preset_level` is assignable by `local_power_level`.
    #[inline]
    pub fn can_assign_level(&self, local_power_level: i64, level: i64) -> bool {
        is_privileged_creator_power_level(local_power_level) || level <= local_power_level
    }

    /// Updates a single threshold in the working draft after client-side Matrix authorization checks.
    pub fn set_row_value(
        &mut self,
        target: PowerLevelRowTarget,
        new_level: i64,
        local_power_level: i64,
    ) -> Result<(), String> {
        if !self.baseline.can_edit_power_levels(local_power_level) {
            let err = format!(
                "You need power level {} or higher to edit permissions.",
                self.baseline.power_levels_event_level()
            );
            self.error = Some(err.clone());
            return Err(err);
        }
        if !self.can_edit_row(local_power_level, target) {
            let err = format!(
                "Cannot modify this permission (current level {} exceeds your PL {}).",
                self.baseline_value(target),
                local_power_level
            );
            self.error = Some(err.clone());
            return Err(err);
        }
        if !self.can_assign_level(local_power_level, new_level) {
            let err = format!(
                "Cannot raise a permission above your own power level ({local_power_level})."
            );
            self.error = Some(err.clone());
            return Err(err);
        }

        match target {
            PowerLevelRowTarget::UsersDefault => self.draft.users_default = new_level,
            PowerLevelRowTarget::EventsDefault => self.draft.events_default = new_level,
            PowerLevelRowTarget::StateDefault => self.draft.state_default = new_level,
            PowerLevelRowTarget::Invite => self.draft.invite = new_level,
            PowerLevelRowTarget::Kick => self.draft.kick = new_level,
            PowerLevelRowTarget::Ban => self.draft.ban = new_level,
            PowerLevelRowTarget::Redact => self.draft.redact = new_level,
            PowerLevelRowTarget::NotificationsRoom => self.draft.notifications_room = new_level,
            PowerLevelRowTarget::StateEvent(ev) => {
                self.draft.events.insert(ev.to_owned(), new_level);
            }
            PowerLevelRowTarget::CallMember => {
                self.draft.call_member_level = Some(new_level);
            }
        }
        self.editing_custom_target = None;
        self.error = None;
        self.notice = None;
        self.recompute_dirty();
        Ok(())
    }

    /// Parses a custom integer string and applies it to `target`.
    pub fn apply_custom_value(
        &mut self,
        target: PowerLevelRowTarget,
        raw: &str,
        local_power_level: i64,
    ) -> Result<(), String> {
        let parsed = parse_custom_power_level(raw).inspect_err(|err| {
            self.error = Some(err.clone());
        })?;
        self.set_row_value(target, parsed, local_power_level)
    }

    /// Quick toggle for Announcement / Read-Only mode on rooms (`events_default = 50` vs `0`).
    pub fn toggle_announcement_read_only(
        &mut self,
        local_power_level: i64,
    ) -> Result<bool, String> {
        let next_level = if self.draft.events_default >= 50 {
            0
        } else {
            50
        };
        self.set_row_value(
            PowerLevelRowTarget::EventsDefault,
            next_level,
            local_power_level,
        )?;
        Ok(next_level >= 50)
    }

    fn recompute_dirty(&mut self) {
        self.dirty = self.draft != self.baseline.to_update(self.is_space);
    }

    /// Validates the full working draft against Matrix authorization rules and produces
    /// `CoreCommand::UpdateRoomPowerLevelsPolicy`.
    pub fn prepare_save_command(
        &mut self,
        room_id: &str,
        local_power_level: i64,
        busy: bool,
    ) -> Result<CoreCommand, String> {
        if busy {
            let err = "Wait for the current operation to finish.".to_owned();
            self.error = Some(err.clone());
            return Err(err);
        }
        if room_id.trim().is_empty() {
            let err = "No room or Space selected.".to_owned();
            self.error = Some(err.clone());
            return Err(err);
        }
        if let Err(err) =
            apply_power_levels_policy_update(&self.baseline, &self.draft, local_power_level)
        {
            self.error = Some(err.clone());
            self.notice = None;
            return Err(err);
        }
        self.dirty = false;
        self.editing_custom_target = None;
        self.error = None;
        self.notice = Some("Saving permissions...".to_owned());
        Ok(CoreCommand::UpdateRoomPowerLevelsPolicy {
            room_id: room_id.trim().to_owned(),
            policy: self.draft.clone(),
        })
    }
}

/// Scope selector identifying which modal owns the rendered `PowerLevelsEditorState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerLevelsEditorOwner {
    RoomSettings,
    SpaceSettings,
}

/// Formats a compact human-readable label for a numeric threshold.
pub fn format_threshold_badge(level: i64) -> String {
    match level {
        0 => "Default (0)".to_owned(),
        50 => "Moderator (50)".to_owned(),
        100 => "Admin (100)".to_owned(),
        other => format!("PL {other}"),
    }
}

/// Renders the shared Roles & Permissions editor section for either Room Settings or Space Settings.
#[allow(clippy::too_many_arguments)]
pub fn render_power_levels_editor(
    owner: PowerLevelsEditorOwner,
    editor: &PowerLevelsEditorState,
    custom_input: &Entity<MonoTextInput>,
    local_power_level: i64,
    busy: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let id_prefix = match owner {
        PowerLevelsEditorOwner::RoomSettings => "room-pl",
        PowerLevelsEditorOwner::SpaceSettings => "space-pl",
    };
    let can_edit_any = editor.baseline.can_edit_power_levels(local_power_level);
    let local_pl_label = if is_privileged_creator_power_level(local_power_level) {
        "CREATOR (IMMUTABLE)".to_owned()
    } else {
        format!("PL {local_power_level}")
    };
    let is_read_only_mode = editor.draft.events_default >= 50;
    let can_toggle_announcement = !editor.is_space
        && !busy
        && editor.can_edit_row(local_power_level, PowerLevelRowTarget::EventsDefault)
        && editor.can_assign_level(local_power_level, 50);

    let mut core_rows: Vec<AnyElement> = Vec::with_capacity(CORE_PERMISSION_ROWS.len());
    for (idx, spec) in CORE_PERMISSION_ROWS.iter().enumerate() {
        core_rows.push(render_permission_row(
            owner,
            id_prefix,
            "core",
            idx,
            *spec,
            editor,
            custom_input,
            local_power_level,
            busy,
            cx,
        ));
    }

    let mut event_specs: Vec<PowerLevelRowSpec> = EVENT_PERMISSION_ROWS.to_vec();
    if editor.is_space {
        event_specs.push(SPACE_CHILD_PERMISSION_ROW);
    }
    event_specs.push(CALL_MEMBER_PERMISSION_ROW);

    let mut event_rows: Vec<AnyElement> = Vec::with_capacity(event_specs.len());
    for (idx, spec) in event_specs.iter().enumerate() {
        event_rows.push(render_permission_row(
            owner,
            id_prefix,
            "ev",
            idx,
            *spec,
            editor,
            custom_input,
            local_power_level,
            busy,
            cx,
        ));
    }

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_3))
        // Header & local level summary
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(mono_section_overline("ROLES & PERMISSIONS (M.ROOM.POWER_LEVELS)"))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child(SharedString::from(format!("Your level: {local_pl_label}"))),
                ),
        )
        .when(!can_edit_any, |col| {
            col.child(
                div()
                    .p(px(spacing::SPACE_2))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child(SharedString::from(format!(
                        "Read-only: requires PL {} or higher to edit m.room.power_levels.",
                        editor.baseline.power_levels_event_level()
                    ))),
            )
        })
        // Room Announcement / Read-Only quick toggle
        .when(!editor.is_space, |col| {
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
                            .flex()
                            .flex_col()
                            .gap(px(spacing::SPACE_MICRO))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(mono_rgb(palette::PURE_WHITE))
                                            .child("Announcement / Read-Only Mode"),
                                    )
                                    .when(is_read_only_mode, |row| {
                                        row.child(semantic_badge("READ-ONLY", SemanticHue::Warn))
                                    }),
                            )
                            .child(
                                div()
                                    .font_family(typography::FONT_UI_SANS)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child(
                                        "Restricts sending messages to Moderators & Admins (events_default = 50 vs 0).",
                                    ),
                            ),
                    )
                    .child(if can_toggle_announcement {
                        mono_toggle_button(
                            SharedString::from(format!("{id_prefix}-announcement-toggle")),
                            if is_read_only_mode {
                                "[READ-ONLY: ON]"
                            } else {
                                "[READ-ONLY: OFF]"
                            },
                            is_read_only_mode,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_power_levels_announcement(owner, cx);
                        }))
                        .into_any_element()
                    } else {
                        div()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_1))
                            .border_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(if is_read_only_mode {
                                "[READ-ONLY: ON]"
                            } else {
                                "[READ-ONLY: OFF]"
                            })
                            .into_any_element()
                    }),
            )
        })
        // Core Defaults Group
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(mono_section_overline("CORE PERMISSIONS"))
                .child(
                    div()
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .flex_col()
                        .children(core_rows),
                ),
        )
        // Event Overrides Group
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(mono_section_overline("STATE & VOICE CALL EVENTS"))
                .child(
                    div()
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .flex_col()
                        .children(event_rows),
                ),
        )
        .when_some(editor.error.clone(), |col, err| {
            col.child(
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
                    .child(SharedString::from(err)),
            )
        })
        .when_some(editor.notice.clone(), |col, notice| {
            col.child(
                div()
                    .px(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_1))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                    .child(SharedString::from(notice)),
            )
        })
        // Save / Reset Footer
        .when(can_edit_any, |col| {
            let can_save = editor.dirty && !busy;
            col.child(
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
                            .child(if editor.dirty {
                                "Unsaved permission changes · Unknown custom events & member roles are preserved."
                            } else {
                                "All permissions match server state."
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(spacing::SPACE_2))
                            .when(editor.dirty, |btns| {
                                btns.child(
                                    mono_ghost_button(
                                        SharedString::from(format!("{id_prefix}-reset-btn")),
                                        "[RESET]",
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.reset_power_levels_editor(owner, cx);
                                    })),
                                )
                            })
                            .child(
                                mono_cta_button(
                                    SharedString::from(format!("{id_prefix}-save-btn")),
                                    "[SAVE PERMISSIONS]",
                                    can_save,
                                )
                                .when(can_save, |btn| {
                                    btn.on_click(cx.listener(move |this, _, _, cx| {
                                        this.submit_power_levels_policy(owner, cx);
                                    }))
                                }),
                            ),
                    ),
            )
        })
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_permission_row(
    owner: PowerLevelsEditorOwner,
    id_prefix: &'static str,
    group_tag: &'static str,
    idx: usize,
    spec: PowerLevelRowSpec,
    editor: &PowerLevelsEditorState,
    custom_input: &Entity<MonoTextInput>,
    local_power_level: i64,
    busy: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let current = editor.draft_value(spec.target);
    let baseline = editor.baseline_value(spec.target);
    let is_modified = current != baseline;
    let can_edit_row = editor.can_edit_row(local_power_level, spec.target) && !busy;
    let is_editing_custom = editor.editing_custom_target == Some(spec.target);
    let target = spec.target;

    let preset_buttons: Vec<AnyElement> = POWER_LEVEL_PRESETS
        .iter()
        .enumerate()
        .map(|(p_idx, (label, level))| {
            let level_val = *level;
            let active = current == level_val;
            let allowed = can_edit_row && editor.can_assign_level(local_power_level, level_val);
            if allowed {
                mono_toggle_button(
                    SharedString::from(format!("{id_prefix}-{group_tag}-{idx}-p{p_idx}")),
                    *label,
                    active,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_power_levels_row_preset(owner, target, level_val, cx);
                }))
                .into_any_element()
            } else {
                div()
                    .px(px(spacing::SPACE_1))
                    .py(px(spacing::SPACE_MICRO))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(if active {
                        palette::TEXT_SECONDARY
                    } else {
                        palette::TEXT_MUTED
                    }))
                    .child(*label)
                    .into_any_element()
            }
        })
        .collect();

    div()
        .id(SharedString::from(format!(
            "{id_prefix}-{group_tag}-row-{idx}"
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
                                .gap(px(spacing::SPACE_1))
                                .child(
                                    div()
                                        .font_family(typography::FONT_UI_SANS)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                        .child(spec.label),
                                )
                                .when(is_modified, |el| {
                                    el.child(
                                        div()
                                            .px(px(spacing::SPACE_1))
                                            .bg(mono_rgb(palette::PURE_WHITE))
                                            .text_color(mono_rgb(palette::INVERT_FG))
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_2XS))
                                            .font_weight(FontWeight::BOLD)
                                            .child("EDITED"),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(spec.key_hint),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px(spacing::SPACE_1))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_STRONG))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .child(SharedString::from(format_threshold_badge(current))),
                ),
        )
        .when(can_edit_row, |row| {
            row.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(spacing::SPACE_1))
                    .children(preset_buttons)
                    .child(
                        mono_framed_action_button(
                            SharedString::from(format!("{id_prefix}-{group_tag}-{idx}-custom")),
                            "[CUSTOM]",
                        )
                        .px(px(spacing::SPACE_1))
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.open_power_levels_custom_input(
                                    owner, target, current, window, cx,
                                );
                            },
                        )),
                    ),
            )
        })
        .when(is_editing_custom && can_edit_row, |row| {
            row.child(
                div()
                    .pt(px(spacing::SPACE_1))
                    .flex()
                    .items_center()
                    .gap(px(spacing::SPACE_1))
                    .child(div().flex_1().min_w_0().child(custom_input.clone()))
                    .child(
                        mono_cta_button(
                            SharedString::from(format!(
                                "{id_prefix}-{group_tag}-{idx}-custom-apply"
                            )),
                            "[SET]",
                            true,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.submit_power_levels_custom_input(owner, cx);
                        })),
                    )
                    .child(
                        mono_ghost_button(
                            SharedString::from(format!(
                                "{id_prefix}-{group_tag}-{idx}-custom-cancel"
                            )),
                            "[CANCEL]",
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.cancel_power_levels_custom_input(owner, cx);
                        })),
                    ),
            )
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratrix_core::{
        CALL_MEMBER_MSC3401_EVENT_TYPE, CALL_MEMBER_STABLE_EVENT_TYPE,
        PRIVILEGED_CREATOR_POWER_LEVEL,
    };

    #[test]
    fn power_levels_editor_gates_rows_presets_and_announcement_toggle() {
        let mut policy = RoomPowerLevelsPolicy::default();
        policy.events.insert("m.room.power_levels".to_owned(), 50);
        policy.events.insert("m.room.server_acl".to_owned(), 100);
        policy
            .events
            .insert(CALL_MEMBER_MSC3401_EVENT_TYPE.to_owned(), 0);
        policy
            .events
            .insert(CALL_MEMBER_STABLE_EVENT_TYPE.to_owned(), 0);

        let mut editor = PowerLevelsEditorState::new(false);
        editor.hydrate_from_policy(&policy);

        // Moderator (PL 50) can edit power_levels (50) and call.member (0), but NOT server_acl (100)
        assert!(editor.can_edit_row(50, PowerLevelRowTarget::EventsDefault));
        assert!(editor.can_edit_row(50, PowerLevelRowTarget::CallMember));
        assert!(!editor.can_edit_row(50, PowerLevelRowTarget::StateEvent("m.room.server_acl")));

        // Moderator cannot raise kick to 100
        assert!(editor
            .set_row_value(PowerLevelRowTarget::Kick, 100, 50)
            .is_err());
        assert!(!editor.dirty);

        // Moderator can toggle Announcement / Read-Only mode (0 -> 50 -> 0)
        assert_eq!(editor.toggle_announcement_read_only(50), Ok(true));
        assert_eq!(editor.draft.events_default, 50);
        assert!(editor.dirty);

        // Saving emits UpdateRoomPowerLevelsPolicy
        let cmd = editor
            .prepare_save_command("!room:hs", 50, false)
            .expect("valid save");
        assert!(matches!(
            cmd,
            CoreCommand::UpdateRoomPowerLevelsPolicy { ref room_id, ref policy }
                if room_id == "!room:hs" && policy.events_default == 50 && policy.call_member_level == Some(0)
        ));

        // Room v12 Privileged Creator can modify any row including PL 100 server_acl
        assert!(editor.can_edit_row(
            PRIVILEGED_CREATOR_POWER_LEVEL,
            PowerLevelRowTarget::StateEvent("m.room.server_acl")
        ));
        assert!(editor
            .apply_custom_value(
                PowerLevelRowTarget::StateEvent("m.room.server_acl"),
                "200",
                PRIVILEGED_CREATOR_POWER_LEVEL,
            )
            .is_ok());
        assert_eq!(
            editor.draft_value(PowerLevelRowTarget::StateEvent("m.room.server_acl")),
            200
        );
    }

    #[test]
    fn power_levels_editor_preserves_dirty_draft_on_background_hydration() {
        let mut editor = PowerLevelsEditorState::new(true);
        let initial = RoomPowerLevelsPolicy::default();
        editor.hydrate_from_policy(&initial);
        editor
            .set_row_value(
                PowerLevelRowTarget::StateEvent(SPACE_CHILD_EVENT_TYPE),
                100,
                100,
            )
            .unwrap();
        assert!(editor.dirty);

        let remote = RoomPowerLevelsPolicy {
            invite: 50,
            ..RoomPowerLevelsPolicy::default()
        };
        editor.hydrate_from_policy(&remote);
        // Dirty draft preserved
        assert_eq!(
            editor.draft_value(PowerLevelRowTarget::StateEvent(SPACE_CHILD_EVENT_TYPE)),
            100
        );
        // Revert restores remote baseline
        editor.revert_to_baseline();
        assert!(!editor.dirty);
        assert_eq!(editor.draft.invite, 50);
    }

    #[test]
    fn power_levels_editor_keeps_custom_input_open_across_background_hydration() {
        let mut editor = PowerLevelsEditorState::new(false);
        let initial = RoomPowerLevelsPolicy::default();
        editor.hydrate_from_policy(&initial);
        assert!(!editor.dirty);

        // User clicks [CUSTOM] on Kick row without modifying any value yet (editor remains clean).
        editor.editing_custom_target = Some(PowerLevelRowTarget::Kick);
        assert!(!editor.dirty);

        // Repeated background hydrations with identical policy must not close the active input.
        editor.hydrate_from_policy(&initial);
        assert_eq!(
            editor.editing_custom_target,
            Some(PowerLevelRowTarget::Kick)
        );
        assert!(!editor.dirty);

        // Background hydration with an updated remote policy still keeps the custom input open
        // while refreshing baseline/draft values.
        let updated = RoomPowerLevelsPolicy {
            invite: 25,
            ..RoomPowerLevelsPolicy::default()
        };
        editor.hydrate_from_policy(&updated);
        assert_eq!(
            editor.editing_custom_target,
            Some(PowerLevelRowTarget::Kick)
        );
        assert_eq!(editor.draft.invite, 25);

        // Invalid or above-own-PL custom values fail with an inline error and keep the input open.
        assert!(editor
            .apply_custom_value(PowerLevelRowTarget::Kick, "abc", 50)
            .is_err());
        assert!(editor.error.is_some());
        assert_eq!(
            editor.editing_custom_target,
            Some(PowerLevelRowTarget::Kick)
        );

        assert!(editor
            .apply_custom_value(PowerLevelRowTarget::Kick, "100", 50)
            .is_err());
        assert!(editor.error.is_some());
        assert_eq!(
            editor.editing_custom_target,
            Some(PowerLevelRowTarget::Kick)
        );

        // Applying a valid custom integer succeeds, marks dirty, clears error, and closes input.
        assert!(editor
            .apply_custom_value(PowerLevelRowTarget::Kick, "25", 50)
            .is_ok());
        assert!(editor.dirty);
        assert!(editor.error.is_none());
        assert_eq!(editor.editing_custom_target, None);
        assert_eq!(editor.draft_value(PowerLevelRowTarget::Kick), 25);
    }
}
