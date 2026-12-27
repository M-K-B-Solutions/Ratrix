//! Compact sharp monochrome User Profile Card modal (`SPEC.md` §5.3).
//!
//! Opens when clicking any user's avatar or display name in the timeline, thread drawer,
//! DM header, or bottom-left local user bar.

use gpui::{
    div, prelude::*, px, AnyElement, ClipboardItem, Context, FontWeight, MouseButton, SharedString,
};
use ratrix_core::{
    is_privileged_creator_power_level, mxid_localpart, AppState, CoreCommand, E2eeBannerState,
    RoomMemberMembership, RoomMemberRole,
};
use ratrix_theme::{palette, spacing, typography, SemanticHue};

use crate::{
    layouts::shared::{render_avatar_or_monogram, resolve_sender_avatar_url},
    shell::RatrixShell,
    style::{
        modal_scrim_bg, mono_cta_button, mono_framed_action_button, mono_ghost_button,
        mono_hairline_h, mono_modal_header, mono_rgb, mono_section_overline, mono_toggle_button,
        semantic_badge,
    },
    timeline_state::derive_monogram_initials,
};

/// Pending two-step destructive moderation confirmation inside the User Profile modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserProfilePendingAction {
    KickOrRevoke {
        is_invited: bool,
        also_remove_recent_messages: bool,
    },
    Ban {
        also_remove_recent_messages: bool,
    },
    BulkRedact,
}

/// Resolved target metadata displayed inside the monochrome User Profile card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserProfileTarget {
    pub user_id: String,
    pub display_name: String,
    pub room_id: Option<String>,
    pub room_role: String,
    pub is_self: bool,
    pub is_room_encrypted: bool,
    pub verification_status_tag: String,
    pub verification_detail: String,
    pub mxid_copied: bool,
    pub pending_action: Option<UserProfilePendingAction>,
}

impl UserProfileTarget {
    /// Builds an honest, state-backed [`UserProfileTarget`] from current [`AppState`] context.
    pub fn from_state(
        state: &AppState,
        user_id: String,
        preferred_display_name: Option<String>,
    ) -> Self {
        let own_user_id = state.auth.user_id();
        let is_self = own_user_id == Some(user_id.as_str());

        let localpart = mxid_localpart(&user_id);
        let state_known = state.known_display_name_for_sender(&state.active_room_id, &user_id);
        let preferred_clean = preferred_display_name
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty());
        let resolved_name = match (preferred_clean, state_known) {
            (Some(pref), Some(known)) if pref == localpart && known != localpart => known,
            (Some(pref), _) => pref,
            (None, Some(known)) => known,
            (None, None) => localpart.to_owned(),
        };

        let active_room = state.active_room();
        let active_room_id = active_room.map(|r| r.id.clone());
        let is_room_encrypted = active_room.is_some_and(|r| r.is_encrypted);
        let is_direct_peer = active_room
            .is_some_and(|r| r.is_direct && r.dm_peer_mxid.as_deref() == Some(user_id.as_str()));

        let member_in_room = active_room_id.as_deref().and_then(|rid| {
            state
                .room_members_for(rid)
                .and_then(|snap| snap.members.iter().find(|m| m.user_id == user_id))
        });

        let room_role = if let Some(member) = member_in_room {
            if is_privileged_creator_power_level(member.power_level) {
                if is_self {
                    "Creator · You".to_owned()
                } else {
                    "Room Creator (Immutable)".to_owned()
                }
            } else if member.membership == RoomMemberMembership::Invited {
                "Invited Member".to_owned()
            } else {
                let role_name = match member.role {
                    RoomMemberRole::Admin => "Admin",
                    RoomMemberRole::Moderator => "Moderator",
                    RoomMemberRole::Member => "Member",
                };
                if is_self {
                    format!("{role_name} (PL {}) · You", member.power_level)
                } else {
                    format!("{role_name} (PL {})", member.power_level)
                }
            }
        } else if is_self {
            "Local Session · You".to_owned()
        } else if is_direct_peer {
            "Direct Message Peer".to_owned()
        } else if active_room.is_some() {
            "Room Member".to_owned()
        } else {
            "Matrix User".to_owned()
        };

