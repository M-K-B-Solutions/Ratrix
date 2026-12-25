//! Sharp `0px` monochrome Invite People modal for Spaces with in-memory friend/contact search
//! and direct manual `@user:server` MXID fallback.

use std::collections::BTreeMap;

use gpui::{
    div, prelude::*, px, AnyElement, App, Context, Entity, Focusable, FontWeight, MouseButton,
    SharedString, Window,
};
use ratrix_core::{
    validate_matrix_user_id, AppState, CoreCommand, RoomMemberMembership, RoomMembersSnapshot,
    SpaceInviteCandidate, SpaceInviteCandidateSource,
};
use ratrix_theme::{palette, spacing, typography, SemanticHue};

use crate::{
    components::text_input::MonoTextInput,
    shell::RatrixShell,
    style::{
        modal_scrim_bg, mono_avatar_tile, mono_cta_button, mono_hairline_h, mono_modal_header,
        mono_rgb, mono_section_overline, semantic_badge,
    },
    timeline_state::derive_monogram_initials,
};

/// Returns `true` when the Space header `[INVITE PEOPLE]` action should be enabled.
///
/// Remains enabled until the Space's power levels are loaded, then respects `can_invite()`.
#[inline]
pub fn can_invite_to_space(members_snapshot: Option<&RoomMembersSnapshot>) -> bool {
    members_snapshot.is_none_or(RoomMembersSnapshot::can_invite)
}

/// Per-user invite confirmation state tracked inside the Space Invite modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceInviteUserStatus {
    Pending,
    Invited,
}

/// Per-user feedback row preserved across `RoomMembersUpdated` snapshots so users receive
/// immediate confirmation even after the newly invited contact drops out of candidates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceInviteFeedback {
    pub user_id: String,
    pub display_name: String,
    pub status: SpaceInviteUserStatus,
}

/// Returns the normalized exact MXID when `query` passes `validate_matrix_user_id`, is not
/// excluded (self, ignored, or already `Joined`/`Invited` in `space_id`), and is not already
/// present in `existing_candidates`.
pub fn resolve_space_invite_manual_mxid(
    state: &AppState,
    space_id: &str,
    query: &str,
    existing_candidates: &[SpaceInviteCandidate],
) -> Option<String> {
    let normalized = validate_matrix_user_id(query).ok()?;
    let key = normalized.to_ascii_lowercase();
    if state
        .auth
        .user_id()
        .is_some_and(|uid| uid.trim().eq_ignore_ascii_case(&normalized))
    {
        return None;
    }
    if state
        .ignored_users
        .iter()
        .any(|uid| uid.trim().eq_ignore_ascii_case(&normalized))
    {
        return None;
    }
    if state.room_members_for(space_id).is_some_and(|snap| {
        snap.members.iter().any(|m| {
            matches!(
                m.membership,
                RoomMemberMembership::Joined | RoomMemberMembership::Invited
            ) && m.user_id.trim().eq_ignore_ascii_case(&normalized)
        })
    }) {
        return None;
    }
    if existing_candidates
        .iter()
        .any(|c| c.user_id.trim().to_ascii_lowercase() == key)
    {
        return None;
    }
    Some(normalized)
}

/// Pure, GPUI-free state transitions for the Space Invite modal.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SpaceInviteModalState {
    pub space_id: String,
    pub space_name: String,
    pub tracked_invites: BTreeMap<String, SpaceInviteFeedback>,
    pub error: Option<String>,
    awaiting_error_clear: bool,
}

impl SpaceInviteModalState {
    /// Resets modal state when closed or on logout.
    pub fn reset(&mut self) {
        self.space_id.clear();
        self.space_name.clear();
        self.tracked_invites.clear();
        self.error = None;
        self.awaiting_error_clear = false;
    }

    /// Initializes the modal for `space_id`, returning `true` when `FetchRoomMembers` should be
    /// dispatched once to populate authoritative exclusions and `can_invite()`.
    pub fn open_for_space(
        &mut self,
        space_id: String,
        space_name: String,
        has_cached_members: bool,
    ) -> bool {
        self.space_id = space_id;
        self.space_name = space_name;
        self.tracked_invites.clear();
        self.error = None;
        self.awaiting_error_clear = false;
        !has_cached_members
    }

    /// Returns the tracked invite feedback status for `user_id`, if any.
    pub fn status_for(&self, user_id: &str) -> Option<SpaceInviteUserStatus> {
        self.tracked_invites
            .get(&user_id.trim().to_ascii_lowercase())
            .map(|entry| entry.status)
    }

