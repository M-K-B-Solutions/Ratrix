//! Collapsible right-hand Room Members panel and power-level-gated moderation popover.

use gpui::{
    div, prelude::*, px, AnyElement, Context, FontWeight, MouseButton, MouseDownEvent,
    SharedString, Window,
};
use ratrix_core::{
    parse_custom_power_level, CoreCommand, KnockedMemberItem, RoomMemberItem, RoomMemberMembership,
    RoomMemberRole, RoomMembersSnapshot,
};
use ratrix_theme::{palette, spacing, typography, SemanticHue};

use crate::{
    shell::RatrixShell,
    style::{
        mono_avatar_tile, mono_cta_button, mono_framed_action_button, mono_ghost_button, mono_rgb,
        mono_section_overline, mono_toggle_button, render_status_square, semantic_badge,
    },
    timeline_state::derive_monogram_initials,
    views::call_stage::clamp_context_menu_position,
};

pub const MEMBERS_PANEL_WIDTH: f32 = 240.0;
pub const MEMBER_POPOVER_WIDTH: f32 = 296.0;
pub const MEMBER_POPOVER_HEIGHT: f32 = 430.0;

/// Partitioned room members for the four monochrome sections in the Members panel.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GroupedRoomMembers<'a> {
    pub admins: Vec<&'a RoomMemberItem>,
    pub moderators: Vec<&'a RoomMemberItem>,
    pub members: Vec<&'a RoomMemberItem>,
    pub invited: Vec<&'a RoomMemberItem>,
}

impl<'a> GroupedRoomMembers<'a> {
    /// Total number of joined members across Admins, Moderators, and Members.
    #[inline]
    pub fn joined_count(&self) -> usize {
        self.admins.len() + self.moderators.len() + self.members.len()
    }
}

/// Partitions a slice of sorted `RoomMemberItem`s into Admins, Moderators, Members, and Invited,
/// preserving the input order within each bucket.
pub fn group_room_members(members: &[RoomMemberItem]) -> GroupedRoomMembers<'_> {
    let mut grouped = GroupedRoomMembers::default();
    for member in members {
        match member.membership {
            RoomMemberMembership::Invited => grouped.invited.push(member),
            RoomMemberMembership::Joined => match member.role {
                RoomMemberRole::Admin => grouped.admins.push(member),
                RoomMemberRole::Moderator => grouped.moderators.push(member),
                RoomMemberRole::Member => grouped.members.push(member),
            },
        }
    }
    grouped
}

/// Destructive moderation action requiring two-step confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModerationActionKind {
    Kick,
    Ban,
}

/// Action visibility flags for the Member Action Popover, computed strictly from
/// `RoomMembersSnapshot` permission helpers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemberPopoverPermissions {
    pub can_message: bool,
    pub can_kick: bool,
    pub can_revoke_invite: bool,
    pub can_ban: bool,
    pub can_change_power_level: bool,
    pub can_mute: bool,
    pub can_unmute: bool,
    pub can_remove_recent_messages: bool,
}

impl MemberPopoverPermissions {
    /// Computes which actions are available for `target` in `snapshot` for `local_user_id`.
    pub fn compute(
        snapshot: &RoomMembersSnapshot,
        local_user_id: Option<&str>,
        target: &RoomMemberItem,
    ) -> Self {
        let is_self = local_user_id == Some(target.user_id.as_str());
        let is_invited = target.membership == RoomMemberMembership::Invited;
        Self {
            can_message: !is_self,
            can_kick: !is_invited && snapshot.can_kick(local_user_id, target),
            can_revoke_invite: snapshot.can_revoke_invite(local_user_id, target),
            can_ban: snapshot.can_ban(local_user_id, target),
            can_change_power_level: !is_invited
                && snapshot.can_change_power_level(local_user_id, target),
            can_mute: !is_invited && snapshot.can_mute_member(local_user_id, target),
            can_unmute: !is_invited && snapshot.can_unmute_member(local_user_id, target),
            can_remove_recent_messages: !is_self && !is_invited && snapshot.can_redact_others(),
        }
    }

    /// Returns `true` if at least one action button should be shown.
    #[inline]
    pub const fn has_any(self) -> bool {
        self.can_message
            || self.can_kick
            || self.can_revoke_invite
            || self.can_ban
            || self.can_change_power_level
            || self.can_mute
            || self.can_unmute
            || self.can_remove_recent_messages
    }
}

/// Transient state for the floating Member Action Popover and its inline Kick/Ban/Power-Level confirmation.
#[derive(Debug, Clone, PartialEq)]
pub struct MemberActionPopoverState {
    pub room_id: String,
    pub member: RoomMemberItem,
    pub anchor_pos: (f32, f32),
    pub pending_moderation: Option<ModerationActionKind>,
    pub also_remove_recent_messages: bool,
    pub pending_bulk_redact_confirm: bool,
    pub pending_self_demote_level: Option<i64>,
    pub editing_custom_pl: bool,
    pub power_level_error: Option<String>,
}

impl MemberActionPopoverState {
    /// Opens a popover for `member` in `room_id` anchored at `(x, y)`.
    pub fn open(room_id: String, member: RoomMemberItem, x: f32, y: f32) -> Option<Self> {
        let trimmed_room = room_id.trim();
        if trimmed_room.is_empty() || member.user_id.trim().is_empty() {
            return None;
        }
        Some(Self {
            room_id: trimmed_room.to_owned(),
            member,
            anchor_pos: (x, y),
            pending_moderation: None,
            also_remove_recent_messages: false,
            pending_bulk_redact_confirm: false,
            pending_self_demote_level: None,
            editing_custom_pl: false,
            power_level_error: None,
        })
    }

    /// Enters the two-step inline confirmation for Kick or Ban.
    pub fn request_moderation(&mut self, kind: ModerationActionKind) {
        self.pending_moderation = Some(kind);
        self.also_remove_recent_messages = false;
        self.pending_bulk_redact_confirm = false;
        self.pending_self_demote_level = None;
        self.editing_custom_pl = false;
        self.power_level_error = None;
    }

    /// Enters the two-step inline confirmation for standalone bulk redaction.
    pub fn request_bulk_redact(&mut self) {
        self.pending_bulk_redact_confirm = true;
        self.pending_moderation = None;
        self.also_remove_recent_messages = false;
        self.pending_self_demote_level = None;
        self.editing_custom_pl = false;
        self.power_level_error = None;
    }

    /// Cancels any pending Kick/Ban, bulk redact, or self-demotion confirmation back to the action list.
    pub fn cancel_moderation(&mut self) {
        self.pending_moderation = None;
        self.also_remove_recent_messages = false;
        self.pending_bulk_redact_confirm = false;
        self.pending_self_demote_level = None;
        self.editing_custom_pl = false;
        self.power_level_error = None;
    }