        let (verification_status_tag, verification_detail) = if is_self {
            let cross_ready = state.auth.session().is_some_and(|s| s.cross_signing_ready);
            match (state.e2ee, cross_ready) {
                (E2eeBannerState::Verified, true) => (
                    "VERIFIED".to_owned(),
                    "This device is cross-signed and trusted by your account identity.".to_owned(),
                ),
                (E2eeBannerState::Unverified, _) | (_, false) => (
                    "UNVERIFIED".to_owned(),
                    "Verify this session or restore your Recovery Key to complete cross-signing."
                        .to_owned(),
                ),
                (E2eeBannerState::Unencrypted, _) => (
                    "ROOM UNENCRYPTED".to_owned(),
                    "Current room is unencrypted; session cross-signing is available via verification."
                        .to_owned(),
                ),
                (E2eeBannerState::Offline, _) => (
                    "OFFLINE".to_owned(),
                    "Connect to homeserver to check cross-signing verification status.".to_owned(),
                ),
            }
        } else if is_room_encrypted {
            (
                "E2EE ACTIVE".to_owned(),
                "Messages in this room are end-to-end encrypted. Start SAS verification to confirm identity."
                    .to_owned(),
            )
        } else {
            (
                "UNENCRYPTED ROOM".to_owned(),
                "This room is not end-to-end encrypted. You can still verify this user's Matrix identity."
                    .to_owned(),
            )
        };

        Self {
            user_id,
            display_name: resolved_name,
            room_id: active_room_id,
            room_role,
            is_self,
            is_room_encrypted,
            verification_status_tag,
            verification_detail,
            mxid_copied: false,
            pending_action: None,
        }
    }

    /// Builds confirmed destructive moderation commands for the active `pending_action`.
    pub fn take_confirmed_moderation_commands(&mut self) -> Vec<CoreCommand> {
        let Some(action) = self.pending_action.take() else {
            return Vec::new();
        };
        let Some(room_id) = self.room_id.clone() else {
            return Vec::new();
        };
        match action {
            UserProfilePendingAction::KickOrRevoke {
                is_invited,
                also_remove_recent_messages,
            } => {
                let mut cmds = vec![CoreCommand::KickUser {
                    room_id: room_id.clone(),
                    user_id: self.user_id.clone(),
                    reason: None,
                }];
                if also_remove_recent_messages && !is_invited {
                    cmds.push(CoreCommand::RedactUserRecentMessages {
                        room_id,
                        user_id: self.user_id.clone(),
                        limit: None,
                        reason: None,
                    });
                }
                cmds
            }
            UserProfilePendingAction::Ban {
                also_remove_recent_messages,
            } => {
                let mut cmds = vec![CoreCommand::BanUser {
                    room_id: room_id.clone(),
                    user_id: self.user_id.clone(),
                    reason: None,
                }];
                if also_remove_recent_messages {
                    cmds.push(CoreCommand::RedactUserRecentMessages {
                        room_id,
                        user_id: self.user_id.clone(),
                        limit: None,
                        reason: None,
                    });
                }
                cmds
            }
            UserProfilePendingAction::BulkRedact => vec![CoreCommand::RedactUserRecentMessages {
                room_id,
                user_id: self.user_id.clone(),
                limit: None,
                reason: None,
            }],
        }
    }
}

/// Permission-gated moderation capabilities for a `UserProfileTarget` inside the current room.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UserProfileModerationPermissions {
    pub is_invited: bool,
    pub is_muted: bool,
    pub is_banned: bool,
    pub is_ignored: bool,
    pub can_set_admin: bool,
    pub can_set_mod: bool,
    pub can_set_member: bool,
    pub can_mute: bool,
    pub can_unmute: bool,
    pub can_remove_recent_messages: bool,
    pub can_kick: bool,
    pub can_revoke_invite: bool,
    pub can_ban: bool,
    pub can_unban: bool,
    pub can_toggle_ignore: bool,
    pub mute_pl: i64,
    pub unmute_pl: i64,
}