    /// Validates and records a one-click invite attempt, returning `CoreCommand::InviteUserToRoom`
    /// unless the user is already pending/invited in this modal session or the Space is read-only.
    pub fn prepare_invite(
        &mut self,
        raw_user_id: &str,
        display_name: &str,
        can_invite: bool,
    ) -> Result<CoreCommand, String> {
        if self.space_id.trim().is_empty() {
            let err = "No active Space selected.".to_owned();
            self.error = Some(err.clone());
            return Err(err);
        }
        if !can_invite {
            let err = "You do not have permission to invite people to this Space.".to_owned();
            self.error = Some(err.clone());
            return Err(err);
        }
        let user_id = validate_matrix_user_id(raw_user_id).inspect_err(|err| {
            self.error = Some(err.clone());
        })?;
        let key = user_id.to_ascii_lowercase();
        if let Some(existing) = self.tracked_invites.get(&key) {
            return match existing.status {
                SpaceInviteUserStatus::Pending => Err("Invite already in progress.".to_owned()),
                SpaceInviteUserStatus::Invited => Err("User has already been invited.".to_owned()),
            };
        }
        let label = display_name.trim();
        let resolved_name = if label.is_empty() {
            user_id.clone()
        } else {
            label.to_owned()
        };
        self.tracked_invites.insert(
            key,
            SpaceInviteFeedback {
                user_id: user_id.clone(),
                display_name: resolved_name,
                status: SpaceInviteUserStatus::Pending,
            },
        );
        self.error = None;
        self.awaiting_error_clear = true;
        Ok(CoreCommand::InviteUserToRoom {
            room_id: self.space_id.clone(),
            user_id,
        })
    }

    /// Reconciles pending invites against updated `AppState` member snapshots and errors.
    pub fn reconcile_with_state(&mut self, state: &AppState) {
        if self.space_id.is_empty() {
            return;
        }
        if let Some(snap) = state.room_members_for(&self.space_id) {
            for entry in self.tracked_invites.values_mut() {
                if entry.status == SpaceInviteUserStatus::Pending
                    && snap.members.iter().any(|m| {
                        matches!(
                            m.membership,
                            RoomMemberMembership::Joined | RoomMemberMembership::Invited
                        ) && m.user_id.trim().eq_ignore_ascii_case(&entry.user_id)
                    })
                {
                    entry.status = SpaceInviteUserStatus::Invited;
                }
            }
        }
        let has_pending = self
            .tracked_invites
            .values()
            .any(|e| e.status == SpaceInviteUserStatus::Pending);
        if has_pending && state.pending_action_status.is_none() {
            if let Some(ref err) = state.last_error {
                if self.awaiting_error_clear {
                    self.error = Some(err.clone());
                    self.tracked_invites
                        .retain(|_, entry| entry.status != SpaceInviteUserStatus::Pending);
                    self.awaiting_error_clear = false;
                }
            }
        } else if !has_pending {
            self.awaiting_error_clear = false;
        }
    }

    /// Returns feedback rows for users who are `Pending` or `Invited` in this modal session.
    pub fn invited_feedback_rows(&self) -> Vec<&SpaceInviteFeedback> {
        self.tracked_invites
            .values()
            .filter(|entry| entry.status == SpaceInviteUserStatus::Invited)
            .collect()
    }
}

/// Interactive GPUI form state for the Space Invite modal.
pub struct SpaceInviteModalFormState {
    pub search_input: Entity<MonoTextInput>,
    pub logic: SpaceInviteModalState,
}

impl SpaceInviteModalFormState {
    pub fn new(cx: &mut Context<RatrixShell>) -> Self {
        Self {
            search_input: cx.new(|cx| {
                MonoTextInput::new(
                    "Search friends, members, or @user:server...",
                    false,
                    true,
                    cx,
                )
            }),
            logic: SpaceInviteModalState::default(),
        }
    }