    /// Validates a power-level change for the popover's target member, staging a self-demotion
    /// warning (`Ok(None)`) when demoting self or returning `CoreCommand::SetUserPowerLevel` (`Ok(Some)`).
    pub fn prepare_set_power_level(
        &mut self,
        snapshot: &RoomMembersSnapshot,
        local_user_id: Option<&str>,
        new_level: i64,
    ) -> Result<Option<CoreCommand>, String> {
        if let Err(err) = snapshot.can_set_power_level(local_user_id, &self.member, new_level) {
            self.power_level_error = Some(err.clone());
            return Err(err);
        }
        if self.member.power_level == new_level {
            self.power_level_error = None;
            self.editing_custom_pl = false;
            return Ok(None);
        }
        self.power_level_error = None;
        if snapshot.is_self_demotion(local_user_id, &self.member, new_level) {
            self.pending_moderation = None;
            self.editing_custom_pl = false;
            self.pending_self_demote_level = Some(new_level);
            return Ok(None);
        }
        self.editing_custom_pl = false;
        Ok(Some(CoreCommand::SetUserPowerLevel {
            room_id: self.room_id.clone(),
            user_id: self.member.user_id.clone(),
            power_level: new_level,
            cascade_child_room_ids: Vec::new(),
        }))
    }

    /// Parses custom power level text and delegates to `prepare_set_power_level`.
    pub fn prepare_custom_power_level(
        &mut self,
        snapshot: &RoomMembersSnapshot,
        local_user_id: Option<&str>,
        raw_level: &str,
    ) -> Result<Option<CoreCommand>, String> {
        let parsed = parse_custom_power_level(raw_level).inspect_err(|err| {
            self.power_level_error = Some(err.clone());
        })?;
        self.prepare_set_power_level(snapshot, local_user_id, parsed)
    }

    /// Confirms a staged self-demotion and emits `CoreCommand::SetUserPowerLevel`.
    pub fn confirm_self_demote_command(&mut self) -> Option<CoreCommand> {
        let level = self.pending_self_demote_level.take()?;
        Some(CoreCommand::SetUserPowerLevel {
            room_id: self.room_id.clone(),
            user_id: self.member.user_id.clone(),
            power_level: level,
            cascade_child_room_ids: Vec::new(),
        })
    }

    /// Builds `CoreCommand::KickUser` or `CoreCommand::BanUser` with an optional trimmed reason.
    pub fn build_moderation_command(&self, raw_reason: &str) -> Option<CoreCommand> {
        let kind = self.pending_moderation?;
        let trimmed = raw_reason.trim();
        let reason = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        match kind {
            ModerationActionKind::Kick => Some(CoreCommand::KickUser {
                room_id: self.room_id.clone(),
                user_id: self.member.user_id.clone(),
                reason,
            }),
            ModerationActionKind::Ban => Some(CoreCommand::BanUser {
                room_id: self.room_id.clone(),
                user_id: self.member.user_id.clone(),
                reason,
            }),
        }
    }

    /// Builds moderation command(s) including optional `CoreCommand::RedactUserRecentMessages`
    /// when `also_remove_recent_messages` is checked for a joined member.
    pub fn build_moderation_commands(&self, raw_reason: &str) -> Vec<CoreCommand> {
        let Some(primary) = self.build_moderation_command(raw_reason) else {
            return Vec::new();
        };
        let mut cmds = vec![primary];
        if self.also_remove_recent_messages
            && self.member.membership == RoomMemberMembership::Joined
        {
            let trimmed = raw_reason.trim();
            let reason = (!trimmed.is_empty()).then(|| trimmed.to_owned());
            cmds.push(CoreCommand::RedactUserRecentMessages {
                room_id: self.room_id.clone(),
                user_id: self.member.user_id.clone(),
                limit: None,
                reason,
            });
        }
        cmds
    }

    /// Builds a standalone `CoreCommand::RedactUserRecentMessages` command when confirmed.
    pub fn build_bulk_redact_command(&self, raw_reason: &str) -> Option<CoreCommand> {
        if !self.pending_bulk_redact_confirm {
            return None;
        }
        let trimmed = raw_reason.trim();
        let reason = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        Some(CoreCommand::RedactUserRecentMessages {
            room_id: self.room_id.clone(),
            user_id: self.member.user_id.clone(),
            limit: None,
            reason,
        })
    }
}

#[inline]
fn extract_mxid_localpart(user_id: &str) -> &str {
    user_id.split(':').next().unwrap_or(user_id)
}

#[inline]
fn role_badge_label(member: &RoomMemberItem) -> &'static str {
    match member.membership {
        RoomMemberMembership::Invited => "INVITED",
        RoomMemberMembership::Joined => match member.role {
            RoomMemberRole::Admin => "ADMIN",
            RoomMemberRole::Moderator => "MODERATOR",
            RoomMemberRole::Member => "MEMBER",
        },
    }
}