impl UserProfileModerationPermissions {
    pub fn compute(state: &AppState, profile: &UserProfileTarget) -> Self {
        let own_uid = state.auth.user_id();
        let is_self = profile.is_self;
        let is_ignored = state.is_user_ignored(&profile.user_id);
        let mut out = Self {
            is_ignored,
            can_toggle_ignore: !is_self && own_uid.is_some(),
            ..Self::default()
        };

        let Some(room_id) = profile.room_id.as_deref() else {
            return out;
        };
        let Some(snap) = state.room_members_for(room_id) else {
            return out;
        };
        out.mute_pl = snap.mute_power_level();
        out.unmute_pl = snap.unmute_power_level();

        if let Some(member) = snap.members.iter().find(|m| m.user_id == profile.user_id) {
            let is_invited = member.membership == RoomMemberMembership::Invited;
            out.is_invited = is_invited;
            out.is_muted = !is_invited && snap.is_member_muted(member);
            if !is_invited {
                let can_pl = snap.can_change_power_level(own_uid, member) && !is_self;
                out.can_set_admin = can_pl
                    && member.power_level != 100
                    && snap.can_set_power_level(own_uid, member, 100).is_ok();
                out.can_set_mod = can_pl
                    && member.power_level != 50
                    && snap.can_set_power_level(own_uid, member, 50).is_ok();
                out.can_set_member = can_pl
                    && member.power_level != 0
                    && snap.can_set_power_level(own_uid, member, 0).is_ok();
                out.can_mute = snap.can_mute_member(own_uid, member);
                out.can_unmute = snap.can_unmute_member(own_uid, member);
                out.can_remove_recent_messages = !is_self && snap.can_redact_others();
            }
            out.can_kick = !is_invited && snap.can_kick(own_uid, member);
            out.can_revoke_invite = snap.can_revoke_invite(own_uid, member);
            out.can_ban = snap.can_ban(own_uid, member);
        } else if let Some(banned) = snap
            .banned_members
            .iter()
            .find(|b| b.user_id == profile.user_id)
        {
            out.is_banned = true;
            out.can_unban = snap.can_unban(own_uid, banned);
        }
        out
    }

    pub const fn has_any_room_moderation(self) -> bool {
        self.can_set_admin
            || self.can_set_mod
            || self.can_set_member
            || self.can_mute
            || self.can_unmute
            || self.can_remove_recent_messages
            || self.can_kick
            || self.can_revoke_invite
            || self.can_ban
            || self.can_unban
            || self.can_toggle_ignore
    }
}