    pub fn focus_search(&self, window: &mut Window, cx: &mut App) {
        let handle = self.search_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    pub fn reset(&mut self, cx: &mut App) {
        self.logic.reset();
        self.search_input.update(cx, |input, cx| input.clear(cx));
    }
}

pub fn render_space_invite_modal(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let state = shell.state();
    let space_id = shell.space_invite_form.logic.space_id.clone();
    let space_name = shell.space_invite_form.logic.space_name.clone();
    let query = shell
        .space_invite_form
        .search_input
        .read(cx)
        .text()
        .to_owned();
    let members_snapshot = state.room_members_for(&space_id);
    let can_invite = can_invite_to_space(members_snapshot);
    let members_loading = state.loading_members_room_id.as_deref() == Some(space_id.as_str());
    let candidates = state.known_space_invite_candidates(&space_id, &query);
    let manual_mxid = resolve_space_invite_manual_mxid(state, &space_id, &query, &candidates);
    let invited_rows = shell
        .space_invite_form
        .logic
        .invited_feedback_rows()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    let error_text = shell.space_invite_form.logic.error.clone();

    div()
        .id("space-invite-modal-backdrop")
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
                .id("space-invite-modal-panel")
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .w(px(560.0))
                .max_h(px(620.0))
                .overflow_y_scroll()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .flex_col()
                .child(mono_modal_header(
                    SharedString::from(format!("Invite People · {space_name}")),
                    "space-invite-modal-close-btn",
                    cx.listener(|this, _, window, cx| {
                        this.close_modal(window, cx);
                    }),
                ))
                .child(
                    div()
                        .p(px(spacing::SPACE_4))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_3))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_1))
                                .child(mono_section_overline("SEARCH FRIENDS OR @USER:SERVER"))
                                .child(shell.space_invite_form.search_input.clone()),
                        )
                        .when(!can_invite, |col| {
                            col.child(
                                div()
                                    .id("space-invite-readonly-notice")
                                    .pl(px(spacing::SPACE_3))
                                    .pr(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_2))
                                    .bg(mono_rgb(palette::BG_BASE))
                                    .border_l_2()
                                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                    .child("Read-only: your role cannot invite people to this Space."),
                            )
                        })
                        .when_some(error_text, |col, err| {
                            col.child(
                                div()
                                    .id("space-invite-error-box")
                                    .pl(px(spacing::SPACE_3))
                                    .pr(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_2))
                                    .bg(mono_rgb(palette::BG_BASE))
                                    .border_l_2()
                                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                    .child(SharedString::from(format!("Error: {err}"))),
                            )
                        })
                        .when_some(manual_mxid, |col, mxid| {
                            let status = shell.space_invite_form.logic.status_for(&mxid);
                            col.child(render_manual_mxid_row(mxid, status, can_invite, cx))
                        })
                        .child(mono_hairline_h())
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(mono_section_overline(if members_loading {
                                    "KNOWN CONTACTS · SYNCING SPACE MEMBERS..."
                                } else {
                                    "KNOWN CONTACTS"
                                }))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child(SharedString::from(format!(
                                            "{} match{}",
                                            candidates.len(),
                                            if candidates.len() == 1 { "" } else { "es" }
                                        ))),
                                ),
                        )
                        .child(
                            div()
                                .id("space-invite-candidates-list")
                                .w_full()
                                .max_h(px(280.0))
                                .overflow_y_scroll()
                                .border_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .bg(mono_rgb(palette::BG_BASE))
                                .flex()
                                .flex_col()
                                .when(candidates.is_empty(), |list| {
                                    list.child(
                                        div()
                                            .p(px(spacing::SPACE_3))
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .text_color(mono_rgb(palette::TEXT_MUTED))
                                            .child(if query.trim().is_empty() {
                                                "No known contacts left to invite. Type a full @user:server ID above."
                                            } else {
                                                "No matching friends or shared-room contacts."
                                            }),
                                    )
                                })
                                .children(candidates.into_iter().enumerate().map(|(idx, cand)| {
                                    let status =
                                        shell.space_invite_form.logic.status_for(&cand.user_id);
                                    render_candidate_row(idx, cand, status, can_invite, cx)
                                })),
                        )
                        .when(!invited_rows.is_empty(), |col| {
                            col.child(mono_hairline_h())
                                .child(mono_section_overline("INVITED THIS SESSION"))
                                .child(
                                    div()
                                        .id("space-invite-confirmed-list")
                                        .w_full()
                                        .border_1()
                                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                        .bg(mono_rgb(palette::BG_BASE))
                                        .flex()
                                        .flex_col()
                                        .children(invited_rows.into_iter().enumerate().map(
                                            |(idx, item)| render_confirmed_invite_row(idx, item),
                                        )),
                                )
                        }),
                ),
        )
        .into_any_element()
}