/// Renders the collapsible right-hand Room Members panel (or full-width drawer in Layout B).
pub fn render_members_panel(
    shell: &RatrixShell,
    full_width: bool,
    _window: &Window,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state();
    let active_room_id = state.active_room_id.clone();
    let own_user_id = state.auth.user_id().map(str::to_owned);
    let snapshot = state.room_members_for(&active_room_id).cloned();
    let is_loading = state.loading_members_room_id.as_deref() == Some(active_room_id.as_str());
    let can_invite = snapshot
        .as_ref()
        .is_some_and(RoomMembersSnapshot::can_invite);
    let bulk_redact_report = state
        .last_bulk_redact_report
        .as_ref()
        .filter(|r| r.room_id == active_room_id)
        .cloned();

    let grouped = snapshot
        .as_ref()
        .map(|s| group_room_members(&s.members))
        .unwrap_or_default();
    let header_title = if snapshot.is_some() {
        format!("MEMBERS ({})", grouped.joined_count())
    } else {
        "MEMBERS".to_owned()
    };

    let container = if full_width {
        div()
            .id("members-panel-pane")
            .relative()
            .flex_1()
            .w_full()
            .h_full()
    } else {
        div()
            .id("members-panel-pane")
            .relative()
            .w(px(MEMBERS_PANEL_WIDTH))
            .flex_shrink_0()
            .h_full()
            .border_l_1()
            .border_color(mono_rgb(palette::BORDER_SUBTLE))
    };

    container
        .flex()
        .flex_col()
        .min_h_0()
        .bg(mono_rgb(palette::BG_ELEVATED))
        // Panel Header
        .child(
            div()
                .h(px(spacing::ROOM_HEADER_HEIGHT))
                .flex_shrink_0()
                .px(px(spacing::SPACE_3))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(SharedString::from(header_title)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .flex_shrink_0()
                        .child(
                            mono_ghost_button("members-refresh-btn", "↻").on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.refresh_room_members(cx);
                                },
                            )),
                        )
                        .when(can_invite, |actions| {
                            actions.child(
                                mono_ghost_button("members-invite-toggle-btn", "+ INVITE")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_members_invite_bar(window, cx);
                                    })),
                            )
                        })
                        .child(
                            mono_ghost_button("members-close-btn", "X").on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.close_members_panel(cx);
                                },
                            )),
                        ),
                ),
        )
        // Inline Invite Bar
        .when(shell.members_invite_open && can_invite, |panel| {
            panel.child(
                div()
                    .flex_shrink_0()
                    .p(px(spacing::SPACE_2))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_b_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_2))
                    .child(shell.members_invite_input.clone())
                    .when_some(shell.members_invite_error.clone(), |bar, err| {
                        bar.child(
                            div()
                                .p(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .border_1()
                                .border_color(mono_rgb(palette::BORDER_STRONG))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child(SharedString::from(err)),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(spacing::SPACE_1))
                            .child(
                                mono_ghost_button("members-invite-cancel-btn", "CANCEL").on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.close_members_invite_bar(cx);
                                    }),
                                ),
                            )
                            .child(
                                mono_cta_button("members-invite-send-btn", "SEND", true).on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.submit_member_invite(window, cx);
                                    }),
                                ),
                            ),
                    ),
            )
        })
        // Scrollable Member List Body
        .child(
            div()
                .id("members-panel-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .p(px(spacing::SPACE_2))
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_3))
                .when_some(bulk_redact_report, |body, report| {
                    body.child(
                        div()
                            .id("members-bulk-redact-report")
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::BG_BASE))
                            .border_l_2()
                            .border_color(mono_rgb(if report.has_failures() {
                                palette::BORDER_BRIGHT
                            } else {
                                palette::BORDER_STRONG
                            }))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(spacing::SPACE_1))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                    .child(SharedString::from(report.summary)),
                            )
                            .child(
                                mono_ghost_button("members-bulk-redact-dismiss", "×").on_click(
                                    cx.listener(|this, _, _, _| {
                                        this.dispatch(CoreCommand::DismissBulkRedactReport);
                                    }),
                                ),
                            ),
                    )
                })
                .when(snapshot.is_none(), |body| {
                    let msg = if is_loading {
                        "Loading members..."
                    } else {
                        "No members loaded."
                    };
                    body.child(
                        div()
                            .py(px(spacing::SPACE_4))
                            .px(px(spacing::SPACE_2))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(msg),
                    )
                })
                .when(snapshot.is_some(), |body| {
                    let mut list = body;
                    let snap_ref = snapshot.as_ref().expect("snapshot checked");
                    if !snap_ref.knocked_members.is_empty() {
                        list = list.child(render_join_requests_section(
                            snap_ref,
                            &active_room_id,
                            own_user_id.as_deref(),
                            cx,
                        ));
                    }
                    if !grouped.admins.is_empty() {
                        list = list.child(render_member_section(
                            format!("ADMINS — {}", grouped.admins.len()),
                            &grouped.admins,
                            snap_ref,
                            state,
                            &active_room_id,
                            own_user_id.as_deref(),
                            cx,
                        ));
                    }
                    if !grouped.moderators.is_empty() {
                        list = list.child(render_member_section(
                            format!("MODERATORS — {}", grouped.moderators.len()),
                            &grouped.moderators,
                            snap_ref,
                            state,
                            &active_room_id,
                            own_user_id.as_deref(),
                            cx,
                        ));
                    }
                    if !grouped.members.is_empty() {
                        list = list.child(render_member_section(
                            format!("MEMBERS — {}", grouped.members.len()),
                            &grouped.members,
                            snap_ref,
                            state,
                            &active_room_id,
                            own_user_id.as_deref(),
                            cx,
                        ));
                    }
                    if !grouped.invited.is_empty() {
                        list = list.child(render_member_section(
                            format!("INVITED — {}", grouped.invited.len()),
                            &grouped.invited,
                            snap_ref,
                            state,
                            &active_room_id,
                            own_user_id.as_deref(),
                            cx,
                        ));
                    }
                    if !snap_ref.banned_members.is_empty() {
                        list = list.child(render_banned_section(
                            snap_ref,
                            &active_room_id,
                            own_user_id.as_deref(),
                            is_loading,
                            cx,
                        ));
                    }
                    list
                }),
        )
        .into_any_element()
}

fn render_member_section(
    header: String,
    members: &[&RoomMemberItem],
    snap: &RoomMembersSnapshot,
    state: &ratrix_core::AppState,
    room_id: &str,
    own_user_id: Option<&str>,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let mut section = div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_1))
        .child(mono_section_overline(header).px(px(spacing::SPACE_1)));

    for (ix, member) in members.iter().enumerate() {
        let member_owned = (*member).clone();
        let member_for_right = member_owned.clone();
        let room_for_left = room_id.to_owned();
        let room_for_right = room_id.to_owned();
        let is_self = own_user_id == Some(member.user_id.as_str());
        let is_invited = member.membership == RoomMemberMembership::Invited;
        let is_muted = !is_invited && snap.is_member_muted(member);
        let can_revoke_invite = snap.can_revoke_invite(own_user_id, member);
        let revoke_room_id = room_id.to_owned();
        let revoke_user_id = member.user_id.clone();

        let secondary_label = if is_self {
            "(you)".to_owned()
        } else {
            extract_mxid_localpart(&member.user_id).to_owned()
        };

        let right_tag = if is_invited {
            if can_revoke_invite {
                None
            } else {
                Some("INVITED".to_owned())
            }
        } else if matches!(
            member.role,
            RoomMemberRole::Admin | RoomMemberRole::Moderator
        ) {
            Some(format_member_power_level_badge(member.power_level))
        } else {
            None
        };

        let row_id = SharedString::from(format!("member-row-{}-{}", ix, member.user_id));

        section = section.child(
            div()
                .id(row_id)
                .cursor_pointer()
                .px(px(spacing::SPACE_1))
                .py(px(spacing::SPACE_1))
                .bg(mono_rgb(palette::BG_ELEVATED))
                .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.open_member_action_popover(
                            room_for_left.clone(),
                            member_owned.clone(),
                            f32::from(ev.position.x),
                            f32::from(ev.position.y),
                            cx,
                        );
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.open_member_action_popover(
                            room_for_right.clone(),
                            member_for_right.clone(),
                            f32::from(ev.position.x),
                            f32::from(ev.position.y),
                            cx,
                        );
                    }),
                )
                .child(mono_avatar_tile(
                    derive_monogram_initials(&member.display_name),
                    24.0,
                ))
                .when_some(state.peer_presence(&member.user_id), |row, status| {
                    row.child(render_status_square(status, 6.0))
                })
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(typography::FONT_UI_SANS)
                                .text_size(px(typography::TEXT_SM))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .child(SharedString::from(member.display_name.clone())),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(SharedString::from(secondary_label)),
                        ),
                )
                .when(is_muted, |row| {
                    row.child(semantic_badge("MUTED", SemanticHue::Warn))
                })
                .when(can_revoke_invite, |row| {
                    row.child(
                        mono_framed_action_button(
                            SharedString::from(format!("member-revoke-invite-btn-{ix}")),
                            "[REVOKE INVITE]",
                        )
                        .px(px(spacing::SPACE_1))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.dispatch(CoreCommand::KickUser {
                                room_id: revoke_room_id.clone(),
                                user_id: revoke_user_id.clone(),
                                reason: None,
                            });
                        })),
                    )
                })
                .when_some(right_tag, |row, tag| {
                    row.child(
                        div()
                            .flex_shrink_0()
                            .px(px(spacing::SPACE_1))
                            .border_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child(SharedString::from(tag)),
                    )
                }),
        );
    }

    section.into_any_element()
}