/// Renders the sharp monochrome User Profile Card overlay.
pub fn render_user_profile_modal(
    shell: &mut RatrixShell,
    profile: &UserProfileTarget,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let initials = derive_monogram_initials(&profile.display_name);
    let mxid_for_copy = profile.user_id.clone();
    let user_for_verify = profile.user_id.clone();
    let copy_label = if profile.mxid_copied {
        "Copied"
    } else {
        "Copy MXID"
    };
    let room_enc_label = if profile.is_room_encrypted {
        "End-to-End Encrypted"
    } else {
        "Unencrypted Room"
    };
    let can_verify = shell.state().auth.user_id().is_some();
    let mod_perms = UserProfileModerationPermissions::compute(shell.state(), profile);
    let room_id_opt = profile.room_id.clone();
    let uid_for_actions = profile.user_id.clone();
    let display_name_for_prompt = profile.display_name.clone();
    let pending_action = profile.pending_action;
    let resolved_avatar_url = resolve_sender_avatar_url(
        shell.state(),
        profile.room_id.as_deref().unwrap_or(""),
        &profile.user_id,
    )
    .map(str::to_owned);
    let avatar_el = render_avatar_or_monogram(
        shell,
        SharedString::from(format!("user-profile-avatar-{}", profile.user_id)),
        resolved_avatar_url.as_deref(),
        &initials,
        48.0,
    );

    div()
        .id("user-profile-modal-backdrop")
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
                this.close_user_profile(window, cx);
            }),
        )
        .child(
            div()
                .id("user-profile-modal-card")
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .w(px(420.0))
                .max_h_full()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .flex_col()
                .child(mono_modal_header(
                    "User Profile",
                    "user-profile-close-esc",
                    cx.listener(|this, _, window, cx| {
                        this.close_user_profile(window, cx);
                    }),
                ))
                // Identity hero row
                .child(
                    div()
                        .p(px(spacing::SPACE_4))
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_3))
                        .child(avatar_el)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_MICRO))
                                .child(
                                    div()
                                        .truncate()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_LG))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .child(SharedString::from(profile.display_name.clone())),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(spacing::SPACE_1))
                                        .child(
                                            div()
                                                .font_family(typography::FONT_TABULAR_MONO)
                                                .text_size(px(typography::TEXT_2XS))
                                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                                .child(SharedString::from(
                                                    profile.room_role.clone(),
                                                )),
                                        )
                                        .when(mod_perms.is_muted, |row| {
                                            row.child(semantic_badge("MUTED", SemanticHue::Warn))
                                        }),
                                ),
                        ),
                )
                .child(mono_hairline_h())
                // Matrix ID row + Copy MXID button
                .child(
                    div()
                        .px(px(spacing::SPACE_4))
                        .py(px(spacing::SPACE_3))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_1))
                        .child(mono_section_overline("Matrix ID"))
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
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                        .child(SharedString::from(profile.user_id.clone())),
                                )
                                .child(
                                    mono_ghost_button("user-profile-copy-mxid", copy_label)
                                        .flex_shrink_0()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                mxid_for_copy.clone(),
                                            ));
                                            if let Some(ref mut target) = this.user_profile_target {
                                                target.mxid_copied = true;
                                            }
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
                .child(mono_hairline_h())
                // Room Role & Encryption Verification Status
                .child(
                    div()
                        .px(px(spacing::SPACE_4))
                        .py(px(spacing::SPACE_3))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(spacing::SPACE_2))
                                .child(mono_section_overline("Encryption & Verification"))
                                .child(
                                    div()
                                        .px(px(spacing::SPACE_1))
                                        .bg(mono_rgb(palette::BG_BASE))
                                        .border_1()
                                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                        .child(SharedString::from(
                                            profile.verification_status_tag.clone(),
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(SharedString::from(format!(
                                    "Role: {} · {room_enc_label}",
                                    profile.room_role
                                ))),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_UI_SANS)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child(SharedString::from(profile.verification_detail.clone())),
                        ),
                )
                .child(mono_hairline_h())
                // Room Moderation & Safety Controls (unified permission-gated actions)
                .when(mod_perms.has_any_room_moderation(), |card| {
                    let rid_admin = room_id_opt.clone();
                    let rid_mod = room_id_opt.clone();
                    let rid_member = room_id_opt.clone();
                    let rid_mute = room_id_opt.clone();
                    let rid_unmute = room_id_opt.clone();
                    let rid_unban = room_id_opt.clone();
                    let uid_admin = uid_for_actions.clone();
                    let uid_mod = uid_for_actions.clone();
                    let uid_member = uid_for_actions.clone();
                    let uid_mute = uid_for_actions.clone();
                    let uid_unmute = uid_for_actions.clone();
                    let uid_unban = uid_for_actions.clone();
                    let uid_ignore = uid_for_actions.clone();
                    let mute_pl = mod_perms.mute_pl;
                    let unmute_pl = mod_perms.unmute_pl;
                    let is_ignored = mod_perms.is_ignored;
                    let can_redact = mod_perms.can_remove_recent_messages;
                    let is_invited = mod_perms.is_invited;

                    card.child(
                        div()
                            .px(px(spacing::SPACE_4))
                            .py(px(spacing::SPACE_3))
                            .flex()
                            .flex_col()
                            .gap(px(spacing::SPACE_2))
                            .child(mono_section_overline("Moderation & Safety"))
                            .when_some(pending_action, |sec, pending| {
                                let (prompt, confirm_label, show_remove_toggle, remove_checked) =
                                    match pending {
                                        UserProfilePendingAction::KickOrRevoke {
                                            is_invited: true,
                                            ..
                                        } => (
                                            format!(
                                                "Revoke pending invite for {display_name_for_prompt}?"
                                            ),
                                            "[CONFIRM REVOKE INVITE]",
                                            false,
                                            false,
                                        ),
                                        UserProfilePendingAction::KickOrRevoke {
                                            is_invited: false,
                                            also_remove_recent_messages,
                                        } => (
                                            format!("Kick {display_name_for_prompt} from this room?"),
                                            "[CONFIRM KICK]",
                                            can_redact,
                                            also_remove_recent_messages,
                                        ),
                                        UserProfilePendingAction::Ban {
                                            also_remove_recent_messages,
                                        } => (
                                            format!("Ban {display_name_for_prompt} from this room?"),
                                            "[CONFIRM BAN]",
                                            !is_invited && can_redact,
                                            also_remove_recent_messages,
                                        ),
                                        UserProfilePendingAction::BulkRedact => (
                                            format!(
                                                "Remove recent messages sent by {display_name_for_prompt}?"
                                            ),
                                            "[CONFIRM REMOVE]",
                                            false,
                                            false,
                                        ),
                                    };
                                sec.child(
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
                                                .child(SharedString::from(prompt)),
                                        )
                                        .when(show_remove_toggle, |box_el| {
                                            box_el.child(
                                                mono_toggle_button(
                                                    "user-profile-also-remove-msgs",
                                                    if remove_checked {
                                                        "[x] Also remove recent messages"
                                                    } else {
                                                        "[ ] Also remove recent messages"
                                                    },
                                                    remove_checked,
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if let Some(ref mut t) =
                                                        this.user_profile_target
                                                    {
                                                        match t.pending_action.as_mut() {
                                                            Some(
                                                                UserProfilePendingAction::KickOrRevoke {
                                                                    also_remove_recent_messages,
                                                                    ..
                                                                },
                                                            )
                                                            | Some(UserProfilePendingAction::Ban {
                                                                also_remove_recent_messages,
                                                            }) => {
                                                                *also_remove_recent_messages =
                                                                    !*also_remove_recent_messages;
                                                            }
                                                            _ => {}
                                                        }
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
                                                        "user-profile-mod-cancel",
                                                        "[CANCEL]",
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        if let Some(ref mut t) =
                                                            this.user_profile_target
                                                        {
                                                            t.pending_action = None;
                                                            cx.notify();
                                                        }
                                                    })),
                                                )
                                                .child(
                                                    mono_cta_button(
                                                        "user-profile-mod-confirm",
                                                        confirm_label,
                                                        true,
                                                    )
                                                    .on_click(cx.listener(
                                                        |this, _, window, cx| {
                                                            let cmds = this
                                                                .user_profile_target
                                                                .as_mut()
                                                                .map(|t| {
                                                                    t.take_confirmed_moderation_commands()
                                                                })
                                                                .unwrap_or_default();
                                                            for cmd in cmds {
                                                                this.dispatch(cmd);
                                                            }
                                                            this.close_user_profile(window, cx);
                                                        },
                                                    )),
                                                ),
                                        ),
                                )
                            })
                            .when(pending_action.is_none(), |sec| {
                                sec.child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(spacing::SPACE_1))
                                        .when(mod_perms.can_set_admin, |row| {
                                            row.child(
                                                mono_framed_action_button(
                                                    "user-profile-set-admin",
                                                    "[ADMIN]",
                                                )
                                                .on_click(cx.listener(move |this, _, _, _| {
                                                    if let Some(ref rid) = rid_admin {
                                                        this.dispatch(
                                                            CoreCommand::SetUserPowerLevel {
                                                                room_id: rid.clone(),
                                                                user_id: uid_admin.clone(),
                                                                power_level: 100,
                                                                cascade_child_room_ids: Vec::new(),
                                                            },
                                                        );
                                                    }
                                                })),
                                            )
                                        })
                                        .when(mod_perms.can_set_mod, |row| {
                                            row.child(
                                                mono_framed_action_button(
                                                    "user-profile-set-mod",
                                                    "[MOD]",
                                                )
                                                .on_click(cx.listener(move |this, _, _, _| {
                                                    if let Some(ref rid) = rid_mod {
                                                        this.dispatch(
                                                            CoreCommand::SetUserPowerLevel {
                                                                room_id: rid.clone(),
                                                                user_id: uid_mod.clone(),
                                                                power_level: 50,
                                                                cascade_child_room_ids: Vec::new(),
                                                            },
                                                        );
                                                    }
                                                })),
                                            )
                                        })
                                        .when(mod_perms.can_set_member, |row| {
                                            row.child(
                                                mono_ghost_button(
                                                    "user-profile-set-member",
                                                    "[MEMBER]",
                                                )
                                                .on_click(cx.listener(move |this, _, _, _| {
                                                    if let Some(ref rid) = rid_member {
                                                        this.dispatch(
                                                            CoreCommand::SetUserPowerLevel {
                                                                room_id: rid.clone(),
                                                                user_id: uid_member.clone(),
                                                                power_level: 0,
                                                                cascade_child_room_ids: Vec::new(),
                                                            },
                                                        );
                                                    }
                                                })),
                                            )
                                        })
                                        .when(mod_perms.can_mute, |row| {
                                            row.child(
                                                mono_ghost_button(
                                                    "user-profile-mute-btn",
                                                    "[MUTE IN ROOM]",
                                                )
                                                .on_click(cx.listener(move |this, _, _, _| {
                                                    if let Some(ref rid) = rid_mute {
                                                        this.dispatch(
                                                            CoreCommand::SetUserPowerLevel {
                                                                room_id: rid.clone(),
                                                                user_id: uid_mute.clone(),
                                                                power_level: mute_pl,
                                                                cascade_child_room_ids: Vec::new(),
                                                            },
                                                        );
                                                    }
                                                })),
                                            )
                                        })
                                        .when(mod_perms.can_unmute, |row| {
                                            row.child(
                                                mono_framed_action_button(
                                                    "user-profile-unmute-btn",
                                                    "[UNMUTE IN ROOM]",
                                                )
                                                .on_click(cx.listener(move |this, _, _, _| {
                                                    if let Some(ref rid) = rid_unmute {
                                                        this.dispatch(
                                                            CoreCommand::SetUserPowerLevel {
                                                                room_id: rid.clone(),
                                                                user_id: uid_unmute.clone(),
                                                                power_level: unmute_pl,
                                                                cascade_child_room_ids: Vec::new(),
                                                            },
                                                        );
                                                    }
                                                })),
                                            )
                                        })
                                        .when(mod_perms.can_remove_recent_messages, |row| {
                                            row.child(
                                                mono_ghost_button(
                                                    "user-profile-remove-recent-btn",
                                                    "[REMOVE RECENT MESSAGES]",
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if let Some(ref mut t) =
                                                        this.user_profile_target
                                                    {
                                                        t.pending_action = Some(
                                                            UserProfilePendingAction::BulkRedact,
                                                        );
                                                        cx.notify();
                                                    }
                                                })),
                                            )
                                        })
                                        .when(mod_perms.can_revoke_invite, |row| {
                                            row.child(
                                                mono_ghost_button(
                                                    "user-profile-revoke-invite-btn",
                                                    "[REVOKE INVITE]",
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if let Some(ref mut t) =
                                                        this.user_profile_target
                                                    {
                                                        t.pending_action = Some(
                                                            UserProfilePendingAction::KickOrRevoke {
                                                                is_invited: true,
                                                                also_remove_recent_messages: false,
                                                            },
                                                        );
                                                        cx.notify();
                                                    }
                                                })),
                                            )
                                        })
                                        .when(mod_perms.can_kick, |row| {
                                            row.child(
                                                mono_ghost_button(
                                                    "user-profile-kick-btn",
                                                    "[KICK]",
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if let Some(ref mut t) =
                                                        this.user_profile_target
                                                    {
                                                        t.pending_action = Some(
                                                            UserProfilePendingAction::KickOrRevoke {
                                                                is_invited: false,
                                                                also_remove_recent_messages: false,
                                                            },
                                                        );
                                                        cx.notify();
                                                    }
                                                })),
                                            )
                                        })
                                        .when(mod_perms.can_ban, |row| {
                                            row.child(
                                                mono_ghost_button("user-profile-ban-btn", "[BAN]")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        if let Some(ref mut t) =
                                                            this.user_profile_target
                                                        {
                                                            t.pending_action = Some(
                                                                UserProfilePendingAction::Ban {
                                                                    also_remove_recent_messages:
                                                                        false,
                                                                },
                                                            );
                                                            cx.notify();
                                                        }
                                                    })),
                                            )
                                        })
                                        .when(mod_perms.can_unban, |row| {
                                            row.child(
                                                mono_framed_action_button(
                                                    "user-profile-unban-btn",
                                                    "[UNBAN]",
                                                )
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    if let Some(ref rid) = rid_unban {
                                                        this.dispatch(CoreCommand::UnbanUser {
                                                            room_id: rid.clone(),
                                                            user_id: uid_unban.clone(),
                                                            reason: None,
                                                        });
                                                    }
                                                    this.close_user_profile(window, cx);
                                                })),
                                            )
                                        })
                                        .when(mod_perms.can_toggle_ignore, |row| {
                                            let label = if is_ignored {
                                                "[UNIGNORE USER]"
                                            } else {
                                                "[IGNORE USER]"
                                            };
                                            row.child(
                                                mono_ghost_button(
                                                    "user-profile-ignore-toggle-btn",
                                                    label,
                                                )
                                                .on_click(cx.listener(move |this, _, _, _| {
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
                                                })),
                                            )
                                        }),
                                )
                            }),
                    )
                    .child(mono_hairline_h())
                })
                // Quick Actions Footer
                .child(
                    div()
                        .px(px(spacing::SPACE_4))
                        .py(px(spacing::SPACE_3))
                        .bg(mono_rgb(palette::BG_VOID))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            mono_cta_button(
                                "user-profile-start-verify",
                                "Start Verification",
                                can_verify,
                            )
                            .when(can_verify, |btn| {
                                btn.on_click(cx.listener(move |this, _, window, cx| {
                                    this.start_verification_for_user(
                                        user_for_verify.clone(),
                                        window,
                                        cx,
                                    );
                                }))
                            }),
                        )
                        .child(
                            mono_ghost_button("user-profile-close-btn", "Close").on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.close_user_profile(window, cx);
                                }),
                            ),
                        ),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use ratrix_core::{AppState, AuthState, E2eeBannerState, RoomItem, RoomKind, SessionMeta};

    use super::UserProfileTarget;

    #[test]
    fn user_profile_target_resolves_self_and_dm_peer_context() {
        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(SessionMeta {
            homeserver_url: "https://matrix-client.matrix.org".to_owned(),
            user_id: "@alice_demo:example.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        });
        state.e2ee = E2eeBannerState::Verified;
        state.active_room_id = "!dm:matrix.org".to_owned();
        std::sync::Arc::make_mut(&mut state.rooms).push(RoomItem {
            id: "!dm:matrix.org".to_owned(),
            space_id: "dm".to_owned(),
            name: "Sam".to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_direct: true,
            dm_peer_mxid: Some("@sam_demo:example.org".to_owned()),
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: None,
        });

        let peer = UserProfileTarget::from_state(&state, "@sam_demo:example.org".to_owned(), None);
        assert_eq!(peer.display_name, "Sam");
        assert_eq!(peer.room_role, "Direct Message Peer");
        assert!(!peer.is_self);
        assert!(peer.is_room_encrypted);
        assert_eq!(peer.verification_status_tag, "E2EE ACTIVE");

        let peer_from_localpart = UserProfileTarget::from_state(
            &state,
            "@sam_demo:example.org".to_owned(),
            Some("sam_demo".to_owned()),
        );
        assert_eq!(peer_from_localpart.display_name, "Sam");

        let me = UserProfileTarget::from_state(
            &state,
            "@alice_demo:example.org".to_owned(),
            Some("Alice".to_owned()),
        );
        assert_eq!(me.display_name, "Alice");
        assert!(me.is_self);
        assert_eq!(me.verification_status_tag, "VERIFIED");
    }

    #[test]
    fn user_profile_moderation_permissions_gate_mute_revoke_ban_and_ignore() {
        use super::{UserProfileModerationPermissions, UserProfilePendingAction};
        use ratrix_core::{
            classify_member_role, BackendEvent, BannedMemberItem, CoreCommand, RoomMemberItem,
            RoomMemberMembership, RoomMembersSnapshot,
        };

        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(SessionMeta {
            homeserver_url: "https://hs".to_owned(),
            user_id: "@admin:hs".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        });
        state.active_room_id = "!r:hs".to_owned();
        std::sync::Arc::make_mut(&mut state.rooms).push(RoomItem {
            id: "!r:hs".to_owned(),
            space_id: "dm".to_owned(),
            name: "Mod".to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_direct: false,
            dm_peer_mxid: None,
            is_encrypted: false,
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: None,
        });
        state.reduce_backend_event(BackendEvent::RoomMembersUpdated {
            room_id: "!r:hs".to_owned(),
            snapshot: RoomMembersSnapshot {
                members: vec![
                    RoomMemberItem {
                        user_id: "@bob:hs".to_owned(),
                        display_name: "Bob".to_owned(),
                        avatar_url: None,
                        membership: RoomMemberMembership::Joined,
                        power_level: 0,
                        role: classify_member_role(0),
                    },
                    RoomMemberItem {
                        user_id: "@muted:hs".to_owned(),
                        display_name: "Muted".to_owned(),
                        avatar_url: None,
                        membership: RoomMemberMembership::Joined,
                        power_level: -1,
                        role: classify_member_role(-1),
                    },
                    RoomMemberItem {
                        user_id: "@inv:hs".to_owned(),
                        display_name: "Inv".to_owned(),
                        avatar_url: None,
                        membership: RoomMemberMembership::Invited,
                        power_level: 0,
                        role: classify_member_role(0),
                    },
                ],
                banned_members: vec![BannedMemberItem {
                    user_id: "@banned:hs".to_owned(),
                    display_name: "Banned".to_owned(),
                    avatar_url: None,
                    reason: Some("spam".to_owned()),
                    power_level: 0,
                }],
                local_power_level: 100,
                kick_level: 50,
                ban_level: 50,
                redact_level: 50,
                events_default: 0,
                users_default: 0,
                power_levels_event_level: 100,
                ..Default::default()
            },
        });

        let mut bob_target = UserProfileTarget::from_state(&state, "@bob:hs".to_owned(), None);
        let bob_perms = UserProfileModerationPermissions::compute(&state, &bob_target);
        assert!(bob_perms.can_mute);
        assert!(!bob_perms.can_unmute);
        assert!(bob_perms.can_kick);
        assert!(bob_perms.can_ban);
        assert!(bob_perms.can_remove_recent_messages);
        assert!(bob_perms.can_toggle_ignore);

        bob_target.pending_action = Some(UserProfilePendingAction::Ban {
            also_remove_recent_messages: true,
        });
        assert_eq!(
            bob_target.take_confirmed_moderation_commands(),
            vec![
                CoreCommand::BanUser {
                    room_id: "!r:hs".to_owned(),
                    user_id: "@bob:hs".to_owned(),
                    reason: None,
                },
                CoreCommand::RedactUserRecentMessages {
                    room_id: "!r:hs".to_owned(),
                    user_id: "@bob:hs".to_owned(),
                    limit: None,
                    reason: None,
                },
            ]
        );

        let inv_target = UserProfileTarget::from_state(&state, "@inv:hs".to_owned(), None);
        let inv_perms = UserProfileModerationPermissions::compute(&state, &inv_target);
        assert!(inv_perms.can_revoke_invite);
        assert!(!inv_perms.can_kick);
        assert!(!inv_perms.can_mute);

        let banned_target = UserProfileTarget::from_state(&state, "@banned:hs".to_owned(), None);
        let banned_perms = UserProfileModerationPermissions::compute(&state, &banned_target);
        assert!(banned_perms.is_banned);
        assert!(banned_perms.can_unban);
    }
}