fn render_manual_mxid_row(
    mxid: String,
    status: Option<SpaceInviteUserStatus>,
    can_invite: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let action_mxid = mxid.clone();
    let action_label = mxid.clone();
    let label = match status {
        Some(SpaceInviteUserStatus::Pending) => "INVITING...".to_owned(),
        Some(SpaceInviteUserStatus::Invited) => "INVITED".to_owned(),
        None => format!("[INVITE {mxid}]"),
    };
    let clickable = can_invite && status.is_none();

    div()
        .id("space-invite-manual-mxid-row")
        .w_full()
        .p(px(spacing::SPACE_2))
        .border_1()
        .border_color(mono_rgb(palette::BORDER_STRONG))
        .bg(mono_rgb(palette::BG_BASE))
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
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child("DIRECT MATRIX ID"),
                )
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .truncate()
                        .child(SharedString::from(mxid)),
                ),
        )
        .child(match status {
            Some(SpaceInviteUserStatus::Invited) => {
                semantic_badge("INVITED", SemanticHue::Ok).into_any_element()
            }
            _ => mono_cta_button("space-invite-manual-mxid-btn", label, clickable)
                .when(clickable, |btn| {
                    btn.on_click(cx.listener(move |this, _, _, cx| {
                        this.invite_user_to_active_space(
                            action_mxid.clone(),
                            action_label.clone(),
                            cx,
                        );
                    }))
                })
                .into_any_element(),
        })
        .into_any_element()
}

fn render_candidate_row(
    idx: usize,
    cand: SpaceInviteCandidate,
    status: Option<SpaceInviteUserStatus>,
    can_invite: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let initials = derive_monogram_initials(&cand.display_name);
    let source_tag = match cand.source {
        SpaceInviteCandidateSource::DmFriend => "[DM]",
        SpaceInviteCandidateSource::SharedRoom => "[SHARED]",
    };
    let user_id_action = cand.user_id.clone();
    let display_name_action = cand.display_name.clone();
    let clickable = can_invite && status.is_none();
    let btn_label = match status {
        Some(SpaceInviteUserStatus::Pending) => "INVITING...",
        Some(SpaceInviteUserStatus::Invited) => "INVITED",
        None => "[INVITE]",
    };

    div()
        .id(SharedString::from(format!("space-invite-candidate-{idx}")))
        .py(px(spacing::SPACE_2))
        .px(px(spacing::SPACE_2))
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
                .child(mono_avatar_tile(initials, 28.0))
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
                                .min_w_0()
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_SM))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .truncate()
                                        .child(SharedString::from(cand.display_name)),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .px(px(spacing::SPACE_1))
                                        .border_1()
                                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                        .bg(mono_rgb(palette::BG_ELEVATED))
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child(source_tag),
                                ),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .truncate()
                                .child(SharedString::from(cand.user_id)),
                        ),
                ),
        )
        .child(match status {
            Some(SpaceInviteUserStatus::Invited) => {
                semantic_badge("INVITED", SemanticHue::Ok).into_any_element()
            }
            _ => mono_cta_button(
                SharedString::from(format!("space-invite-btn-{idx}")),
                btn_label,
                clickable,
            )
            .when(clickable, |btn| {
                btn.on_click(cx.listener(move |this, _, _, cx| {
                    this.invite_user_to_active_space(
                        user_id_action.clone(),
                        display_name_action.clone(),
                        cx,
                    );
                }))
            })
            .into_any_element(),
        })
        .into_any_element()
}