fn render_join_requests_section(
    snap: &RoomMembersSnapshot,
    room_id: &str,
    own_user_id: Option<&str>,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let mut section = div().flex().flex_col().gap(px(spacing::SPACE_1)).child(
        mono_section_overline(format!("JOIN REQUESTS — {}", snap.knocked_members.len()))
            .px(px(spacing::SPACE_1)),
    );

    for (ix, knocked) in snap.knocked_members.iter().enumerate() {
        let can_approve = snap.can_approve_knock(own_user_id, knocked);
        let can_deny = snap.can_deny_knock(own_user_id, knocked);
        let can_ban = snap.can_ban_knock(own_user_id, knocked);
        let rid_approve = room_id.to_owned();
        let uid_approve = knocked.user_id.clone();
        let rid_deny = room_id.to_owned();
        let uid_deny = knocked.user_id.clone();
        let rid_ban = room_id.to_owned();
        let uid_ban = knocked.user_id.clone();

        section = section.child(
            div()
                .id(SharedString::from(format!("member-knock-row-{ix}")))
                .px(px(spacing::SPACE_1))
                .py(px(spacing::SPACE_1))
                .bg(mono_rgb(palette::BG_BASE))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(mono_avatar_tile(
                            derive_monogram_initials(&knocked.display_name),
                            24.0,
                        ))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(typography::FONT_UI_SANS)
                                        .text_size(px(typography::TEXT_SM))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .child(SharedString::from(knocked.display_name.clone())),
                                )
                                .child(
                                    div()
                                        .min_w_0()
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
                            .px(px(spacing::SPACE_1))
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
                                        SharedString::from(format!("member-knock-approve-{ix}")),
                                        "[APPROVE]",
                                        true,
                                    )
                                    .px(px(spacing::SPACE_1))
                                    .on_click(cx.listener(
                                        move |this, _, _, _| {
                                            this.dispatch(CoreCommand::InviteUserToRoom {
                                                room_id: rid_approve.clone(),
                                                user_id: uid_approve.clone(),
                                            });
                                        },
                                    )),
                                )
                            })
                            .when(can_deny, |row| {
                                row.child(
                                    mono_framed_action_button(
                                        SharedString::from(format!("member-knock-deny-{ix}")),
                                        "[DENY]",
                                    )
                                    .px(px(spacing::SPACE_1))
                                    .on_click(cx.listener(
                                        move |this, _, _, _| {
                                            this.dispatch(CoreCommand::KickUser {
                                                room_id: rid_deny.clone(),
                                                user_id: uid_deny.clone(),
                                                reason: Some("Join request denied".to_owned()),
                                            });
                                        },
                                    )),
                                )
                            })
                            .when(can_ban, |row| {
                                row.child(
                                    mono_ghost_button(
                                        SharedString::from(format!("member-knock-ban-{ix}")),
                                        "[BAN]",
                                    )
                                    .px(px(spacing::SPACE_1))
                                    .on_click(cx.listener(
                                        move |this, _, _, _| {
                                            this.dispatch(CoreCommand::BanUser {
                                                room_id: rid_ban.clone(),
                                                user_id: uid_ban.clone(),
                                                reason: None,
                                            });
                                        },
                                    )),
                                )
                            }),
                    )
                }),
        );
    }

    section.into_any_element()
}

/// Computes available moderation actions for a pending knock request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnockActionPermissions {
    pub can_approve: bool,
    pub can_deny: bool,
    pub can_ban: bool,
}

impl KnockActionPermissions {
    pub fn compute(
        snapshot: &RoomMembersSnapshot,
        local_user_id: Option<&str>,
        target: &KnockedMemberItem,
    ) -> Self {
        Self {
            can_approve: snapshot.can_approve_knock(local_user_id, target),
            can_deny: snapshot.can_deny_knock(local_user_id, target),
            can_ban: snapshot.can_ban_knock(local_user_id, target),
        }
    }
}

fn render_banned_section(
    snap: &RoomMembersSnapshot,
    room_id: &str,
    own_user_id: Option<&str>,
    is_busy: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let mut section = div().flex().flex_col().gap(px(spacing::SPACE_1)).child(
        mono_section_overline(format!("BANNED ({})", snap.banned_members.len()))
            .px(px(spacing::SPACE_1)),
    );

    for (ix, banned) in snap.banned_members.iter().enumerate() {
        let can_unban = snap.can_unban(own_user_id, banned);
        let rid = room_id.to_owned();
        let uid = banned.user_id.clone();
        let reason_line = banned.reason.as_deref().map(|r| format!("Reason: {r}"));
        section = section.child(
            div()
                .id(SharedString::from(format!("member-banned-row-{ix}")))
                .px(px(spacing::SPACE_1))
                .py(px(spacing::SPACE_1))
                .bg(mono_rgb(palette::BG_BASE))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_1))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(typography::FONT_UI_SANS)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child(SharedString::from(banned.display_name.clone())),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(SharedString::from(banned.user_id.clone())),
                        )
                        .when_some(reason_line, |col, reason| {
                            col.child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child(SharedString::from(reason)),
                            )
                        }),
                )
                .when(can_unban, |row| {
                    if is_busy {
                        row.child(
                            div()
                                .id(SharedString::from(format!("member-unban-btn-{ix}")))
                                .px(px(spacing::SPACE_1))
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
                                SharedString::from(format!("member-unban-btn-{ix}")),
                                "[UNBAN]",
                            )
                            .px(px(spacing::SPACE_1))
                            .on_click(cx.listener(
                                move |this, _, _, _| {
                                    this.dispatch(CoreCommand::UnbanUser {
                                        room_id: rid.clone(),
                                        user_id: uid.clone(),
                                        reason: None,
                                    });
                                },
                            )),
                        )
                    }
                }),
        );
    }

    section.into_any_element()
}

/// Renders the floating Member Action Popover anchored near the clicked member row.
pub fn render_member_action_popover(
    shell: &RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    let popover = shell.member_action_popover.as_ref()?;
    let state = shell.state();
    let own_user_id = state.auth.user_id();
    let snapshot = state.room_members_for(&popover.room_id)?;

    let (raw_x, raw_y) = popover.anchor_pos;
    let viewport = window.viewport_size();
    let (x, y) = clamp_context_menu_position(
        raw_x - MEMBER_POPOVER_WIDTH + 16.0,
        raw_y + 10.0,
        MEMBER_POPOVER_WIDTH,
        MEMBER_POPOVER_HEIGHT,
        f32::from(viewport.width),
        f32::from(viewport.height),
    );

    let member = &popover.member;
    let is_self = own_user_id == Some(member.user_id.as_str());
    let is_invited = member.membership == RoomMemberMembership::Invited;
    let is_muted = !is_invited && snapshot.is_member_muted(member);
    let is_ignored = state.is_user_ignored(&member.user_id);
    let perms = MemberPopoverPermissions::compute(snapshot, own_user_id, member);
    let role_label = role_badge_label(member);
    let pl_label = format_member_popover_power_level(member.power_level);
    let target_mxid = member.user_id.clone();
    let mute_pl = snapshot.mute_power_level();
    let unmute_pl = snapshot.unmute_power_level();

    Some(
        div()
            .id("member-action-popover-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close_member_action_popover(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.close_member_action_popover(cx);
                }),
            )
            .child(
                div()
                    .id("member-action-popover-card")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(MEMBER_POPOVER_WIDTH))
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .p(px(spacing::SPACE_2))
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_2))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down(MouseButton::Right, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    // Popover Header: display_name, full MXID, role + PL
                    .child(
                        div()
                            .pb(px(spacing::SPACE_2))
                            .border_b_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .flex()
                            .flex_col()
                            .gap(px(spacing::SPACE_MICRO))
                            .child(
                                div()
                                    .truncate()
                                    .font_family(typography::FONT_UI_SANS)
                                    .text_size(px(typography::TEXT_SM))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                    .child(SharedString::from(member.display_name.clone())),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child(SharedString::from(member.user_id.clone())),
                            )
                            .child(
                                div()
                                    .pt(px(spacing::SPACE_MICRO))
                                    .flex()
                                    .items_center()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        div()
                                            .px(px(spacing::SPACE_1))
                                            .border_1()
                                            .border_color(mono_rgb(palette::BORDER_STRONG))
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_2XS))
                                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                            .child(role_label),
                                    )
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_2XS))
                                            .text_color(mono_rgb(palette::TEXT_MUTED))
                                            .child(SharedString::from(pl_label)),
                                    )
                                    .when(is_muted, |row| {
                                        row.child(semantic_badge("MUTED", SemanticHue::Warn))
                                    }),
                            ),
                    )
                    // Body: either two-step Kick/Ban/Revoke confirmation, bulk redact confirmation, self-demote, or action buttons
                    .when_some(popover.pending_moderation, |card, kind| {
                        let prompt = match kind {
                            ModerationActionKind::Kick if is_invited => {
                                format!("Revoke invite for {}?", member.display_name)
                            }
                            ModerationActionKind::Kick => {
                                format!("Kick {}?", member.display_name)
                            }
                            ModerationActionKind::Ban => {
                                format!("Ban {}?", member.display_name)
                            }
                        };
                        let confirm_label = match kind {
                            ModerationActionKind::Kick if is_invited => "CONFIRM REVOKE INVITE",
                            ModerationActionKind::Kick => "CONFIRM KICK",
                            ModerationActionKind::Ban => "CONFIRM BAN",
                        };
                        let show_remove_msgs = !is_invited && perms.can_remove_recent_messages;
                        let remove_msgs_checked = popover.also_remove_recent_messages;
                        card.child(
                            div()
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
                                .child(shell.member_moderation_reason_input.clone())
                                .when(show_remove_msgs, |box_el| {
                                    box_el.child(
                                        mono_toggle_button(
                                            "member-moderation-also-remove-msgs",
                                            if remove_msgs_checked {
                                                "[x] Also remove recent messages"
                                            } else {
                                                "[ ] Also remove recent messages"
                                            },
                                            remove_msgs_checked,
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(pop) = this.member_action_popover.as_mut() {
                                                pop.also_remove_recent_messages =
                                                    !pop.also_remove_recent_messages;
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
                                        .gap(px(spacing::SPACE_1))
                                        .child(
                                            mono_ghost_button(
                                                "member-moderation-cancel-btn",
                                                "CANCEL",
                                            )
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.cancel_member_moderation(cx);
                                                }),
                                            ),
                                        )
                                        .child(
                                            mono_cta_button(
                                                "member-moderation-confirm-btn",
                                                confirm_label,
                                                true,
                                            )
                                            .on_click(
                                                cx.listener(|this, _, window, cx| {
                                                    this.confirm_member_moderation(window, cx);
                                                }),
                                            ),
                                        ),
                                ),
                        )
                    })
                    .when(popover.pending_bulk_redact_confirm, |card| {
                        card.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .child(SharedString::from(format!(
                                            "Remove recent messages from {}?",
                                            member.display_name
                                        ))),
                                )
                                .child(shell.member_moderation_reason_input.clone())
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_end()
                                        .gap(px(spacing::SPACE_1))
                                        .child(
                                            mono_ghost_button(
                                                "member-bulk-redact-cancel-btn",
                                                "CANCEL",
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.cancel_member_moderation(cx);
                                            })),
                                        )
                                        .child(
                                            mono_cta_button(
                                                "member-bulk-redact-confirm-btn",
                                                "REMOVE MESSAGES",
                                                true,
                                            )
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.confirm_member_bulk_redact(window, cx);
                                            })),
                                        ),
                                ),
                        )
                    })
                    .when_some(popover.pending_self_demote_level, |card, target_pl| {
                        card.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .child(SharedString::from(format!(
                                            "Warning: Demoting yourself to PL {target_pl} may permanently remove your admin/mod permissions."
                                        ))),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_end()
                                        .gap(px(spacing::SPACE_1))
                                        .child(
                                            mono_ghost_button(
                                                "member-self-demote-cancel-btn",
                                                "CANCEL",
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.cancel_member_moderation(cx);
                                            })),
                                        )
                                        .child(
                                            mono_cta_button(
                                                "member-self-demote-confirm-btn",
                                                "CONFIRM DEMOTE",
                                                true,
                                            )
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.confirm_member_self_demote(window, cx);
                                            })),
                                        ),
                                ),
                        )
                    })
                    .when(
                        popover.pending_moderation.is_none()
                            && !popover.pending_bulk_redact_confirm
                            && popover.pending_self_demote_level.is_none(),
                        |card| {
                            let can_set_admin = perms.can_change_power_level
                                && member.power_level != 100
                                && snapshot
                                    .can_set_power_level(own_user_id, member, 100)
                                    .is_ok();
                            let can_set_mod = perms.can_change_power_level
                                && member.power_level != 50
                                && snapshot
                                    .can_set_power_level(own_user_id, member, 50)
                                    .is_ok();
                            let can_set_member = perms.can_change_power_level
                                && member.power_level != 0
                                && snapshot
                                    .can_set_power_level(own_user_id, member, 0)
                                    .is_ok();
                            let editing_custom = popover.editing_custom_pl;
                            let pl_error = popover.power_level_error.clone();

                            card.when_some(pl_error, |c, err| {
                                c.child(
                                    div()
                                        .p(px(spacing::SPACE_1))
                                        .bg(mono_rgb(palette::BG_BASE))
                                        .border_l_2()
                                        .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .child(SharedString::from(err)),
                                )
                            })
                            .when(perms.has_any() || !is_self, |c| {
                                c.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(spacing::SPACE_1))
                                        .when(perms.can_message, |actions| {
                                            let dm_user = target_mxid.clone();
                                            actions.child(
                                                render_popover_action_row(
                                                    "member-action-message-btn",
                                                    "[MESSAGE]",
                                                )
                                                .on_click(cx.listener(
                                                    move |this, _, _, cx| {
                                                        this.start_dm_with_member(
                                                            dm_user.clone(),
                                                            cx,
                                                        );
                                                    },
                                                )),
                                            )
                                        })
                                        .when(perms.can_change_power_level, |actions| {
                                            actions
                                                .when(can_set_admin, |a| {
                                                    a.child(
                                                        render_popover_action_row(
                                                            "member-action-set-admin-btn",
                                                            "[SET ADMIN (100)]",
                                                        )
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.set_popover_member_power_level(
                                                                    100, window, cx,
                                                                );
                                                            },
                                                        )),
                                                    )
                                                })
                                                .when(can_set_mod, |a| {
                                                    a.child(
                                                        render_popover_action_row(
                                                            "member-action-set-mod-btn",
                                                            "[SET MODERATOR (50)]",
                                                        )
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.set_popover_member_power_level(
                                                                    50, window, cx,
                                                                );
                                                            },
                                                        )),
                                                    )
                                                })
                                                .when(can_set_member, |a| {
                                                    a.child(
                                                        render_popover_action_row(
                                                            "member-action-set-member-btn",
                                                            "[SET MEMBER (0)]",
                                                        )
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.set_popover_member_power_level(
                                                                    0, window, cx,
                                                                );
                                                            },
                                                        )),
                                                    )
                                                })
                                                .when(!editing_custom, |a| {
                                                    a.child(
                                                        render_popover_action_row(
                                                            "member-action-custom-pl-btn",
                                                            "[SET CUSTOM PL...]",
                                                        )
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.begin_popover_custom_pl(
                                                                    window, cx,
                                                                );
                                                            },
                                                        )),
                                                    )
                                                })
                                                .when(editing_custom, |a| {
                                                    a.child(
                                                        div()
                                                            .flex()
                                                            .items_center()
                                                            .gap(px(spacing::SPACE_1))
                                                            .child(
                                                                div()
                                                                    .flex_1()
                                                                    .min_w_0()
                                                                    .child(
                                                                        shell
                                                                            .member_custom_pl_input
                                                                            .clone(),
                                                                    ),
                                                            )
                                                            .child(
                                                                mono_cta_button(
                                                                    "member-action-custom-pl-apply",
                                                                    "SET",
                                                                    true,
                                                                )
                                                                .on_click(cx.listener(
                                                                    |this, _, window, cx| {
                                                                        this.submit_popover_custom_pl(
                                                                            window, cx,
                                                                        );
                                                                    },
                                                                )),
                                                            ),
                                                    )
                                                })
                                        })
                                        .when(perms.can_mute, |actions| {
                                            actions.child(
                                                render_popover_action_row(
                                                    "member-action-mute-btn",
                                                    "[MUTE IN ROOM]",
                                                )
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.set_popover_member_power_level(
                                                            mute_pl, window, cx,
                                                        );
                                                    },
                                                )),
                                            )
                                        })
                                        .when(perms.can_unmute, |actions| {
                                            actions.child(
                                                render_popover_action_row(
                                                    "member-action-unmute-btn",
                                                    "[UNMUTE IN ROOM]",
                                                )
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.set_popover_member_power_level(
                                                            unmute_pl, window, cx,
                                                        );
                                                    },
                                                )),
                                            )
                                        })
                                        .when(perms.can_remove_recent_messages, |actions| {
                                            actions.child(
                                                render_popover_action_row(
                                                    "member-action-remove-recent-btn",
                                                    "[REMOVE RECENT MESSAGES]",
                                                )
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.request_member_bulk_redact(window, cx);
                                                })),
                                            )
                                        })
                                        .when(!is_self, |actions| {
                                            let ignore_user = target_mxid.clone();
                                            let label =
                                                if is_ignored { "[UNIGNORE]" } else { "[IGNORE]" };
                                            actions.child(
                                                render_popover_action_row(
                                                    "member-action-ignore-toggle-btn",
                                                    label,
                                                )
                                                .on_click(cx.listener(
                                                    move |this, _, _, cx| {
                                                        let cmd = if is_ignored {
                                                            CoreCommand::UnignoreUser {
                                                                user_id: ignore_user.clone(),
                                                            }
                                                        } else {
                                                            CoreCommand::IgnoreUser {
                                                                user_id: ignore_user.clone(),
                                                            }
                                                        };
                                                        this.dispatch(cmd);
                                                        this.close_member_action_popover(cx);
                                                    },
                                                )),
                                            )
                                        })
                                        .when(perms.can_revoke_invite, |actions| {
                                            actions.child(
                                                render_popover_action_row(
                                                    "member-action-revoke-invite-btn",
                                                    "[REVOKE INVITE]",
                                                )
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.request_member_moderation(
                                                        ModerationActionKind::Kick,
                                                        window,
                                                        cx,
                                                    );
                                                })),
                                            )
                                        })
                                        .when(perms.can_kick, |actions| {
                                            actions.child(
                                                render_popover_action_row(
                                                    "member-action-kick-btn",
                                                    "[KICK]",
                                                )
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.request_member_moderation(
                                                        ModerationActionKind::Kick,
                                                        window,
                                                        cx,
                                                    );
                                                })),
                                            )
                                        })
                                        .when(perms.can_ban, |actions| {
                                            actions.child(
                                                render_popover_action_row(
                                                    "member-action-ban-btn",
                                                    "[BAN]",
                                                )
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.request_member_moderation(
                                                        ModerationActionKind::Ban,
                                                        window,
                                                        cx,
                                                    );
                                                })),
                                            )
                                        }),
                                )
                            })
                            .when(!perms.has_any() && is_self, |c| {
                                let footer = if member.is_privileged_creator() {
                                    "Room creator (immutable)"
                                } else {
                                    "You"
                                };
                                c.child(
                                    div()
                                        .px(px(spacing::SPACE_1))
                                        .py(px(spacing::SPACE_MICRO))
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child(footer),
                                )
                            })
                        },
                    ),
            )
            .into_any_element(),
    )
}