fn render_confirmed_invite_row(idx: usize, item: SpaceInviteFeedback) -> AnyElement {
    div()
        .id(SharedString::from(format!("space-invite-confirmed-{idx}")))
        .py(px(spacing::SPACE_1))
        .px(px(spacing::SPACE_2))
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
                .items_center()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .truncate()
                        .child(SharedString::from(item.display_name)),
                )
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .truncate()
                        .child(SharedString::from(item.user_id)),
                ),
        )
        .child(semantic_badge("INVITED", SemanticHue::Ok))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ratrix_core::{classify_member_role, AuthState, RoomMemberItem, SessionMeta};

    use super::*;

    fn logged_in_state(self_id: &str) -> AppState {
        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: self_id.to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: true,
        });
        state
    }

    #[test]
    fn manual_mxid_fallback_validates_and_excludes_self_ignored_joined_and_existing() {
        let mut state = logged_in_state("@me:matrix.org");
        state.ignored_users = vec!["@ignored:matrix.org".to_owned()];
        Arc::make_mut(&mut state.room_members).insert(
            "!space:matrix.org".to_owned(),
            Arc::new(RoomMembersSnapshot {
                members: vec![
                    RoomMemberItem {
                        user_id: "@joined:matrix.org".to_owned(),
                        display_name: "Joined".to_owned(),
                        avatar_url: None,
                        membership: RoomMemberMembership::Joined,
                        power_level: 0,
                        role: classify_member_role(0),
                    },
                    RoomMemberItem {
                        user_id: "@invited:matrix.org".to_owned(),
                        display_name: "Invited".to_owned(),
                        avatar_url: None,
                        membership: RoomMemberMembership::Invited,
                        power_level: 0,
                        role: classify_member_role(0),
                    },
                ],
                local_power_level: 100,
                invite_level: 0,
                kick_level: 50,
                ban_level: 50,
            }),
        );

        let existing = vec![SpaceInviteCandidate {
            user_id: "@friend:matrix.org".to_owned(),
            display_name: "Friend".to_owned(),
            avatar_url: None,
            source: SpaceInviteCandidateSource::DmFriend,
        }];

        assert_eq!(
            resolve_space_invite_manual_mxid(
                &state,
                "!space:matrix.org",
                "  @stranger:example.org  ",
                &existing,
            )
            .as_deref(),
            Some("@stranger:example.org")
        );
        for excluded in [
            "not-an-mxid",
            "@me:matrix.org",
            "@ME:matrix.org",
            "@ignored:matrix.org",
            "@joined:matrix.org",
            "@invited:matrix.org",
            "@friend:matrix.org",
        ] {
            assert_eq!(
                resolve_space_invite_manual_mxid(&state, "!space:matrix.org", excluded, &existing),
                None,
                "expected `{excluded}` to be suppressed from manual MXID fallback"
            );
        }
    }

    #[test]
    fn space_invite_modal_state_tracks_pending_invited_and_deduplicates_clicks() {
        let mut modal = SpaceInviteModalState::default();
        assert!(modal.open_for_space("!space:matrix.org".to_owned(), "Core".to_owned(), false));
        assert!(!modal.open_for_space("!space:matrix.org".to_owned(), "Core".to_owned(), true));

        let cmd = modal
            .prepare_invite("@alice:matrix.org", "Alice", true)
            .expect("invite command");
        assert_eq!(
            cmd,
            CoreCommand::InviteUserToRoom {
                room_id: "!space:matrix.org".to_owned(),
                user_id: "@alice:matrix.org".to_owned(),
            }
        );
        assert_eq!(
            modal.status_for("@Alice:matrix.org"),
            Some(SpaceInviteUserStatus::Pending)
        );
        // Duplicate click rejected while pending.
        assert!(modal
            .prepare_invite("@alice:matrix.org", "Alice", true)
            .is_err());

        // Reconcile promotes Pending -> Invited once space member snapshot includes user.
        let mut state = logged_in_state("@me:matrix.org");
        Arc::make_mut(&mut state.room_members).insert(
            "!space:matrix.org".to_owned(),
            Arc::new(RoomMembersSnapshot {
                members: vec![RoomMemberItem {
                    user_id: "@alice:matrix.org".to_owned(),
                    display_name: "Alice".to_owned(),
                    avatar_url: None,
                    membership: RoomMemberMembership::Invited,
                    power_level: 0,
                    role: classify_member_role(0),
                }],
                local_power_level: 100,
                invite_level: 0,
                kick_level: 50,
                ban_level: 50,
            }),
        );
        modal.reconcile_with_state(&state);
        assert_eq!(
            modal.status_for("@alice:matrix.org"),
            Some(SpaceInviteUserStatus::Invited)
        );
        assert_eq!(modal.invited_feedback_rows().len(), 1);
        assert!(modal
            .prepare_invite("@alice:matrix.org", "Alice", true)
            .is_err());

        // Read-only role blocks invite.
        assert!(modal
            .prepare_invite("@bob:matrix.org", "Bob", false)
            .is_err());

        // Pending invite rolls back on error when pending_action_status clears.
        assert!(modal
            .prepare_invite("@carol:matrix.org", "Carol", true)
            .is_ok());
        state.pending_action_status = None;
        state.last_error = Some("Forbidden".to_owned());
        modal.reconcile_with_state(&state);
        assert_eq!(modal.status_for("@carol:matrix.org"), None);
        assert_eq!(modal.error.as_deref(), Some("Forbidden"));
    }

    #[test]
    fn can_invite_to_space_allows_unloaded_and_respects_power_levels() {
        assert!(can_invite_to_space(None));
        let allowed = RoomMembersSnapshot {
            local_power_level: 50,
            invite_level: 50,
            ..Default::default()
        };
        let denied = RoomMembersSnapshot {
            local_power_level: 0,
            invite_level: 50,
            ..Default::default()
        };
        assert!(can_invite_to_space(Some(&allowed)));
        assert!(!can_invite_to_space(Some(&denied)));
    }
}