fn render_popover_action_row(
    id: impl Into<SharedString>,
    label: &'static str,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id.into())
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
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_XS))
                .font_weight(FontWeight::BOLD)
                .child(label),
        )
}

/// Formats a member's power level for the compact right-hand row badge.
///
/// Matrix Room v12 maps `UserPowerLevel::Infinite` (room creators) to `i64::MAX`.
fn format_member_power_level_badge(power_level: i64) -> String {
    if power_level == i64::MAX {
        "CREATOR".to_owned()
    } else {
        power_level.to_string()
    }
}

/// Formats a member's power level for the member action popover header.
fn format_member_popover_power_level(power_level: i64) -> String {
    if power_level == i64::MAX {
        "CREATOR".to_owned()
    } else {
        format!("PL {power_level}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_member(
        user_id: &str,
        display_name: &str,
        membership: RoomMemberMembership,
        power_level: i64,
        role: RoomMemberRole,
    ) -> RoomMemberItem {
        RoomMemberItem {
            user_id: user_id.to_owned(),
            display_name: display_name.to_owned(),
            avatar_url: None,
            membership,
            power_level,
            role,
        }
    }

    #[test]
    fn group_room_members_partitions_buckets_and_preserves_order() {
        let members = vec![
            mk_member(
                "@admin1:m.org",
                "Admin One",
                RoomMemberMembership::Joined,
                100,
                RoomMemberRole::Admin,
            ),
            mk_member(
                "@admin2:m.org",
                "Admin Two",
                RoomMemberMembership::Joined,
                100,
                RoomMemberRole::Admin,
            ),
            mk_member(
                "@mod1:m.org",
                "Mod One",
                RoomMemberMembership::Joined,
                50,
                RoomMemberRole::Moderator,
            ),
            mk_member(
                "@user1:m.org",
                "User One",
                RoomMemberMembership::Joined,
                0,
                RoomMemberRole::Member,
            ),
            mk_member(
                "@user2:m.org",
                "User Two",
                RoomMemberMembership::Joined,
                0,
                RoomMemberRole::Member,
            ),
            mk_member(
                "@inv1:m.org",
                "Inv One",
                RoomMemberMembership::Invited,
                0,
                RoomMemberRole::Member,
            ),
            mk_member(
                "@inv2:m.org",
                "Inv Admin",
                RoomMemberMembership::Invited,
                100,
                RoomMemberRole::Admin,
            ),
        ];

        let grouped = group_room_members(&members);
        assert_eq!(grouped.joined_count(), 5);
        assert_eq!(
            grouped
                .admins
                .iter()
                .map(|m| m.user_id.as_str())
                .collect::<Vec<_>>(),
            vec!["@admin1:m.org", "@admin2:m.org"]
        );
        assert_eq!(
            grouped
                .moderators
                .iter()
                .map(|m| m.user_id.as_str())
                .collect::<Vec<_>>(),
            vec!["@mod1:m.org"]
        );
        assert_eq!(
            grouped
                .members
                .iter()
                .map(|m| m.user_id.as_str())
                .collect::<Vec<_>>(),
            vec!["@user1:m.org", "@user2:m.org"]
        );
        assert_eq!(
            grouped
                .invited
                .iter()
                .map(|m| m.user_id.as_str())
                .collect::<Vec<_>>(),
            vec!["@inv1:m.org", "@inv2:m.org"]
        );
    }

    #[test]
    fn member_popover_permissions_respect_self_and_snapshot_power_levels() {
        let self_mod = mk_member(
            "@me:m.org",
            "Me",
            RoomMemberMembership::Joined,
            50,
            RoomMemberRole::Moderator,
        );
        let peer_member = mk_member(
            "@bob:m.org",
            "Bob",
            RoomMemberMembership::Joined,
            0,
            RoomMemberRole::Member,
        );
        let peer_admin = mk_member(
            "@admin:m.org",
            "Admin",
            RoomMemberMembership::Joined,
            100,
            RoomMemberRole::Admin,
        );

        let snap = RoomMembersSnapshot {
            members: vec![self_mod.clone(), peer_member.clone(), peer_admin.clone()],
            local_power_level: 50,
            invite_level: 50,
            kick_level: 50,
            ban_level: 75,
            ..Default::default()
        };

        // Self: no message, kick, or ban
        let self_perms = MemberPopoverPermissions::compute(&snap, Some("@me:m.org"), &self_mod);
        assert!(!self_perms.can_message);
        assert!(!self_perms.can_kick);
        assert!(!self_perms.can_ban);
        assert!(!self_perms.has_any());

        // Lower-PL peer: can message and kick, cannot ban (ban_level = 75 > 50)
        let bob_perms = MemberPopoverPermissions::compute(&snap, Some("@me:m.org"), &peer_member);
        assert!(bob_perms.can_message);
        assert!(bob_perms.can_kick);
        assert!(!bob_perms.can_ban);
        assert!(bob_perms.has_any());

        // Higher-PL peer: can message only
        let admin_perms = MemberPopoverPermissions::compute(&snap, Some("@me:m.org"), &peer_admin);
        assert!(admin_perms.can_message);
        assert!(!admin_perms.can_kick);
        assert!(!admin_perms.can_ban);
        assert!(admin_perms.has_any());
    }

    #[test]
    fn member_action_popover_two_step_kick_ban_transitions_and_reason_trimming() {
        let target = mk_member(
            "@bob:m.org",
            "Bob",
            RoomMemberMembership::Joined,
            0,
            RoomMemberRole::Member,
        );
        assert!(
            MemberActionPopoverState::open("  ".to_owned(), target.clone(), 10.0, 20.0).is_none()
        );

        let mut popover =
            MemberActionPopoverState::open("!room:m.org".to_owned(), target, 100.0, 200.0)
                .expect("valid popover");
        assert_eq!(popover.pending_moderation, None);
        assert_eq!(popover.build_moderation_command("spam"), None);

        popover.request_moderation(ModerationActionKind::Kick);
        assert_eq!(popover.pending_moderation, Some(ModerationActionKind::Kick));
        assert_eq!(
            popover.build_moderation_command("   "),
            Some(CoreCommand::KickUser {
                room_id: "!room:m.org".to_owned(),
                user_id: "@bob:m.org".to_owned(),
                reason: None,
            })
        );

        popover.cancel_moderation();
        assert_eq!(popover.pending_moderation, None);

        popover.request_moderation(ModerationActionKind::Ban);
        assert_eq!(
            popover.build_moderation_command("  spamming links  "),
            Some(CoreCommand::BanUser {
                room_id: "!room:m.org".to_owned(),
                user_id: "@bob:m.org".to_owned(),
                reason: Some("spamming links".to_owned()),
            })
        );
    }

    #[test]
    fn room_v12_creator_infinite_power_level_formats_as_creator() {
        assert_eq!(format_member_power_level_badge(i64::MAX), "CREATOR");
        assert_eq!(format_member_popover_power_level(i64::MAX), "CREATOR");
        assert!(!format_member_power_level_badge(i64::MAX).contains("9223372036854775807"));
        assert!(!format_member_popover_power_level(i64::MAX).contains("9223372036854775807"));

        for pl in [100_i64, 50, 0, -1] {
            assert_eq!(format_member_power_level_badge(pl), pl.to_string());
            assert_eq!(format_member_popover_power_level(pl), format!("PL {pl}"));
        }
    }

    #[test]
    fn member_popover_power_level_edits_guard_self_demotion_and_room_v12_creators() {
        let admin = mk_member(
            "@admin:m.org",
            "Admin",
            RoomMemberMembership::Joined,
            100,
            RoomMemberRole::Admin,
        );
        let creator = mk_member(
            "@creator:m.org",
            "Creator",
            RoomMemberMembership::Joined,
            ratrix_core::PRIVILEGED_CREATOR_POWER_LEVEL,
            RoomMemberRole::Admin,
        );
        let bob = mk_member(
            "@bob:m.org",
            "Bob",
            RoomMemberMembership::Joined,
            0,
            RoomMemberRole::Member,
        );
        let snap = RoomMembersSnapshot {
            members: vec![creator.clone(), admin.clone(), bob.clone()],
            local_power_level: 100,
            power_levels_event_level: 100,
            ..Default::default()
        };

        // Creator is completely immutable from Admin's perspective
        let creator_perms =
            MemberPopoverPermissions::compute(&snap, Some("@admin:m.org"), &creator);
        assert!(!creator_perms.can_change_power_level);
        assert!(!creator_perms.can_kick);
        assert!(!creator_perms.can_ban);

        // Promoting Bob emits SetUserPowerLevel immediately
        let mut bob_pop =
            MemberActionPopoverState::open("!r:m.org".to_owned(), bob, 0.0, 0.0).unwrap();
        let cmd = bob_pop
            .prepare_set_power_level(&snap, Some("@admin:m.org"), 50)
            .unwrap()
            .unwrap();
        assert_eq!(
            cmd,
            CoreCommand::SetUserPowerLevel {
                room_id: "!r:m.org".to_owned(),
                user_id: "@bob:m.org".to_owned(),
                power_level: 50,
                cascade_child_room_ids: Vec::new(),
            }
        );

        // Self-demotion stages confirmation before emitting command
        let mut self_pop =
            MemberActionPopoverState::open("!r:m.org".to_owned(), admin, 0.0, 0.0).unwrap();
        assert!(self_pop
            .prepare_set_power_level(&snap, Some("@admin:m.org"), 50)
            .unwrap()
            .is_none());
        assert_eq!(self_pop.pending_self_demote_level, Some(50));
        assert_eq!(
            self_pop.confirm_self_demote_command(),
            Some(CoreCommand::SetUserPowerLevel {
                room_id: "!r:m.org".to_owned(),
                user_id: "@admin:m.org".to_owned(),
                power_level: 50,
                cascade_child_room_ids: Vec::new(),
            })
        );
    }

    #[test]
    fn member_popover_supports_mute_unmute_revoke_invite_and_bulk_redact_with_kick_ban() {
        let bob = mk_member(
            "@bob:m.org",
            "Bob",
            RoomMemberMembership::Joined,
            0,
            RoomMemberRole::Member,
        );
        let muted = mk_member(
            "@muted:m.org",
            "Muted",
            RoomMemberMembership::Joined,
            -1,
            RoomMemberRole::Member,
        );
        let invited = mk_member(
            "@inv:m.org",
            "Invited",
            RoomMemberMembership::Invited,
            0,
            RoomMemberRole::Member,
        );
        let snap = RoomMembersSnapshot {
            members: vec![bob.clone(), muted.clone(), invited.clone()],
            local_power_level: 100,
            kick_level: 50,
            ban_level: 50,
            redact_level: 50,
            events_default: 0,
            users_default: 0,
            power_levels_event_level: 100,
            ..Default::default()
        };

        let bob_perms = MemberPopoverPermissions::compute(&snap, Some("@admin:m.org"), &bob);
        assert!(bob_perms.can_mute);
        assert!(!bob_perms.can_unmute);
        assert!(bob_perms.can_remove_recent_messages);
        assert!(bob_perms.can_kick);
        assert!(!bob_perms.can_revoke_invite);

        let muted_perms = MemberPopoverPermissions::compute(&snap, Some("@admin:m.org"), &muted);
        assert!(!muted_perms.can_mute);
        assert!(muted_perms.can_unmute);

        let inv_perms = MemberPopoverPermissions::compute(&snap, Some("@admin:m.org"), &invited);
        assert!(inv_perms.can_revoke_invite);
        assert!(!inv_perms.can_kick);
        assert!(!inv_perms.can_mute);
        assert!(!inv_perms.can_remove_recent_messages);

        // Ban + "Also remove recent messages" emits both BanUser and RedactUserRecentMessages
        let mut pop = MemberActionPopoverState::open("!r:m.org".to_owned(), bob, 0.0, 0.0).unwrap();
        pop.request_moderation(ModerationActionKind::Ban);
        pop.also_remove_recent_messages = true;
        let cmds = pop.build_moderation_commands("spam");
        assert_eq!(
            cmds,
            vec![
                CoreCommand::BanUser {
                    room_id: "!r:m.org".to_owned(),
                    user_id: "@bob:m.org".to_owned(),
                    reason: Some("spam".to_owned()),
                },
                CoreCommand::RedactUserRecentMessages {
                    room_id: "!r:m.org".to_owned(),
                    user_id: "@bob:m.org".to_owned(),
                    limit: None,
                    reason: Some("spam".to_owned()),
                },
            ]
        );

        // Standalone bulk redact confirmation
        pop.request_bulk_redact();
        assert_eq!(
            pop.build_bulk_redact_command("cleanup"),
            Some(CoreCommand::RedactUserRecentMessages {
                room_id: "!r:m.org".to_owned(),
                user_id: "@bob:m.org".to_owned(),
                limit: None,
                reason: Some("cleanup".to_owned()),
            })
        );
    }

    #[test]
    fn knock_action_permissions_gate_approve_deny_and_ban() {
        let requester = KnockedMemberItem {
            user_id: "@newbie:m.org".to_owned(),
            display_name: "Newbie".to_owned(),
            avatar_url: None,
            reason: Some("Would love to join".to_owned()),
            power_level: 0,
        };
        let inviter_only = RoomMembersSnapshot {
            knocked_members: vec![requester.clone()],
            local_power_level: 10,
            invite_level: 0,
            kick_level: 50,
            ban_level: 50,
            ..Default::default()
        };
        let p1 = KnockActionPermissions::compute(&inviter_only, Some("@helper:m.org"), &requester);
        assert!(p1.can_approve);
        assert!(!p1.can_deny);
        assert!(!p1.can_ban);

        let full_mod = RoomMembersSnapshot {
            knocked_members: vec![requester.clone()],
            local_power_level: 50,
            invite_level: 0,
            kick_level: 50,
            ban_level: 50,
            ..Default::default()
        };
        let p2 = KnockActionPermissions::compute(&full_mod, Some("@mod:m.org"), &requester);
        assert!(p2.can_approve);
        assert!(p2.can_deny);
        assert!(p2.can_ban);
    }

    #[test]
    fn banned_members_permission_gating_and_grouping_with_active_members() {
        use ratrix_core::BannedMemberItem;

        let banned_user = BannedMemberItem {
            user_id: "@spammer:m.org".to_owned(),
            display_name: "Spammer".to_owned(),
            avatar_url: None,
            reason: Some("Repeated spam".to_owned()),
            power_level: 0,
        };
        let joined_member = RoomMemberItem {
            user_id: "@alice:m.org".to_owned(),
            display_name: "Alice".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: 50,
            role: RoomMemberRole::Moderator,
        };

        let mod_snap = RoomMembersSnapshot {
            members: vec![joined_member.clone()],
            banned_members: vec![banned_user.clone()],
            local_power_level: 50,
            ban_level: 50,
            kick_level: 50,
            ..Default::default()
        };
        let grouped = group_room_members(&mod_snap.members);
        assert_eq!(grouped.moderators.len(), 1);
        assert_eq!(mod_snap.banned_members.len(), 1);
        assert!(mod_snap.can_unban(Some("@alice:m.org"), &banned_user));

        let regular_snap = RoomMembersSnapshot {
            members: vec![joined_member],
            banned_members: vec![banned_user.clone()],
            local_power_level: 0,
            ban_level: 50,
            kick_level: 50,
            ..Default::default()
        };
        assert!(!regular_snap.can_unban(Some("@regular:m.org"), &banned_user));
    }
}
