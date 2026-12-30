//! Modal lifecycle/submit handlers, members/search/pins panels, context menus, Escape, and quit.

use gpui::{Context, Focusable, PathPromptOptions, Window};
use ratrix_core::{
    mxid_localpart, validate_matrix_user_id, AccountDeviceItem, AuthState, CoreCommand,
    RedactedSecret, RoomAliasAction, RoomMemberItem, SecretString, VerificationPhase,
    SYNTHETIC_DM_SPACE_ID,
};

use crate::{
    components::avatar_converter::{AvatarConverterState, AvatarTarget},
    desktop_bridge::DesktopCommand,
    media_assets::decode_avatar_preview_pair,
    modals::{
        power_levels_editor::{PowerLevelRowTarget, PowerLevelsEditorOwner},
        room_modal::{validate_create_room_form, validate_join_room_target},
        settings_modal::SettingsTab,
        space_invite_modal::{can_invite_to_space, diagnose_space_invite_manual_query},
        space_modal::{validate_create_space_form_for_user, validate_join_space_input},
        space_settings_modal::{
            can_edit_space_profile, can_manage_space_children, is_space_settings_busy,
            SpaceSettingsTab,
        },
        user_profile_modal::UserProfileTarget,
    },
    quick_jump::{
        quick_switcher_clamp_index, quick_switcher_move_next, quick_switcher_move_prev,
        rank_quick_switcher_targets, QuickSwitcherItem,
    },
    rtc_bridge::RtcViewCommand,
    timeline_state::resolve_timeline_jump_target_index,
    views::{
        account_settings::validate_ignore_user_input,
        call_stage::collect_call_participants,
        emoji_picker::PickerTarget,
        members_panel::{MemberActionPopoverState, ModerationActionKind},
        search_and_pins::{PinnedPopoverState, JUMP_HIGHLIGHT_DURATION},
    },
};

use super::*;

impl RatrixShell {
    pub fn toggle_members_panel(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let active_room_id = self.state.active_room_id.clone();
        if active_room_id.trim().is_empty() {
            return;
        }
        let was_open = self.members_panel_open;
        let cmds = transition_toggle_members_panel(
            &mut self.members_panel_open,
            &mut self.search_panel_open,
            &mut self.members_invite_open,
            &mut self.members_invite_error,
            &mut self.member_action_popover,
            &active_room_id,
            self.state.active_thread_root_id.as_deref(),
        );
        if was_open {
            self.members_invite_input
                .update(cx, |inp, cx| inp.clear(cx));
            self.member_moderation_reason_input
                .update(cx, |inp, cx| inp.clear(cx));
        } else {
            self.sidebar_room_context_menu = None;
            self.room_header_actions_menu = None;
            self.voice_details_popover = None;
            self.participant_mixer_popover = None;
            self.pinned_popover = None;
            self.search_jump_notice = None;
            self.local_preview.close_context_menu();
        }
        for cmd in cmds {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn close_members_panel(&mut self, cx: &mut Context<Self>) {
        let changed = self.members_panel_open
            || self.members_invite_open
            || self.members_invite_error.is_some()
            || self.member_action_popover.is_some();
        self.members_panel_open = false;
        self.members_invite_open = false;
        self.members_invite_error = None;
        self.member_action_popover = None;
        self.members_invite_input
            .update(cx, |inp, cx| inp.clear(cx));
        self.member_moderation_reason_input
            .update(cx, |inp, cx| inp.clear(cx));
        if changed {
            cx.notify();
        }
    }

    pub fn refresh_room_members(&mut self, cx: &mut Context<Self>) {
        let room_id = self.state.active_room_id.clone();
        if room_id.trim().is_empty() {
            return;
        }
        self.dispatch(CoreCommand::FetchRoomMembers { room_id });
        cx.notify();
    }

    pub fn toggle_members_invite_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.members_invite_open {
            self.close_members_invite_bar(cx);
            return;
        }
        self.members_invite_open = true;
        self.members_invite_error = None;
        self.members_invite_input.update(cx, |inp, cx| {
            inp.clear(cx);
            inp.focus(window, cx);
        });
        cx.notify();
    }

    pub fn close_members_invite_bar(&mut self, cx: &mut Context<Self>) {
        if self.members_invite_open || self.members_invite_error.is_some() {
            self.members_invite_open = false;
            self.members_invite_error = None;
            self.members_invite_input
                .update(cx, |inp, cx| inp.clear(cx));
            cx.notify();
        }
    }

    pub fn submit_member_invite(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let room_id = self.state.active_room_id.clone();
        if room_id.trim().is_empty() {
            return;
        }
        let raw = self.members_invite_input.read(cx).text().to_owned();
        match validate_matrix_user_id(&raw) {
            Ok(user_id) => {
                if self
                    .state
                    .auth
                    .user_id()
                    .is_some_and(|me| me.eq_ignore_ascii_case(&user_id))
                {
                    self.members_invite_error = Some("You cannot invite yourself.".to_owned());
                    cx.notify();
                    return;
                }
                if let Some(snap) = self.state.room_members_for(&room_id) {
                    if let Some(existing) = snap
                        .members
                        .iter()
                        .find(|m| m.user_id.eq_ignore_ascii_case(&user_id))
                    {
                        self.members_invite_error = Some(match existing.membership {
                            ratrix_core::RoomMemberMembership::Joined => {
                                format!("{} is already in this room.", existing.user_id)
                            }
                            ratrix_core::RoomMemberMembership::Invited => {
                                format!("{} is already invited to this room.", existing.user_id)
                            }
                        });
                        cx.notify();
                        return;
                    }
                }
                self.dispatch(CoreCommand::InviteUserToRoom { room_id, user_id });
                self.members_invite_open = false;
                self.members_invite_error = None;
                self.members_invite_input
                    .update(cx, |inp, cx| inp.clear(cx));
                self.restore_workspace_focus(window, cx);
                cx.notify();
            }
            Err(err) => {
                self.members_invite_error = Some(err);
                cx.notify();
            }
        }
    }

    pub fn open_member_action_popover(
        &mut self,
        room_id: String,
        member: RoomMemberItem,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) {
        self.sidebar_room_context_menu = None;
        self.room_header_actions_menu = None;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        self.pinned_popover = None;
        self.local_preview.close_context_menu();
        self.member_moderation_reason_input
            .update(cx, |inp, cx| inp.clear(cx));
        self.member_action_popover = MemberActionPopoverState::open(room_id, member, x, y);
        cx.notify();
    }

    pub fn close_member_action_popover(&mut self, cx: &mut Context<Self>) {
        if self.member_action_popover.take().is_some() {
            self.member_moderation_reason_input
                .update(cx, |inp, cx| inp.clear(cx));
            cx.notify();
        }
    }

    pub fn request_member_moderation(
        &mut self,
        kind: ModerationActionKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(popover) = self.member_action_popover.as_mut() {
            popover.request_moderation(kind);
            self.member_moderation_reason_input.update(cx, |inp, cx| {
                inp.clear(cx);
                inp.focus(window, cx);
            });
            cx.notify();
        }
    }

    pub fn cancel_member_moderation(&mut self, cx: &mut Context<Self>) {
        if let Some(popover) = self.member_action_popover.as_mut() {
            if popover.pending_moderation.is_some()
                || popover.pending_bulk_redact_confirm
                || popover.pending_self_demote_level.is_some()
                || popover.editing_custom_pl
            {
                popover.cancel_moderation();
                self.member_moderation_reason_input
                    .update(cx, |inp, cx| inp.clear(cx));
                self.member_custom_pl_input
                    .update(cx, |inp, cx| inp.clear(cx));
                cx.notify();
            }
        }
    }

    pub fn request_member_bulk_redact(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(popover) = self.member_action_popover.as_mut() {
            popover.request_bulk_redact();
            self.member_moderation_reason_input.update(cx, |inp, cx| {
                inp.clear(cx);
                inp.focus(window, cx);
            });
            cx.notify();
        }
    }

    pub fn confirm_member_bulk_redact(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw_reason = self
            .member_moderation_reason_input
            .read(cx)
            .text()
            .to_owned();
        let Some(cmd) = self
            .member_action_popover
            .as_ref()
            .and_then(|p| p.build_bulk_redact_command(&raw_reason))
        else {
            return;
        };
        self.member_action_popover = None;
        self.member_moderation_reason_input
            .update(cx, |inp, cx| inp.clear(cx));
        self.dispatch(cmd);
        self.restore_workspace_focus(window, cx);
        cx.notify();
    }

    pub fn set_popover_member_power_level(
        &mut self,
        new_level: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let own_uid = self.state.auth.user_id().map(str::to_owned);
        let Some(room_id) = self
            .member_action_popover
            .as_ref()
            .map(|p| p.room_id.clone())
        else {
            return;
        };
        let Some(snapshot) = self.state.room_members_for(&room_id).cloned() else {
            return;
        };
        let result = self
            .member_action_popover
            .as_mut()
            .map(|pop| pop.prepare_set_power_level(&snapshot, own_uid.as_deref(), new_level));
        if let Some(Ok(Some(cmd))) = result {
            self.member_action_popover = None;
            self.member_custom_pl_input
                .update(cx, |inp, cx| inp.clear(cx));
            self.dispatch(cmd);
            self.restore_workspace_focus(window, cx);
        }
        cx.notify();
    }

    pub fn begin_popover_custom_pl(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pop) = self.member_action_popover.as_mut() {
            pop.editing_custom_pl = true;
            pop.power_level_error = None;
            let current = pop.member.power_level.to_string();
            self.member_custom_pl_input.update(cx, |inp, cx| {
                inp.set_text(current, cx);
                inp.focus(window, cx);
            });
            cx.notify();
        }
    }

    pub fn submit_popover_custom_pl(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.member_custom_pl_input.read(cx).text().to_owned();
        let own_uid = self.state.auth.user_id().map(str::to_owned);
        let Some(room_id) = self
            .member_action_popover
            .as_ref()
            .map(|p| p.room_id.clone())
        else {
            return;
        };
        let Some(snapshot) = self.state.room_members_for(&room_id).cloned() else {
            return;
        };
        let result = self
            .member_action_popover
            .as_mut()
            .map(|pop| pop.prepare_custom_power_level(&snapshot, own_uid.as_deref(), &raw));
        if let Some(Ok(Some(cmd))) = result {
            self.member_action_popover = None;
            self.member_custom_pl_input
                .update(cx, |inp, cx| inp.clear(cx));
            self.dispatch(cmd);
            self.restore_workspace_focus(window, cx);
        }
        cx.notify();
    }

    pub fn confirm_member_self_demote(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cmd = self
            .member_action_popover
            .as_mut()
            .and_then(|pop| pop.confirm_self_demote_command());
        if let Some(cmd) = cmd {
            self.member_action_popover = None;
            self.member_custom_pl_input
                .update(cx, |inp, cx| inp.clear(cx));
            self.dispatch(cmd);
            self.restore_workspace_focus(window, cx);
        }
        cx.notify();
    }

    pub fn confirm_member_moderation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw_reason = self
            .member_moderation_reason_input
            .read(cx)
            .text()
            .to_owned();
        let cmds = self
            .member_action_popover
            .as_ref()
            .map(|p| p.build_moderation_commands(&raw_reason))
            .unwrap_or_default();
        if cmds.is_empty() {
            return;
        }
        self.member_action_popover = None;
        self.member_moderation_reason_input
            .update(cx, |inp, cx| inp.clear(cx));
        for cmd in cmds {
            self.dispatch(cmd);
        }
        self.restore_workspace_focus(window, cx);
        cx.notify();
    }

    pub fn start_dm_with_member(&mut self, user_id: String, cx: &mut Context<Self>) {
        self.member_action_popover = None;
        self.member_moderation_reason_input
            .update(cx, |inp, cx| inp.clear(cx));
        self.dispatch(CoreCommand::StartDirectMessage { user_id });
        cx.notify();
    }

    pub fn open_thread(&mut self, root_id: String, cx: &mut Context<Self>) {
        transition_open_thread_closes_members(
            &mut self.members_panel_open,
            &mut self.search_panel_open,
            &mut self.members_invite_open,
            &mut self.members_invite_error,
            &mut self.member_action_popover,
        );
        self.search_jump_notice = None;
        self.dispatch(CoreCommand::SelectThread(Some(root_id)));
        cx.notify();
    }

    pub fn toggle_search_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active_room_id = self.state.active_room_id.clone();
        if active_room_id.trim().is_empty() {
            return;
        }
        let cmds = transition_toggle_search_panel(
            &mut self.search_panel_open,
            &mut self.members_panel_open,
            &mut self.members_invite_open,
            &mut self.members_invite_error,
            &mut self.member_action_popover,
            &active_room_id,
            self.state.active_thread_root_id.as_deref(),
        );
        if self.search_panel_open {
            self.sidebar_room_context_menu = None;
            self.room_header_actions_menu = None;
            self.voice_details_popover = None;
            self.participant_mixer_popover = None;
            self.pinned_popover = None;
            self.local_preview.close_context_menu();
            self.search_jump_notice = None;
            self.search_input
                .update(cx, |input, cx| input.focus(window, cx));
        } else {
            self.search_jump_notice = None;
            self.restore_workspace_focus(window, cx);
        }
        for cmd in cmds {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn handle_ctrl_f_shortcut(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_modal.is_some()
            || self.state.auth.user_id().is_none()
            || self.state.active_room_id.trim().is_empty()
            || self.state.active_room().is_some_and(|r| r.is_invited)
        {
            return;
        }
        if !self.search_panel_open {
            self.toggle_search_panel(window, cx);
        } else {
            self.search_input
                .update(cx, |input, cx| input.focus(window, cx));
            cx.notify();
        }
    }

    pub fn close_search_panel(&mut self, cx: &mut Context<Self>) {
        if self.search_panel_open || self.search_jump_notice.is_some() {
            self.search_panel_open = false;
            self.search_jump_notice = None;
            cx.notify();
        }
    }

    pub(super) fn on_search_input_changed(&mut self, cx: &mut Context<Self>) {
        self.search_jump_notice = None;
        self.search_debounce_generation = self.search_debounce_generation.wrapping_add(1);
        let query = self.search_input.read(cx).text().trim().to_owned();
        if query.is_empty() {
            if self.state.room_search.is_some() {
                self.dispatch(CoreCommand::ClearRoomSearch);
            }
            cx.notify();
            return;
        }
        if !self.search_panel_open {
            return;
        }
        let room_id = self.state.active_room_id.clone();
        if room_id.trim().is_empty() {
            return;
        }
        let gen = self.search_debounce_generation;
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            bg.timer(std::time::Duration::from_millis(180)).await;
            let _ = this.update(cx, |shell, cx| {
                if shell.search_debounce_generation == gen
                    && shell.search_panel_open
                    && shell.state.active_room_id == room_id
                {
                    let current = shell.search_input.read(cx).text().trim().to_owned();
                    if !current.is_empty() {
                        shell.dispatch(CoreCommand::SearchRoomMessages {
                            room_id,
                            query: current,
                        });
                    }
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub fn submit_room_search(&mut self, cx: &mut Context<Self>) {
        self.search_debounce_generation = self.search_debounce_generation.wrapping_add(1);
        self.search_jump_notice = None;
        let room_id = self.state.active_room_id.clone();
        if room_id.trim().is_empty() {
            return;
        }
        let query = self.search_input.read(cx).text().trim().to_owned();
        if query.is_empty() {
            self.dispatch(CoreCommand::ClearRoomSearch);
        } else {
            self.dispatch(CoreCommand::SearchRoomMessages { room_id, query });
        }
        cx.notify();
    }

    pub fn clear_room_search(&mut self, cx: &mut Context<Self>) {
        self.search_debounce_generation = self.search_debounce_generation.wrapping_add(1);
        self.search_jump_notice = None;
        self.search_input.update(cx, |inp, cx| inp.clear(cx));
        self.dispatch(CoreCommand::ClearRoomSearch);
        cx.notify();
    }

    pub fn toggle_pinned_popover(
        &mut self,
        room_id: String,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) {
        if self
            .pinned_popover
            .as_ref()
            .is_some_and(|p| p.room_id == room_id)
        {
            self.pinned_popover = None;
            cx.notify();
            return;
        }
        self.sidebar_room_context_menu = None;
        self.room_header_actions_menu = None;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        self.member_action_popover = None;
        self.local_preview.close_context_menu();
        self.pinned_popover = PinnedPopoverState::open(room_id.clone(), x, y);
        if self.pinned_popover.is_some() {
            self.dispatch(CoreCommand::FetchPinnedMessages { room_id });
        }
        cx.notify();
    }

    pub fn close_pinned_popover(&mut self, cx: &mut Context<Self>) {
        if self.pinned_popover.take().is_some() {
            cx.notify();
        }
    }

    pub fn jump_to_timeline_event(
        &mut self,
        room_id: &str,
        event_id: &str,
        close_pinned_on_found: bool,
        cx: &mut Context<Self>,
    ) {
        if self.state.active_room_id != room_id {
            return;
        }
        let items = self.state.main_timeline_for_active_room();
        if resolve_timeline_jump_target_index(&items, event_id).is_some() {
            self.pending_jump_event = None;
            self.highlighted_event_id = Some((room_id.to_owned(), event_id.to_owned()));
            self.highlight_generation = self.highlight_generation.wrapping_add(1);
            let generation = self.highlight_generation;
            self.search_jump_notice = None;
            if close_pinned_on_found {
                self.pinned_popover = None;
            } else if let Some(pop) = self.pinned_popover.as_mut() {
                pop.jump_notice = None;
            }
            self.sync_timeline_lists();
            if let Some(idx) = resolve_timeline_jump_target_index(
                &self.state.main_timeline_for_active_room(),
                event_id,
            ) {
                self.main_timeline_list.scroll_to_reveal_item(idx);
            }

            let bg = cx.background_executor().clone();
            cx.spawn(async move |this, cx| {
                bg.timer(JUMP_HIGHLIGHT_DURATION).await;
                let _ = this.update(cx, |shell, cx| {
                    if should_clear_highlight_for_generation(shell.highlight_generation, generation)
                        && shell.highlighted_event_id.is_some()
                    {
                        shell.highlighted_event_id = None;
                        shell.sync_timeline_lists();
                        cx.notify();
                    }
                });
            })
            .detach();
            cx.notify();
        } else {
            let can_paginate = self
                .state
                .timelines
                .get(room_id)
                .is_some_and(|tl| tl.has_more_back && !tl.loading_back);
            if can_paginate {
                self.pending_jump_event = Some((room_id.to_owned(), event_id.to_owned()));
                self.dispatch(CoreCommand::PaginateBack {
                    room_id: room_id.to_owned(),
                    limit: 50,
                });
                let notice = "Loading older history to jump to message...".to_owned();
                if close_pinned_on_found {
                    if let Some(pop) = self.pinned_popover.as_mut() {
                        pop.jump_notice = Some(notice);
                    }
                } else {
                    self.search_jump_notice = Some(notice);
                }
            } else {
                self.pending_jump_event = None;
                let notice = "Older message not in loaded history yet — load more history to jump."
                    .to_owned();
                if close_pinned_on_found {
                    if let Some(pop) = self.pinned_popover.as_mut() {
                        pop.jump_notice = Some(notice);
                    }
                } else {
                    self.search_jump_notice = Some(notice);
                }
            }
            cx.notify();
        }
    }

    pub fn toggle_room_header_actions_menu(
        &mut self,
        room_id: String,
        room_label: String,
        is_direct: bool,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) {
        let trimmed = room_id.trim();
        if self
            .room_header_actions_menu
            .as_ref()
            .is_some_and(|menu| menu.room_id == trimmed)
        {
            self.room_header_actions_menu = None;
            cx.notify();
            return;
        }
        self.sidebar_room_context_menu = None;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        self.local_preview.close_context_menu();
        self.room_header_actions_menu =
            RoomHeaderActionsMenuState::open(room_id, room_label, is_direct, x, y);
        cx.notify();
    }

    pub fn close_room_header_actions_menu(&mut self, cx: &mut Context<Self>) {
        if self.room_header_actions_menu.take().is_some() {
            cx.notify();
        }
    }

    pub fn toggle_space_header_actions_menu(
        &mut self,
        space_id: String,
        space_name: String,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) {
        let trimmed = space_id.trim();
        if trimmed.is_empty() || trimmed == SYNTHETIC_DM_SPACE_ID {
            self.space_header_actions_menu = None;
            cx.notify();
            return;
        }
        if self
            .space_header_actions_menu
            .as_ref()
            .is_some_and(|menu| menu.space_id == trimmed)
        {
            self.space_header_actions_menu = None;
            cx.notify();
            return;
        }
        self.room_header_actions_menu = None;
        self.sidebar_room_context_menu = None;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        self.local_preview.close_context_menu();
        self.space_header_actions_menu = Some(SpaceHeaderActionsMenuState {
            space_id: trimmed.to_owned(),
            space_name,
            anchor_pos: (x, y),
        });
        // Lazily hydrate Space permissions & members so [INVITE PEOPLE] / [+ CREATE CHANNEL]
        // gates reflect authoritative server power levels instead of stale defaults.
        if self.state.space_settings_for(trimmed).is_none() {
            self.dispatch(CoreCommand::FetchSpaceSettings {
                space_id: trimmed.to_owned(),
            });
        }
        if self.state.room_members_for(trimmed).is_none() {
            self.dispatch(CoreCommand::FetchRoomMembers {
                room_id: trimmed.to_owned(),
            });
        }
        cx.notify();
    }

    pub fn close_space_header_actions_menu(&mut self, cx: &mut Context<Self>) {
        if self.space_header_actions_menu.take().is_some() {
            cx.notify();
        }
    }

    pub fn request_room_header_actions_leave(&mut self, cx: &mut Context<Self>) {
        if let Some(menu) = self.room_header_actions_menu.as_mut() {
            menu.request_leave_confirmation();
            cx.notify();
        }
    }

    pub fn cancel_room_header_actions_leave(&mut self, cx: &mut Context<Self>) {
        if let Some(menu) = self.room_header_actions_menu.as_mut() {
            menu.cancel_leave_confirmation();
            cx.notify();
        }
    }

    pub fn confirm_room_header_actions_leave(&mut self, cx: &mut Context<Self>) {
        let Some(mut menu) = self.room_header_actions_menu.take() else {
            return;
        };
        if let Some(cmd) = menu.confirm_leave_command() {
            if self
                .sidebar_room_context_menu
                .as_ref()
                .is_some_and(|ctx_menu| ctx_menu.room_id == menu.room_id)
            {
                self.sidebar_room_context_menu = None;
            }
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn open_sidebar_room_context_menu(
        &mut self,
        room_id: String,
        room_label: String,
        is_direct: bool,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) {
        self.local_preview.close_context_menu();
        self.room_header_actions_menu = None;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        let is_joined = self
            .state
            .rooms
            .iter()
            .any(|r| r.id == room_id && !r.is_invited);
        let should_fetch_notif =
            is_joined && !self.state.room_notification_modes.contains_key(&room_id);
        let fetch_room_id = room_id.clone();
        self.sidebar_room_context_menu =
            SidebarRoomContextMenuState::open(room_id, room_label, is_direct, x, y);
        if should_fetch_notif {
            self.dispatch(CoreCommand::FetchRoomNotificationMode {
                room_id: fetch_room_id,
            });
        }
        cx.notify();
    }

    pub fn request_sidebar_room_context_menu_leave(&mut self, cx: &mut Context<Self>) {
        if let Some(menu) = self.sidebar_room_context_menu.as_mut() {
            menu.request_leave_confirmation();
            cx.notify();
        }
    }

    pub fn confirm_sidebar_room_context_menu_leave(&mut self, cx: &mut Context<Self>) {
        let Some(mut menu) = self.sidebar_room_context_menu.take() else {
            return;
        };
        if let Some(cmd) = menu.confirm_leave_command() {
            if self
                .room_header_actions_menu
                .as_ref()
                .is_some_and(|hdr| hdr.room_id == menu.room_id)
            {
                self.room_header_actions_menu = None;
            }
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn close_sidebar_room_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.sidebar_room_context_menu.take().is_some() {
            cx.notify();
        }
    }

    pub fn restore_workspace_focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            self.login_form.focus_initial(window, cx);
        } else if self.state.active_thread_root_id.is_some() {
            self.thread_composer_input
                .update(cx, |input, cx| input.focus(window, cx));
        } else if !self.state.active_room_id.is_empty() {
            self.composer_input
                .update(cx, |input, cx| input.focus(window, cx));
        } else {
            window.focus(&self.focus_handle, cx);
        }
    }

    /// Focuses the active room's message composer (no-op if no room is selected, invited,
    /// in fullscreen stage, or when Layout B's right chat drawer is collapsed).
    pub fn focus_active_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !matches!(self.state.auth, AuthState::LoggedIn(_))
            || self.state.active_room_id.trim().is_empty()
            || self.state.active_room().is_some_and(|r| r.is_invited)
            || self.is_viewing_stage_fullscreen()
            || self.is_layout_b_chat_drawer_collapsed()
        {
            return false;
        }
        if self.state.active_thread_root_id.is_some() {
            self.thread_composer_input
                .update(cx, |input, cx| input.focus(window, cx));
        } else {
            self.composer_input
                .update(cx, |input, cx| input.focus(window, cx));
        }
        cx.notify();
        true
    }

    /// Cycles to the next or previous room/DM with unread messages (no-op when zero unreads).
    pub fn jump_to_unread_room(&mut self, forward: bool, cx: &mut Context<Self>) -> bool {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return false;
        }
        let Some(next_id) =
            resolve_next_unread_room_id(&self.state.rooms, &self.state.active_room_id, forward)
        else {
            return false;
        };
        self.recent_nav_history.record_room(&next_id);
        self.dispatch(CoreCommand::SelectRoom(next_id));
        cx.notify();
        true
    }

    pub fn start_keybind_recording(
        &mut self,
        action: KeybindAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.keybind_recorder.start_recording(action);
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    pub fn cancel_keybind_recording(&mut self, cx: &mut Context<Self>) {
        if self.keybind_recorder.cancel() {
            cx.notify();
        }
    }

    pub fn handle_keybind_recorder_keystroke(
        &mut self,
        ks: &gpui::Keystroke,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.keybind_recorder.is_recording() {
            return false;
        }
        match self
            .keybind_recorder
            .handle_keystroke(&mut self.keybindings, ks)
        {
            KeybindRecordOutcome::NotRecording => return false,
            KeybindRecordOutcome::IgnoredModifierOnly => return true,
            KeybindRecordOutcome::Cancelled | KeybindRecordOutcome::Conflict(_) => {}
            KeybindRecordOutcome::Bound { action, .. } => {
                self.persist_and_broadcast_keybindings(action == KeybindAction::PushToTalk, cx);
            }
        }
        cx.notify();
        true
    }

    pub fn confirm_keybind_conflict_reassign(&mut self, cx: &mut Context<Self>) {
        if let Some((target, existing, _)) = self
            .keybind_recorder
            .confirm_reassign(&mut self.keybindings)
        {
            let touched_ptt =
                target == KeybindAction::PushToTalk || existing == KeybindAction::PushToTalk;
            self.persist_and_broadcast_keybindings(touched_ptt, cx);
            cx.notify();
        }
    }

    pub fn clear_keybind_action(&mut self, action: KeybindAction, cx: &mut Context<Self>) {
        self.keybind_recorder.cancel();
        if self.keybindings.clear_binding(action) {
            self.keybind_recorder.status_notice = Some(format!("Cleared {}", action.label()));
            self.persist_and_broadcast_keybindings(action == KeybindAction::PushToTalk, cx);
            cx.notify();
        }
    }

    pub fn reset_keybindings_to_defaults(&mut self, cx: &mut Context<Self>) {
        self.keybind_recorder.clear_all();
        self.keybindings.reset_defaults();
        self.keybind_recorder.status_notice = Some("Restored default keybindings".to_owned());
        self.persist_and_broadcast_keybindings(true, cx);
        cx.notify();
    }

    pub fn toggle_keybind_global_scope(&mut self, action: KeybindAction, cx: &mut Context<Self>) {
        self.keybind_recorder.cancel();
        if let Some(enabled) = self.keybindings.toggle_global_enabled(action) {
            self.keybind_recorder.status_notice = Some(if enabled {
                format!("Enabled global hotkey for {}", action.label())
            } else {
                format!("Disabled global hotkey for {}", action.label())
            });
            self.persist_and_broadcast_keybindings(action == KeybindAction::PushToTalk, cx);
            cx.notify();
        }
    }

    pub fn configure_global_hotkeys_in_portal(&mut self) {
        self.dispatch_rtc(RtcViewCommand::ConfigureGlobalHotkeysInPortal);
    }

    pub fn apply_ptt_shortcut_from_audio_tab(&mut self, trigger: String, cx: &mut Context<Self>) {
        let trimmed = trigger.trim().to_owned();
        self.keybindings
            .sync_ptt_trigger((!trimmed.is_empty()).then_some(trimmed.as_str()));
        sync_keybindings_to_coordinator_and_popout(self.keybindings.clone(), cx);
        self.dispatch_rtc(RtcViewCommand::SetPttShortcut(trimmed));
        cx.notify();
    }

    fn persist_and_broadcast_keybindings(&mut self, sync_ptt_input: bool, cx: &mut Context<Self>) {
        if sync_ptt_input {
            let ptt_text = self
                .keybindings
                .get(KeybindAction::PushToTalk)
                .map(|c| c.to_ptt_trigger_string())
                .unwrap_or_default();
            self.ptt_shortcut_input
                .update(cx, |inp, cx| inp.set_text(ptt_text, cx));
        }
        sync_keybindings_to_coordinator_and_popout(self.keybindings.clone(), cx);
        self.dispatch_rtc(RtcViewCommand::SetKeybindings(self.keybindings.clone()));
    }

    /// Dispatches a resolved configurable in-app [`KeybindAction`] on the main shell window.
    pub fn dispatch_keybind_action(
        &mut self,
        action: KeybindAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action.is_global_eligible() {
            // Suppress duplicate in-app GPUI keydown when an active OS grab (X11/Win32) owns
            // this chord or when the global hotkey listener already triggered it within 150 ms.
            if self
                .rtc_state
                .global_hotkeys_status
                .owns_action_via_os_grab(&self.keybindings, action)
                || !super::coordinator::accept_in_app_keybind_trigger(action, cx)
            {
                return;
            }
        }
        match action {
            KeybindAction::ToggleMute => self.toggle_mic_mute_keybind(),
            KeybindAction::ToggleDeafen => self.toggle_deafen_keybind(),
            KeybindAction::DisconnectCall => self.disconnect_call_keybind(window, cx),
            KeybindAction::ToggleScreenshare => self.toggle_screenshare_keybind(window, cx),
            KeybindAction::ResetStreamZoom => {
                self.reset_zoom(cx);
            }
            KeybindAction::ToggleStreamFullscreen => {
                self.toggle_stage_fullscreen(window, cx);
            }
            KeybindAction::PushToTalk => {}
            KeybindAction::ToggleMembersPanel => {
                self.toggle_members_panel(window, cx);
            }
            KeybindAction::QuickSwitcher => {
                self.toggle_quick_jump(window, cx);
            }
            KeybindAction::FocusComposer => {
                self.focus_active_composer(window, cx);
            }
            KeybindAction::NextUnreadRoom => {
                self.jump_to_unread_room(true, cx);
            }
            KeybindAction::PrevUnreadRoom => {
                self.jump_to_unread_room(false, cx);
            }
        }
    }

    pub fn open_user_profile(
        &mut self,
        user_id: String,
        preferred_display_name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if user_id.trim().is_empty() {
            return;
        }
        self.emoji_picker.open_target = None;
        self.reaction_picker_target = None;
        self.user_profile_target = Some(UserProfileTarget::from_state(
            &self.state,
            user_id,
            preferred_display_name,
        ));
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    pub fn close_user_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.user_profile_target.take().is_some() {
            self.restore_workspace_focus(window, cx);
            cx.notify();
        }
    }

    pub fn start_verification_for_user(
        &mut self,
        user_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;
        self.verification_form.force_new_flow = true;
        self.verification_form
            .target_user_input
            .update(cx, |inp, cx| inp.set_text(user_id, cx));
        self.verification_form
            .target_device_input
            .update(cx, |inp, cx| inp.clear(cx));
        self.active_modal = Some(ActiveModal::Verification);
        self.verification_form.focus_initial(window, cx);
        cx.notify();
    }

    pub fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_modal == Some(ActiveModal::Settings) {
            self.close_modal(window, cx);
        } else {
            self.user_profile_target = None;
            self.emoji_picker.open_target = None;
            self.active_modal = Some(ActiveModal::Settings);
            if self.settings_tab == SettingsTab::Account {
                self.on_enter_account_settings_tab(cx);
            } else if self.settings_tab == SettingsTab::Security {
                self.on_enter_security_settings_tab(cx);
            } else if self.settings_tab == SettingsTab::GraphicsEncoding {
                self.refresh_active_renderer(window);
            }
            self.on_enter_settings_tab_runtime_encoders(self.settings_tab);
            self.sync_mic_meter_streaming();
            window.focus(&self.focus_handle, cx);
            cx.notify();
        }
    }

    pub fn open_settings_tab(
        &mut self,
        tab: SettingsTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;
        self.settings_tab = tab;
        self.active_modal = Some(ActiveModal::Settings);
        if tab == SettingsTab::Account {
            self.on_enter_account_settings_tab(cx);
        } else if tab == SettingsTab::Security {
            self.on_enter_security_settings_tab(cx);
        } else if tab == SettingsTab::GraphicsEncoding {
            self.refresh_active_renderer(window);
        }
        self.on_enter_settings_tab_runtime_encoders(tab);
        self.sync_mic_meter_streaming();
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// Requests the host's deferred runtime encoder probe when `tab` lists encoders.
    pub fn on_enter_settings_tab_runtime_encoders(&self, tab: SettingsTab) {
        if tab.needs_runtime_encoders() {
            self.dispatch_rtc(RtcViewCommand::ProbeRuntimeEncoders);
        }
    }

    pub fn on_enter_account_settings_tab(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        if let Some(profile) = self.state.account_profile.clone() {
            self.account_settings_form
                .hydrate_from_profile(&profile, cx);
        }
        self.dispatch(CoreCommand::FetchAccountProfile);
        self.dispatch(CoreCommand::FetchAccountDevices);
        self.dispatch(CoreCommand::FetchIgnoredUsers);
    }

    pub fn on_enter_security_settings_tab(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        self.recovery_reset_confirm.cancel();
        self.dispatch(CoreCommand::FetchEncryptionRecoveryState);
        cx.notify();
    }

    pub fn submit_own_display_name(&mut self, cx: &mut Context<Self>) {
        let raw = self
            .account_settings_form
            .display_name_input
            .read(cx)
            .text()
            .to_owned();
        if let Ok(cmd) = self
            .account_settings_form
            .profile
            .prepare_save_display_name(&raw)
        {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    fn avatar_converter_mut(&mut self, target: &AvatarTarget) -> &mut AvatarConverterState {
        match target {
            AvatarTarget::Account => &mut self.account_settings_form.avatar_converter,
            AvatarTarget::Space(_) => &mut self.space_settings_form.avatar_converter,
            AvatarTarget::Room(_) => &mut self.room_settings_form.avatar_converter,
        }
    }

    fn is_avatar_target_still_valid(&self, target: &AvatarTarget) -> bool {
        match target {
            AvatarTarget::Account => matches!(self.state.auth, AuthState::LoggedIn(_)),
            AvatarTarget::Space(space_id) => {
                self.space_settings_form.logic.space_id == *space_id
                    && self
                        .state
                        .spaces
                        .iter()
                        .any(|s| s.id == *space_id && !s.is_synthetic_dm_bucket)
            }
            AvatarTarget::Room(room_id) => {
                self.room_settings_form.logic.room_id == *room_id
                    && self
                        .state
                        .rooms
                        .iter()
                        .any(|r| r.id == *room_id && !r.is_invited)
            }
        }
    }

    pub fn pick_avatar_for_target(&mut self, target: AvatarTarget, cx: &mut Context<Self>) {
        if !self.is_avatar_target_still_valid(&target) {
            return;
        }
        let paths_rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select image or GIF for avatar".into()),
        });
        let bg = cx.background_executor().clone();

        cx.spawn(async move |this, cx| {
            let paths = match paths_rx.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) => return,
                Ok(Err(err)) => {
                    let _ = this.update(cx, |shell, cx| {
                        shell
                            .avatar_converter_mut(&target)
                            .set_error(format!("File picker failed: {err}"));
                        cx.notify();
                    });
                    return;
                }
                Err(_) => return,
            };
            let Some(raw_path) = paths.into_iter().next() else {
                return;
            };

            let read_res = bg
                .spawn(async move {
                    let normalized = ratrix_core::normalize_local_pathbuf(&raw_path)?;
                    let meta = std::fs::metadata(&normalized).map_err(|e| {
                        format!("Could not inspect `{}`: {e}", normalized.display())
                    })?;
                    if !meta.is_file() {
                        return Err(format!("`{}` is not a regular file.", normalized.display()));
                    }
                    if meta.len() == 0 {
                        return Err("Selected image file is empty (0 bytes).".to_owned());
                    }
                    if meta.len() > ratrix_core::MAX_AVATAR_INPUT_BYTES as u64 {
                        return Err(format!(
                            "Selected image exceeds the {} MiB maximum input size.",
                            ratrix_core::MAX_AVATAR_INPUT_BYTES / (1024 * 1024)
                        ));
                    }
                    let bytes = std::fs::read(&normalized)
                        .map_err(|e| format!("Could not read `{}`: {e}", normalized.display()))?;
                    let filename = normalized
                        .file_name()
                        .and_then(|n| n.to_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| normalized.display().to_string());
                    Ok::<_, String>((filename, Arc::<[u8]>::from(bytes)))
                })
                .await;

            let _ = this.update(cx, |shell, cx| {
                if !shell.is_avatar_target_still_valid(&target) {
                    return;
                }
                match read_res {
                    Ok((filename, raw_bytes)) => {
                        let conv = shell.avatar_converter_mut(&target);
                        conv.source_filename = Some(filename);
                        conv.source_bytes = Some(raw_bytes);
                        conv.error = None;
                        conv.notice = None;
                        shell.run_avatar_conversion(target, cx);
                    }
                    Err(err) => {
                        shell.avatar_converter_mut(&target).set_error(err);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn run_avatar_conversion(&mut self, target: AvatarTarget, cx: &mut Context<Self>) {
        let (raw_bytes, options, gen) = {
            let conv = self.avatar_converter_mut(&target);
            let Some(bytes) = conv.source_bytes.clone() else {
                return;
            };
            conv.generation = conv.generation.wrapping_add(1);
            conv.converting = true;
            conv.error = None;
            conv.notice = None;
            (bytes, conv.options, conv.generation)
        };
        cx.notify();

        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let result = bg
                .spawn(async move {
                    let converted = ratrix_core::convert_avatar_bytes(&raw_bytes, options)?;
                    let (square, circle) = decode_avatar_preview_pair(&converted.bytes, 128)?;
                    Ok::<_, String>((converted, square, circle))
                })
                .await;

            let _ = this.update(cx, |shell, cx| {
                if !shell.is_avatar_target_still_valid(&target) {
                    return;
                }
                if shell.avatar_converter_mut(&target).generation != gen {
                    if let Ok((_, square, circle)) = result {
                        cx.drop_image(square, None);
                        cx.drop_image(circle, None);
                    }
                    return;
                }
                match result {
                    Ok((converted, square, circle)) => {
                        shell
                            .avatar_converter_mut(&target)
                            .set_converted_result(converted, square, circle, None, cx);
                    }
                    Err(err) => {
                        shell.avatar_converter_mut(&target).set_error(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn set_avatar_converter_crop_mode(
        &mut self,
        target: AvatarTarget,
        mode: ratrix_core::AvatarCropMode,
        _window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let changed = {
            let conv = self.avatar_converter_mut(&target);
            if conv.options.crop_mode == mode {
                false
            } else {
                conv.options.crop_mode = mode;
                true
            }
        };
        if changed {
            self.run_avatar_conversion(target, cx);
        }
    }

    pub fn set_avatar_converter_preserve_animation(
        &mut self,
        target: AvatarTarget,
        preserve: bool,
        _window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let changed = {
            let conv = self.avatar_converter_mut(&target);
            if conv.options.preserve_animation == preserve {
                false
            } else {
                conv.options.preserve_animation = preserve;
                true
            }
        };
        if changed {
            self.run_avatar_conversion(target, cx);
        }
    }

    pub fn clear_avatar_converter(
        &mut self,
        target: AvatarTarget,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.avatar_converter_mut(&target).clear(window, cx);
        cx.notify();
    }

    pub fn apply_converted_avatar(&mut self, target: AvatarTarget, cx: &mut Context<Self>) {
        if !self.is_avatar_target_still_valid(&target) {
            return;
        }
        let payload = {
            let conv = self.avatar_converter_mut(&target);
            if conv.converting || conv.uploading {
                return;
            }
            let Some(converted) = conv.converted.as_ref() else {
                conv.set_error("Select and convert an image first.".to_owned());
                cx.notify();
                return;
            };
            let out = (converted.bytes.clone(), converted.mime_type.clone());
            conv.mark_uploading();
            out
        };
        let (data, mime_type) = payload;
        match target {
            AvatarTarget::Account => {
                self.account_settings_form.profile.avatar_notice = None;
                self.dispatch(CoreCommand::UpdateOwnAvatarBytes { data, mime_type });
            }
            AvatarTarget::Space(space_id) => {
                self.space_settings_form.logic.profile_error = None;
                self.space_settings_form.logic.avatar_notice = None;
                self.dispatch(CoreCommand::UpdateSpaceAvatar {
                    space_id,
                    data,
                    mime_type,
                });
            }
            AvatarTarget::Room(room_id) => {
                self.room_settings_form.logic.avatar_notice = None;
                self.dispatch(CoreCommand::UpdateRoomAvatarBytes {
                    room_id,
                    data,
                    mime_type,
                });
            }
        }
        cx.notify();
    }

    pub fn pick_own_avatar(&mut self, cx: &mut Context<Self>) {
        self.pick_avatar_for_target(AvatarTarget::Account, cx);
    }

    pub fn arm_device_revoke(
        &mut self,
        device: AccountDeviceItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.account_settings_form.clear_revoke_password(cx);
        if self
            .account_settings_form
            .device_revoke
            .arm(&device)
            .is_ok()
        {
            let focus = self
                .account_settings_form
                .revoke_password_input
                .read(cx)
                .focus_handle(cx);
            window.focus(&focus, cx);
        }
        cx.notify();
    }

    pub fn cancel_device_revoke(&mut self, cx: &mut Context<Self>) {
        self.account_settings_form.cancel_device_revoke(cx);
        cx.notify();
    }

    pub fn confirm_device_revoke(&mut self, cx: &mut Context<Self>) {
        let raw_password = self
            .account_settings_form
            .revoke_password_input
            .read(cx)
            .text()
            .to_owned();
        let res = self
            .account_settings_form
            .device_revoke
            .confirm_command(&raw_password);
        self.account_settings_form.clear_revoke_password(cx);
        if let Ok(cmd) = res {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn submit_ignore_user(&mut self, cx: &mut Context<Self>) {
        let raw = self
            .account_settings_form
            .ignore_user_input
            .read(cx)
            .text()
            .to_owned();
        match validate_ignore_user_input(&raw, self.state.auth.user_id(), &self.state.ignored_users)
        {
            Ok(user_id) => {
                self.account_settings_form
                    .ignore_user_input
                    .update(cx, |inp, cx| inp.clear(cx));
                self.account_settings_form.ignore_user_error = None;
                self.account_settings_form.ignore_user_notice =
                    Some(format!("Ignoring {user_id}."));
                self.dispatch(CoreCommand::IgnoreUser { user_id });
            }
            Err(err) => {
                self.account_settings_form.ignore_user_error = Some(err);
                self.account_settings_form.ignore_user_notice = None;
            }
        }
        cx.notify();
    }

    pub fn toggle_quick_jump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        if self.active_modal == Some(ActiveModal::QuickJump) {
            self.close_modal(window, cx);
        } else {
            self.cleanup_modal_on_close(cx);
            self.sidebar_room_context_menu = None;
            self.room_header_actions_menu = None;
            self.space_header_actions_menu = None;
            self.voice_details_popover = None;
            self.participant_mixer_popover = None;
            self.local_preview.close_context_menu();
            self.member_action_popover = None;
            self.pinned_popover = None;
            self.user_profile_target = None;
            self.emoji_picker.open_target = None;
            self.reaction_picker_target = None;
            self.active_modal = Some(ActiveModal::QuickJump);
            self.sync_mic_meter_streaming();
            self.quick_jump_selected_idx = 0;
            self.quick_jump_input.update(cx, |input, cx| {
                input.clear(cx);
                input.focus(window, cx);
            });
            cx.notify();
        }
    }

    pub fn quick_jump_live_voice_call(&self) -> Option<(&str, usize)> {
        if !self.rtc_state.connection.is_active() {
            return None;
        }
        let room_id = self.rtc_state.active_room_id.as_deref()?;
        let own_uid = self.state.auth.user_id();
        let local_name = own_uid
            .and_then(|uid| {
                self.state
                    .known_display_name_for_sender(room_id, uid)
                    .or_else(|| Some(mxid_localpart(uid).to_owned()))
            })
            .unwrap_or_else(|| "You".to_owned());
        let count = collect_call_participants(
            room_id,
            &self.rtc_state,
            own_uid,
            &local_name,
            self.mic_meter.gate_open,
        )
        .len();
        Some((room_id, count))
    }

    pub fn ranked_quick_jump_targets(&self, cx: &Context<Self>) -> Vec<QuickSwitcherItem> {
        let query = self.quick_jump_input.read(cx).text();
        rank_quick_switcher_targets(
            &self.state,
            query,
            &self.recent_nav_history,
            self.quick_jump_live_voice_call(),
        )
    }

    pub fn quick_jump_move_next(&mut self, cx: &mut Context<Self>) {
        let count = self.ranked_quick_jump_targets(cx).len();
        self.quick_jump_selected_idx =
            quick_switcher_move_next(self.quick_jump_selected_idx, count);
        cx.notify();
    }

    pub fn quick_jump_move_prev(&mut self, cx: &mut Context<Self>) {
        let count = self.ranked_quick_jump_targets(cx).len();
        self.quick_jump_selected_idx =
            quick_switcher_move_prev(self.quick_jump_selected_idx, count);
        cx.notify();
    }

    pub fn submit_quick_jump_selection(
        &mut self,
        join_voice: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let candidates = self.ranked_quick_jump_targets(cx);
        let idx = quick_switcher_clamp_index(self.quick_jump_selected_idx, candidates.len());
        if let Some(chosen) = candidates.get(idx).cloned() {
            self.activate_quick_jump_target(chosen, join_voice, window, cx);
        }
    }

    pub fn open_verification(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;
        self.active_modal = Some(ActiveModal::Verification);
        if self.state.active_verification.is_some() {
            self.verification_form.force_new_flow = false;
        } else {
            self.verification_form.focus_initial(window, cx);
        }
        cx.notify();
    }

    pub fn request_device_verification_and_open_modal(
        &mut self,
        cmd: CoreCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        self.account_settings_form.cancel_device_revoke(cx);
        self.clear_sensitive_recovery_inputs(cx);
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;
        self.verification_form.force_new_flow = false;
        let is_self_request = matches!(
            &cmd,
            CoreCommand::RequestDeviceVerification { device_id, .. }
                if device_id.trim().is_empty()
        );
        let active_non_terminal_self = self.state.active_verification.as_ref().is_some_and(|ver| {
            ver.is_self_verification
                && !matches!(
                    ver.phase,
                    VerificationPhase::Done | VerificationPhase::Cancelled { .. }
                )
        });
        if !(is_self_request && active_non_terminal_self) {
            if self.state.active_verification.as_ref().is_some_and(|ver| {
                matches!(
                    ver.phase,
                    VerificationPhase::Done | VerificationPhase::Cancelled { .. }
                )
            }) {
                self.dispatch(CoreCommand::ClearActiveVerification);
            }
            self.dispatch(cmd);
        }
        self.active_modal = Some(ActiveModal::Verification);
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    pub fn open_pack_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;
        self.pack_manager_form.validation_error = None;
        self.active_modal = Some(ActiveModal::PackManager);
        self.pack_manager_form.focus_initial(window, cx);
        cx.notify();
    }

    pub fn open_room_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;
        self.room_modal_form.reset(cx);
        self.reset_people_directory_search();
        self.active_modal = Some(ActiveModal::RoomManager);
        self.room_modal_form.focus_active_tab(window, cx);
        cx.notify();
    }

    /// Debounces live homeserver `/user_directory/search` requests across Start DM, Space Invite,
    /// and Room Create / Invite modals so typing never floods the homeserver.
    pub fn schedule_people_directory_search(&mut self, raw_query: &str, cx: &mut Context<Self>) {
        self.people_search_debounce_gen = self.people_search_debounce_gen.wrapping_add(1);
        let gen = self.people_search_debounce_gen;
        let Some(query) =
            crate::components::people_picker::should_dispatch_remote_people_search(raw_query)
        else {
            if !self.state.user_search_results.is_empty()
                || !self.state.user_search_query.is_empty()
            {
                self.dispatch(CoreCommand::SearchUsers {
                    query: String::new(),
                    limit: 0,
                });
            }
            return;
        };
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            bg.timer(std::time::Duration::from_millis(
                crate::components::people_picker::PEOPLE_SEARCH_DEBOUNCE_MS,
            ))
            .await;
            let _ = this.update(cx, |shell, cx| {
                if shell.people_search_debounce_gen != gen {
                    return;
                }
                if shell.state.user_search_query != query {
                    shell.dispatch(CoreCommand::SearchUsers {
                        query,
                        limit: ratrix_core::DEFAULT_USER_SEARCH_LIMIT,
                    });
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn reset_people_directory_search(&mut self) {
        self.people_search_debounce_gen = self.people_search_debounce_gen.wrapping_add(1);
        if !self.state.user_search_results.is_empty()
            || !self.state.user_search_query.is_empty()
            || self.state.user_search_loading
        {
            self.dispatch(CoreCommand::SearchUsers {
                query: String::new(),
                limit: 0,
            });
        }
    }

    pub fn add_room_create_invite(&mut self, user_id: String, cx: &mut Context<Self>) {
        self.room_modal_form.add_invite_user_id(user_id);
        self.room_modal_form
            .invites_input
            .update(cx, |inp, cx| inp.clear(cx));
        self.reset_people_directory_search();
        cx.notify();
    }

    pub fn remove_room_create_invite(&mut self, user_id: &str, cx: &mut Context<Self>) {
        self.room_modal_form.remove_invite_user_id(user_id);
        cx.notify();
    }

    pub fn submit_room_invite_picker_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self
            .room_modal_form
            .invites_input
            .read(cx)
            .text()
            .trim()
            .to_owned();
        if query.is_empty() {
            self.submit_create_room_form(window, cx);
            return;
        }
        if let Ok(valid_mxid) = ratrix_core::validate_matrix_user_id(&query) {
            self.add_room_create_invite(valid_mxid, cx);
            return;
        }
        let excluded: Vec<String> = self.room_modal_form.selected_invite_user_ids.clone();
        let candidates = self.state.search_known_and_directory_people(
            &query,
            excluded,
            ratrix_core::DEFAULT_PEOPLE_PICKER_LIMIT,
        );
        if let Some(first) = candidates.first() {
            self.add_room_create_invite(first.user_id.clone(), cx);
            return;
        }
        self.submit_create_room_form(window, cx);
    }

    pub fn submit_create_room_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name_raw = self
            .room_modal_form
            .room_name_input
            .read(cx)
            .text()
            .to_owned();
        let invites_raw = self
            .room_modal_form
            .invites_input
            .read(cx)
            .text()
            .to_owned();
        let (name, mut invite_user_ids) = match validate_create_room_form(&name_raw, &invites_raw) {
            Ok(valid) => valid,
            Err(err) => {
                self.room_modal_form.validation_error = Some(err);
                cx.notify();
                return;
            }
        };
        for uid in &self.room_modal_form.selected_invite_user_ids {
            if !invite_user_ids.iter().any(|existing| existing == uid) {
                invite_user_ids.push(uid.clone());
            }
        }
        let parent_space_id = self
            .state
            .active_space()
            .filter(|s| !s.is_synthetic_dm_bucket)
            .map(|s| s.id.clone());
        let encrypted = self.room_modal_form.encrypted;
        let kind = self.room_modal_form.kind;
        self.dispatch(CoreCommand::CreateRoom {
            name,
            topic: None,
            parent_space_id,
            kind,
            encrypted,
            is_direct: false,
            invite_user_ids,
        });
        self.room_modal_form.reset(cx);
        self.reset_people_directory_search();
        self.close_modal(window, cx);
    }

    pub fn submit_join_room_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self
            .room_modal_form
            .join_target_input
            .read(cx)
            .text()
            .to_owned();
        let room_id = match validate_join_room_target(&raw) {
            Ok(target) => target,
            Err(err) => {
                self.room_modal_form.validation_error = Some(err);
                cx.notify();
                return;
            }
        };
        self.dispatch(CoreCommand::JoinRoom { room_id });
        self.room_modal_form.reset(cx);
        self.close_modal(window, cx);
    }

    pub fn open_dm_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;
        self.dm_modal_form.reset(cx);
        self.reset_people_directory_search();
        self.active_modal = Some(ActiveModal::DirectMessage);
        self.dm_modal_form.focus_initial(window, cx);
        cx.notify();
    }

    pub fn submit_dm_search(&mut self, cx: &mut Context<Self>) {
        let raw = self.dm_modal_form.query_input.read(cx).text().to_owned();
        if let Ok(cmd) = self.dm_modal_form.logic.prepare_search(&raw) {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn submit_dm_direct_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.dm_modal_form.query_input.read(cx).text().to_owned();
        match self.dm_modal_form.logic.prepare_start_dm(&raw) {
            Ok(cmd) => {
                self.dispatch(cmd);
                self.dm_modal_form.reset(cx);
                self.reset_people_directory_search();
                self.close_modal(window, cx);
            }
            Err(_) => {
                cx.notify();
            }
        }
    }

    pub fn submit_dm_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.dm_modal_form.query_input.read(cx).text().to_owned();
        if ratrix_core::validate_matrix_user_id(&raw).is_err() {
            let merged = self.state.search_known_and_directory_people(
                &raw,
                std::iter::empty(),
                ratrix_core::DEFAULT_PEOPLE_PICKER_LIMIT,
            );
            if !raw.trim().is_empty() && merged.len() == 1 {
                self.start_dm_with_user_id(merged[0].user_id.clone(), window, cx);
                return;
            }
        }
        match self.dm_modal_form.logic.prepare_enter_submit(&raw) {
            Ok(cmd) => {
                let starts_dm = matches!(cmd, CoreCommand::StartDirectMessage { .. });
                self.dispatch(cmd);
                if starts_dm {
                    self.dm_modal_form.reset(cx);
                    self.reset_people_directory_search();
                    self.close_modal(window, cx);
                } else {
                    cx.notify();
                }
            }
            Err(_) => {
                cx.notify();
            }
        }
    }

    pub fn start_dm_with_user_id(
        &mut self,
        user_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.dm_modal_form.logic.prepare_start_dm(&user_id) {
            Ok(cmd) => {
                self.dispatch(cmd);
                self.dm_modal_form.reset(cx);
                self.reset_people_directory_search();
                self.close_modal(window, cx);
            }
            Err(_) => {
                cx.notify();
            }
        }
    }

    pub fn open_create_space_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;
        self.create_space_form.reset(cx);
        self.active_modal = Some(ActiveModal::CreateSpace);
        self.create_space_form.focus_initial(window, cx);
        cx.notify();
    }

    pub fn submit_create_space_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name_raw = self.create_space_form.name_input.read(cx).text().to_owned();
        let topic_raw = self
            .create_space_form
            .topic_input
            .read(cx)
            .text()
            .to_owned();
        let invites_raw = self
            .create_space_form
            .invites_input
            .read(cx)
            .text()
            .to_owned();
        match validate_create_space_form_for_user(
            &name_raw,
            &topic_raw,
            &invites_raw,
            self.state.auth.user_id(),
        ) {
            Ok(cmd) => {
                self.dispatch(cmd);
                self.close_modal(window, cx);
            }
            Err(err) => {
                self.create_space_form.logic.create_error = Some(err);
                cx.notify();
            }
        }
    }

    pub fn submit_join_space_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self
            .create_space_form
            .join_target_input
            .read(cx)
            .text()
            .to_owned();
        match validate_join_space_input(&raw) {
            Ok(validated) => {
                self.dispatch(CoreCommand::JoinRoom {
                    room_id: validated.dispatch_target,
                });
                self.close_modal(window, cx);
            }
            Err(err) => {
                self.create_space_form.logic.join_error = Some(err);
                cx.notify();
            }
        }
    }

    pub fn open_space_invite_modal(
        &mut self,
        space_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        let trimmed = space_id.trim().to_owned();
        if trimmed.is_empty() || trimmed == SYNTHETIC_DM_SPACE_ID {
            return;
        }
        let Some(space) = self
            .state
            .spaces
            .iter()
            .find(|s| s.id == trimmed && !s.is_synthetic_dm_bucket)
            .cloned()
        else {
            return;
        };
        let has_cached_members = self.state.room_members_for(&trimmed).is_some();

        self.space_header_actions_menu = None;
        self.room_header_actions_menu = None;
        self.sidebar_room_context_menu = None;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        self.local_preview.close_context_menu();
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;

        let should_fetch = self.space_invite_form.logic.open_for_space(
            trimmed.clone(),
            space.name,
            has_cached_members,
        );
        self.space_invite_form
            .search_input
            .update(cx, |input, cx| input.clear(cx));
        self.reset_people_directory_search();
        self.active_modal = Some(ActiveModal::SpaceInvite);
        self.space_invite_form.focus_search(window, cx);
        if should_fetch {
            self.dispatch(CoreCommand::FetchRoomMembers { room_id: trimmed });
        }
        cx.notify();
    }

    pub fn invite_user_to_active_space(
        &mut self,
        user_id: String,
        display_name: String,
        cx: &mut Context<Self>,
    ) {
        let space_id = self.space_invite_form.logic.space_id.clone();
        let can_invite = can_invite_to_space(self.state.room_members_for(&space_id));
        if let Ok(cmd) =
            self.space_invite_form
                .logic
                .prepare_invite(&user_id, &display_name, can_invite)
        {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn submit_space_invite_query_enter(&mut self, cx: &mut Context<Self>) {
        let space_id = self.space_invite_form.logic.space_id.clone();
        if space_id.is_empty() {
            return;
        }
        let query = self
            .space_invite_form
            .search_input
            .read(cx)
            .text()
            .to_owned();
        let space_exclusions: Vec<String> = self
            .state
            .room_members_for(&space_id)
            .map(|snap| {
                snap.members
                    .iter()
                    .filter(|m| {
                        matches!(
                            m.membership,
                            ratrix_core::RoomMemberMembership::Joined
                                | ratrix_core::RoomMemberMembership::Invited
                        )
                    })
                    .map(|m| m.user_id.clone())
                    .collect()
            })
            .unwrap_or_default();
        let excluded = ratrix_core::build_people_exclude_set(&self.state, space_exclusions.clone());
        let candidates = self.state.search_known_and_directory_people(
            &query,
            space_exclusions,
            ratrix_core::DEFAULT_PEOPLE_PICKER_LIMIT,
        );
        if let Some(mxid) =
            ratrix_core::resolve_direct_mxid_candidate(&query, &excluded, &candidates)
        {
            self.invite_user_to_active_space(mxid.clone(), mxid, cx);
            return;
        }
        if !query.trim().is_empty() && candidates.len() == 1 {
            let cand = &candidates[0];
            self.invite_user_to_active_space(cand.user_id.clone(), cand.display_name.clone(), cx);
            return;
        }
        if let Some(reason) = diagnose_space_invite_manual_query(&self.state, &space_id, &query) {
            self.space_invite_form.logic.error = Some(reason);
            cx.notify();
        } else if !query.trim().is_empty() && candidates.is_empty() {
            self.space_invite_form.logic.error =
                Some("Enter a full Matrix User ID (@user:server) to invite directly.".to_owned());
            cx.notify();
        }
    }

    pub fn open_space_settings_modal(
        &mut self,
        space_id: String,
        initial_tab: SpaceSettingsTab,
        focus_create_channel: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        let trimmed = space_id.trim().to_owned();
        if trimmed.is_empty() || trimmed == SYNTHETIC_DM_SPACE_ID {
            return;
        }
        let Some(space) = self
            .state
            .spaces
            .iter()
            .find(|s| s.id == trimmed && !s.is_synthetic_dm_bucket)
            .cloned()
        else {
            return;
        };
        let space_topic = self.state.space_topic(&trimmed).unwrap_or("").to_owned();
        let snapshot = self.state.space_settings_for(&trimmed).cloned();

        self.space_header_actions_menu = None;
        self.room_header_actions_menu = None;
        self.sidebar_room_context_menu = None;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        self.local_preview.close_context_menu();
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;

        self.space_settings_form.open_for_space(
            trimmed.clone(),
            initial_tab,
            Some(&space),
            &space_topic,
            snapshot.as_ref(),
            cx,
        );
        self.active_modal = Some(ActiveModal::SpaceSettings);
        if focus_create_channel || initial_tab == SpaceSettingsTab::Channels {
            self.space_settings_form.focus_create_channel(window, cx);
        } else {
            self.space_settings_form.focus_profile(window, cx);
        }
        self.dispatch(CoreCommand::FetchSpaceSettings {
            space_id: trimmed.clone(),
        });
        self.dispatch(CoreCommand::FetchRoomMembers { room_id: trimmed });
        cx.notify();
    }

    pub fn submit_space_settings_profile(&mut self, cx: &mut Context<Self>) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let snapshot = self.state.space_settings_for(&space_id);
        let can_edit = can_edit_space_profile(snapshot);
        let busy = is_space_settings_busy(snapshot);
        let name_raw = self
            .space_settings_form
            .name_input
            .read(cx)
            .text()
            .to_owned();
        let topic_raw = self
            .space_settings_form
            .topic_input
            .read(cx)
            .text()
            .to_owned();
        if let Ok(cmd) = self
            .space_settings_form
            .logic
            .prepare_save_profile(&name_raw, &topic_raw, can_edit, busy)
        {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn pick_space_settings_avatar(&mut self, cx: &mut Context<Self>) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let snapshot = self.state.space_settings_for(&space_id);
        if !can_edit_space_profile(snapshot)
            || space_id.is_empty()
            || space_id == SYNTHETIC_DM_SPACE_ID
        {
            return;
        }
        self.pick_avatar_for_target(AvatarTarget::Space(space_id), cx);
    }

    pub fn confirm_leave_space_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let busy = is_space_settings_busy(self.state.space_settings_for(&space_id));
        match self.space_settings_form.logic.confirm_leave_command(busy) {
            Ok(cmd) => {
                self.dispatch(cmd);
                self.close_modal(window, cx);
            }
            Err(_) => {
                cx.notify();
            }
        }
    }

    pub fn submit_space_settings_create_channel(&mut self, cx: &mut Context<Self>) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let snapshot = self.state.space_settings_for(&space_id);
        let can_manage = can_manage_space_children(snapshot);
        let busy = is_space_settings_busy(snapshot);
        let name_raw = self
            .space_settings_form
            .new_channel_name_input
            .read(cx)
            .text()
            .to_owned();
        let topic_raw = self
            .space_settings_form
            .new_channel_topic_input
            .read(cx)
            .text()
            .to_owned();
        if let Ok(cmd) = self
            .space_settings_form
            .logic
            .prepare_create_channel(&name_raw, &topic_raw, can_manage, busy)
        {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    fn joined_child_room_ids_for_space(&self, space_id: &str) -> Vec<String> {
        let space = self.state.spaces.iter().find(|s| s.id == space_id);
        self.state
            .rooms
            .iter()
            .filter(|r| {
                !r.is_direct
                    && !r.is_invited
                    && (r.space_id == space_id
                        || space.is_some_and(|s| s.child_room_ids.iter().any(|id| id == &r.id)))
            })
            .map(|r| r.id.clone())
            .collect()
    }

    pub fn set_space_settings_member_power_level(
        &mut self,
        member: RoomMemberItem,
        new_level: i64,
        cx: &mut Context<Self>,
    ) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let busy = is_space_settings_busy(self.state.space_settings_for(&space_id));
        let Some(members_snap) = self.state.room_members_for(&space_id).cloned() else {
            return;
        };
        let own_uid = self.state.auth.user_id().map(str::to_owned);
        let children = self.joined_child_room_ids_for_space(&space_id);
        if let Ok(Some(cmd)) = self
            .space_settings_form
            .logic
            .prepare_set_member_power_level(
                &members_snap,
                own_uid.as_deref(),
                &member,
                new_level,
                children,
                busy,
            )
        {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn open_space_member_custom_pl(
        &mut self,
        user_id: String,
        current_level: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.space_settings_form.logic.custom_pl_target_user_id = Some(user_id);
        self.space_settings_form.logic.members_error = None;
        let text = current_level.to_string();
        self.space_settings_form
            .custom_pl_input
            .update(cx, |inp, cx| {
                inp.set_text(text, cx);
                inp.focus(window, cx);
            });
        cx.notify();
    }

    pub fn submit_space_member_custom_pl(
        &mut self,
        member: RoomMemberItem,
        cx: &mut Context<Self>,
    ) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let busy = is_space_settings_busy(self.state.space_settings_for(&space_id));
        let raw_level = self
            .space_settings_form
            .custom_pl_input
            .read(cx)
            .text()
            .to_owned();
        let Some(members_snap) = self.state.room_members_for(&space_id).cloned() else {
            return;
        };
        let own_uid = self.state.auth.user_id().map(str::to_owned);
        let children = self.joined_child_room_ids_for_space(&space_id);
        if let Ok(Some(cmd)) = self
            .space_settings_form
            .logic
            .prepare_set_member_custom_power_level(
                &members_snap,
                own_uid.as_deref(),
                &member,
                &raw_level,
                children,
                busy,
            )
        {
            self.space_settings_form
                .custom_pl_input
                .update(cx, |inp, cx| inp.clear(cx));
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn confirm_space_settings_member_action(&mut self, cx: &mut Context<Self>) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let busy = is_space_settings_busy(self.state.space_settings_for(&space_id));
        let children = self.joined_child_room_ids_for_space(&space_id);
        if let Ok(cmds) = self
            .space_settings_form
            .logic
            .confirm_pending_member_action(children, busy)
        {
            self.space_settings_form
                .custom_pl_input
                .update(cx, |inp, cx| inp.clear(cx));
            for cmd in cmds {
                self.dispatch(cmd);
            }
        }
        cx.notify();
    }

    fn power_levels_owner_context(&self, owner: PowerLevelsEditorOwner) -> (String, i64, bool) {
        match owner {
            PowerLevelsEditorOwner::RoomSettings => {
                let room_id = self.room_settings_form.logic.room_id.clone();
                let local_pl = self
                    .state
                    .room_settings_for(&room_id)
                    .map(|s| s.local_power_level)
                    .or_else(|| {
                        self.state
                            .room_members_for(&room_id)
                            .map(|m| m.local_power_level)
                    })
                    .unwrap_or(0);
                let busy = self.state.loading_room_settings_id.as_deref() == Some(room_id.as_str());
                (room_id, local_pl, busy)
            }
            PowerLevelsEditorOwner::SpaceSettings => {
                let space_id = self.space_settings_form.logic.space_id.clone();
                let snap = self.state.space_settings_for(&space_id);
                let local_pl = snap
                    .map(|s| s.local_power_level)
                    .or_else(|| {
                        self.state
                            .room_members_for(&space_id)
                            .map(|m| m.local_power_level)
                    })
                    .unwrap_or(0);
                let busy = is_space_settings_busy(snap);
                (space_id, local_pl, busy)
            }
        }
    }

    pub fn set_power_levels_row_preset(
        &mut self,
        owner: PowerLevelsEditorOwner,
        target: PowerLevelRowTarget,
        level: i64,
        cx: &mut Context<Self>,
    ) {
        let (_, local_pl, busy) = self.power_levels_owner_context(owner);
        if busy {
            return;
        }
        match owner {
            PowerLevelsEditorOwner::RoomSettings => {
                let _ = self
                    .room_settings_form
                    .logic
                    .power_levels_editor
                    .set_row_value(target, level, local_pl);
                self.room_settings_form
                    .custom_policy_pl_input
                    .update(cx, |inp, cx| inp.clear(cx));
            }
            PowerLevelsEditorOwner::SpaceSettings => {
                let _ = self
                    .space_settings_form
                    .logic
                    .power_levels_editor
                    .set_row_value(target, level, local_pl);
                self.space_settings_form
                    .custom_policy_pl_input
                    .update(cx, |inp, cx| inp.clear(cx));
            }
        }
        cx.notify();
    }

    pub fn toggle_power_levels_announcement(
        &mut self,
        owner: PowerLevelsEditorOwner,
        cx: &mut Context<Self>,
    ) {
        let (_, local_pl, busy) = self.power_levels_owner_context(owner);
        if busy {
            return;
        }
        match owner {
            PowerLevelsEditorOwner::RoomSettings => {
                let _ = self
                    .room_settings_form
                    .logic
                    .power_levels_editor
                    .toggle_announcement_read_only(local_pl);
            }
            PowerLevelsEditorOwner::SpaceSettings => {
                let _ = self
                    .space_settings_form
                    .logic
                    .power_levels_editor
                    .toggle_announcement_read_only(local_pl);
            }
        }
        cx.notify();
    }

    pub fn open_power_levels_custom_input(
        &mut self,
        owner: PowerLevelsEditorOwner,
        target: PowerLevelRowTarget,
        current_value: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let already_open = match owner {
            PowerLevelsEditorOwner::RoomSettings => {
                self.room_settings_form
                    .logic
                    .power_levels_editor
                    .editing_custom_target
                    == Some(target)
            }
            PowerLevelsEditorOwner::SpaceSettings => {
                self.space_settings_form
                    .logic
                    .power_levels_editor
                    .editing_custom_target
                    == Some(target)
            }
        };
        if already_open {
            self.cancel_power_levels_custom_input(owner, cx);
            return;
        }
        let text = current_value.to_string();
        match owner {
            PowerLevelsEditorOwner::RoomSettings => {
                self.room_settings_form
                    .logic
                    .power_levels_editor
                    .editing_custom_target = Some(target);
                self.room_settings_form.logic.power_levels_editor.error = None;
                self.room_settings_form
                    .custom_policy_pl_input
                    .update(cx, |inp, cx| {
                        inp.set_text(text, cx);
                        inp.focus(window, cx);
                    });
            }
            PowerLevelsEditorOwner::SpaceSettings => {
                self.space_settings_form
                    .logic
                    .power_levels_editor
                    .editing_custom_target = Some(target);
                self.space_settings_form.logic.power_levels_editor.error = None;
                self.space_settings_form
                    .custom_policy_pl_input
                    .update(cx, |inp, cx| {
                        inp.set_text(text, cx);
                        inp.focus(window, cx);
                    });
            }
        }
        cx.notify();
    }

    pub fn submit_power_levels_custom_input(
        &mut self,
        owner: PowerLevelsEditorOwner,
        cx: &mut Context<Self>,
    ) {
        let (_, local_pl, busy) = self.power_levels_owner_context(owner);
        if busy {
            return;
        }
        match owner {
            PowerLevelsEditorOwner::RoomSettings => {
                let Some(target) = self
                    .room_settings_form
                    .logic
                    .power_levels_editor
                    .editing_custom_target
                else {
                    return;
                };
                let raw = self
                    .room_settings_form
                    .custom_policy_pl_input
                    .read(cx)
                    .text()
                    .to_owned();
                if self
                    .room_settings_form
                    .logic
                    .power_levels_editor
                    .apply_custom_value(target, &raw, local_pl)
                    .is_ok()
                {
                    self.room_settings_form
                        .custom_policy_pl_input
                        .update(cx, |inp, cx| inp.clear(cx));
                }
            }
            PowerLevelsEditorOwner::SpaceSettings => {
                let Some(target) = self
                    .space_settings_form
                    .logic
                    .power_levels_editor
                    .editing_custom_target
                else {
                    return;
                };
                let raw = self
                    .space_settings_form
                    .custom_policy_pl_input
                    .read(cx)
                    .text()
                    .to_owned();
                if self
                    .space_settings_form
                    .logic
                    .power_levels_editor
                    .apply_custom_value(target, &raw, local_pl)
                    .is_ok()
                {
                    self.space_settings_form
                        .custom_policy_pl_input
                        .update(cx, |inp, cx| inp.clear(cx));
                }
            }
        }
        cx.notify();
    }

    pub fn cancel_power_levels_custom_input(
        &mut self,
        owner: PowerLevelsEditorOwner,
        cx: &mut Context<Self>,
    ) {
        match owner {
            PowerLevelsEditorOwner::RoomSettings => {
                self.room_settings_form
                    .logic
                    .power_levels_editor
                    .editing_custom_target = None;
                self.room_settings_form.logic.power_levels_editor.error = None;
                self.room_settings_form
                    .custom_policy_pl_input
                    .update(cx, |inp, cx| inp.clear(cx));
            }
            PowerLevelsEditorOwner::SpaceSettings => {
                self.space_settings_form
                    .logic
                    .power_levels_editor
                    .editing_custom_target = None;
                self.space_settings_form.logic.power_levels_editor.error = None;
                self.space_settings_form
                    .custom_policy_pl_input
                    .update(cx, |inp, cx| inp.clear(cx));
            }
        }
        cx.notify();
    }

    pub fn reset_power_levels_editor(
        &mut self,
        owner: PowerLevelsEditorOwner,
        cx: &mut Context<Self>,
    ) {
        match owner {
            PowerLevelsEditorOwner::RoomSettings => {
                self.room_settings_form
                    .logic
                    .power_levels_editor
                    .revert_to_baseline();
                self.room_settings_form
                    .custom_policy_pl_input
                    .update(cx, |inp, cx| inp.clear(cx));
            }
            PowerLevelsEditorOwner::SpaceSettings => {
                self.space_settings_form
                    .logic
                    .power_levels_editor
                    .revert_to_baseline();
                self.space_settings_form
                    .custom_policy_pl_input
                    .update(cx, |inp, cx| inp.clear(cx));
            }
        }
        cx.notify();
    }

    pub fn submit_power_levels_policy(
        &mut self,
        owner: PowerLevelsEditorOwner,
        cx: &mut Context<Self>,
    ) {
        let (room_id, local_pl, busy) = self.power_levels_owner_context(owner);
        let res = match owner {
            PowerLevelsEditorOwner::RoomSettings => self
                .room_settings_form
                .logic
                .power_levels_editor
                .prepare_save_command(&room_id, local_pl, busy),
            PowerLevelsEditorOwner::SpaceSettings => self
                .space_settings_form
                .logic
                .power_levels_editor
                .prepare_save_command(&room_id, local_pl, busy),
        };
        if let Ok(cmd) = res {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn dispatch_space_add_existing_room(&mut self, room_id: String, cx: &mut Context<Self>) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let snapshot = self.state.space_settings_for(&space_id).cloned();
        let can_manage = can_manage_space_children(snapshot.as_ref());
        let busy = is_space_settings_busy(snapshot.as_ref());
        let children = snapshot
            .as_ref()
            .map(|s| s.children.as_slice())
            .unwrap_or(&[]);
        if let Ok(cmd) = self.space_settings_form.logic.prepare_add_existing_room(
            &room_id,
            &self.state.spaces,
            children,
            can_manage,
            busy,
        ) {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn submit_space_settings_add_raw_room(&mut self, cx: &mut Context<Self>) {
        let raw_id = self
            .space_settings_form
            .add_room_id_input
            .read(cx)
            .text()
            .to_owned();
        let space_id = self.space_settings_form.logic.space_id.clone();
        let snapshot = self.state.space_settings_for(&space_id).cloned();
        let can_manage = can_manage_space_children(snapshot.as_ref());
        let busy = is_space_settings_busy(snapshot.as_ref());
        let children = snapshot
            .as_ref()
            .map(|s| s.children.as_slice())
            .unwrap_or(&[]);
        if let Ok(cmd) = self.space_settings_form.logic.prepare_add_existing_room(
            &raw_id,
            &self.state.spaces,
            children,
            can_manage,
            busy,
        ) {
            self.space_settings_form
                .add_room_id_input
                .update(cx, |inp, cx| inp.clear(cx));
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn dispatch_space_reorder_child(&mut self, child_room_id: String, new_index: usize) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let snapshot = self.state.space_settings_for(&space_id);
        if !can_manage_space_children(snapshot) {
            return;
        }
        self.dispatch(CoreCommand::ReorderSpaceChild {
            space_id,
            child_room_id,
            new_index,
        });
    }

    pub fn dispatch_space_toggle_child_suggested(
        &mut self,
        child_room_id: String,
        suggested: bool,
    ) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let snapshot = self.state.space_settings_for(&space_id);
        if !can_manage_space_children(snapshot) {
            return;
        }
        self.dispatch(CoreCommand::SetSpaceChildSuggested {
            space_id,
            child_room_id,
            suggested,
        });
    }

    pub fn confirm_space_remove_child(&mut self, cx: &mut Context<Self>) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let snapshot = self.state.space_settings_for(&space_id);
        let can_manage = can_manage_space_children(snapshot);
        let busy = is_space_settings_busy(snapshot);
        if let Ok(cmd) = self
            .space_settings_form
            .logic
            .confirm_remove_child_command(can_manage, busy)
        {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn open_room_settings_modal(
        &mut self,
        room_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        let trimmed = room_id.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        let Some(room) = self
            .state
            .rooms
            .iter()
            .find(|r| r.id == trimmed && !r.is_invited)
            .cloned()
        else {
            return;
        };

        self.room_header_actions_menu = None;
        self.sidebar_room_context_menu = None;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        self.local_preview.close_context_menu();
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;

        let snapshot = self.state.room_settings_for(&trimmed).cloned();
        self.room_settings_form.open_for_room(
            trimmed.clone(),
            Some(&room),
            snapshot.as_ref(),
            &self.state.spaces,
            cx,
        );
        self.active_modal = Some(ActiveModal::RoomSettings);
        self.room_settings_form.focus_initial(window, cx);
        self.dispatch(CoreCommand::FetchRoomSettings {
            room_id: trimmed.clone(),
        });
        self.dispatch(CoreCommand::FetchRoomNotificationMode {
            room_id: trimmed.clone(),
        });
        if self.state.room_members_for(&trimmed).is_none() {
            self.dispatch(CoreCommand::FetchRoomMembers { room_id: trimmed });
        }
        cx.notify();
    }

    pub fn submit_room_settings_profile(&mut self, cx: &mut Context<Self>) {
        let name_raw = self
            .room_settings_form
            .name_input
            .read(cx)
            .text()
            .to_owned();
        let topic_raw = self
            .room_settings_form
            .topic_input
            .read(cx)
            .text()
            .to_owned();
        if let Ok(cmd) = self
            .room_settings_form
            .logic
            .prepare_save_profile(&name_raw, &topic_raw)
        {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn pick_room_avatar(&mut self, cx: &mut Context<Self>) {
        let room_id = self.room_settings_form.logic.room_id.clone();
        if room_id.trim().is_empty() {
            return;
        }
        self.pick_avatar_for_target(AvatarTarget::Room(room_id), cx);
    }

    pub fn submit_room_settings_join_rule(&mut self, cx: &mut Context<Self>) {
        let fallback_raw = self
            .room_settings_form
            .restricted_space_input
            .read(cx)
            .text()
            .to_owned();
        let room_id = self.room_settings_form.logic.room_id.clone();
        let snapshot = self.state.room_settings_for(&room_id).cloned();
        if let Ok(cmd) = self
            .room_settings_form
            .logic
            .prepare_apply_join_rule(&fallback_raw, snapshot.as_ref())
        {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn submit_room_settings_history_visibility(
        &mut self,
        history_visibility: ratrix_core::RoomHistoryVisibility,
        cx: &mut Context<Self>,
    ) {
        let room_id = self.room_settings_form.logic.room_id.clone();
        let can_edit = self
            .state
            .room_settings_for(&room_id)
            .is_some_and(|s| s.permissions.can_edit_history_visibility);
        if let Ok(cmd) = self
            .room_settings_form
            .logic
            .prepare_update_history_visibility(history_visibility, can_edit)
        {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn submit_room_settings_guest_access(
        &mut self,
        guest_access: bool,
        cx: &mut Context<Self>,
    ) {
        let room_id = self.room_settings_form.logic.room_id.clone();
        let can_edit = self
            .state
            .room_settings_for(&room_id)
            .is_some_and(|s| s.permissions.can_edit_guest_access);
        if let Ok(cmd) = self
            .room_settings_form
            .logic
            .prepare_update_guest_access(guest_access, can_edit)
        {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn submit_room_settings_server_acl(&mut self, cx: &mut Context<Self>) {
        let room_id = self.room_settings_form.logic.room_id.clone();
        let can_edit = self
            .state
            .room_settings_for(&room_id)
            .is_some_and(|s| s.permissions.can_edit_server_acl);
        let own_user_id = self.state.auth.user_id().map(str::to_owned);
        let allow_raw = self
            .room_settings_form
            .acl_allow_input
            .read(cx)
            .text()
            .to_owned();
        let deny_raw = self
            .room_settings_form
            .acl_deny_input
            .read(cx)
            .text()
            .to_owned();
        if let Ok(cmd) = self.room_settings_form.logic.prepare_apply_server_acl(
            &allow_raw,
            &deny_raw,
            own_user_id.as_deref(),
            can_edit,
        ) {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn submit_space_settings_join_rule(
        &mut self,
        join_rule: ratrix_core::RoomJoinRuleMode,
        cx: &mut Context<Self>,
    ) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let snapshot = self.state.space_settings_for(&space_id).cloned();
        let busy = is_space_settings_busy(snapshot.as_ref());
        if let Ok(cmd) = self.space_settings_form.logic.prepare_update_join_rule(
            join_rule,
            snapshot.as_ref(),
            busy,
        ) {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn submit_space_settings_history_visibility(
        &mut self,
        history_visibility: ratrix_core::RoomHistoryVisibility,
        cx: &mut Context<Self>,
    ) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let snapshot = self.state.space_settings_for(&space_id);
        let busy = is_space_settings_busy(snapshot);
        if busy || !snapshot.is_some_and(|s| s.can_edit_history_visibility) {
            return;
        }
        self.dispatch(CoreCommand::UpdateRoomHistoryVisibility {
            room_id: space_id,
            history_visibility,
        });
        cx.notify();
    }

    pub fn submit_space_settings_guest_access(
        &mut self,
        guest_access: bool,
        cx: &mut Context<Self>,
    ) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let snapshot = self.state.space_settings_for(&space_id);
        let busy = is_space_settings_busy(snapshot);
        if busy || !snapshot.is_some_and(|s| s.can_edit_guest_access) {
            return;
        }
        self.dispatch(CoreCommand::UpdateRoomGuestAccess {
            room_id: space_id,
            guest_access,
        });
        cx.notify();
    }

    pub fn submit_space_settings_server_acl(&mut self, cx: &mut Context<Self>) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let snapshot = self.state.space_settings_for(&space_id);
        let busy = is_space_settings_busy(snapshot);
        let can_edit = snapshot.is_some_and(|s| s.can_edit_server_acl);
        let own_user_id = self.state.auth.user_id().map(str::to_owned);
        let allow_raw = self
            .space_settings_form
            .acl_allow_input
            .read(cx)
            .text()
            .to_owned();
        let deny_raw = self
            .space_settings_form
            .acl_deny_input
            .read(cx)
            .text()
            .to_owned();
        if let Ok(cmd) = self.space_settings_form.logic.prepare_apply_server_acl(
            &allow_raw,
            &deny_raw,
            own_user_id.as_deref(),
            can_edit,
            busy,
        ) {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn submit_room_settings_add_alias(&mut self, cx: &mut Context<Self>) {
        let alias_raw = self
            .room_settings_form
            .alias_input
            .read(cx)
            .text()
            .to_owned();
        if let Ok(cmd) = self.room_settings_form.logic.prepare_add_alias(&alias_raw) {
            self.room_settings_form
                .alias_input
                .update(cx, |inp, cx| inp.clear(cx));
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn dispatch_room_alias_action(&mut self, action: RoomAliasAction, cx: &mut Context<Self>) {
        let room_id = self.room_settings_form.logic.room_id.clone();
        if room_id.trim().is_empty() {
            return;
        }
        self.room_settings_form.logic.alias_error = None;
        self.room_settings_form.logic.alias_notice = Some("Room alias update sent.".to_owned());
        self.dispatch(CoreCommand::ManageRoomAlias { room_id, action });
        cx.notify();
    }

    pub fn request_room_settings_enable_e2ee(&mut self, cx: &mut Context<Self>) {
        let room_id = self.room_settings_form.logic.room_id.clone();
        let snapshot = self.state.room_settings_for(&room_id);
        let is_encrypted = snapshot.is_some_and(|s| s.is_encrypted);
        let can_enable = snapshot.is_some_and(|s| s.permissions.can_enable_encryption);
        let _ = self
            .room_settings_form
            .logic
            .request_enable_e2ee_confirmation(is_encrypted, can_enable);
        cx.notify();
    }

    pub fn confirm_room_settings_enable_e2ee(&mut self, cx: &mut Context<Self>) {
        let room_id = self.room_settings_form.logic.room_id.clone();
        let snapshot = self.state.room_settings_for(&room_id);
        let is_encrypted = snapshot.is_some_and(|s| s.is_encrypted);
        let can_enable = snapshot.is_some_and(|s| s.permissions.can_enable_encryption);
        if let Ok(cmd) = self
            .room_settings_form
            .logic
            .confirm_enable_e2ee_command(is_encrypted, can_enable)
        {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn confirm_leave_room_from_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Ok(cmd) = self.room_settings_form.logic.confirm_leave_command() {
            self.dispatch(cmd);
            self.close_modal(window, cx);
        } else {
            cx.notify();
        }
    }

    pub fn toggle_emoji_picker(
        &mut self,
        target: PickerTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        if self.emoji_picker.open_target == Some(target) {
            self.close_emoji_picker(window, cx);
        } else {
            self.emoji_picker.open_target = Some(target);
            self.emoji_picker.filter_input.update(cx, |input, cx| {
                input.clear(cx);
                input.focus(window, cx);
            });
            cx.notify();
        }
    }

    pub fn close_emoji_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(target) = self.emoji_picker.open_target.take() {
            match target {
                PickerTarget::Main => self
                    .composer_input
                    .update(cx, |input, cx| input.focus(window, cx)),
                PickerTarget::Thread => self
                    .thread_composer_input
                    .update(cx, |input, cx| input.focus(window, cx)),
            }
            cx.notify();
        }
    }

    pub(super) fn cleanup_modal_on_close(&mut self, cx: &mut Context<Self>) {
        match self.active_modal {
            Some(ActiveModal::Settings) => {
                if self.mic_meter.testing_idle_mic || self.rtc_state.local_testing_mic {
                    self.dispatch_rtc(RtcViewCommand::SetIdleMicTest(false));
                }
                self.keybind_recorder.clear_all();
                self.clear_sensitive_recovery_inputs(cx);
                self.dispatch(CoreCommand::ClearRoomKeyBackupStatus);
                self.account_settings_form.reset(cx);
            }
            Some(ActiveModal::CreateSpace) => {
                self.create_space_form.reset(cx);
            }
            Some(ActiveModal::RoomManager) => {
                self.public_rooms_debounce_gen = self.public_rooms_debounce_gen.wrapping_add(1);
                self.room_modal_form.reset(cx);
                self.dispatch(CoreCommand::ClearPublicRooms);
            }
            Some(ActiveModal::ForwardMessage) => {
                self.forward_modal_form.reset(cx);
                self.dispatch(CoreCommand::ClearForwardState);
            }
            Some(ActiveModal::DirectMessage) => {
                self.dm_modal_form.reset(cx);
            }
            Some(ActiveModal::SpaceInvite) => {
                self.space_invite_form.reset(cx);
            }
            Some(ActiveModal::SpaceSettings) => {
                self.space_settings_form.reset(cx);
            }
            Some(ActiveModal::RoomSettings) => {
                self.room_settings_form.reset(cx);
            }
            Some(ActiveModal::PackManager) => {
                self.pack_manager_form.clear_staged_file(None, cx);
            }
            Some(ActiveModal::Verification)
                if self.state.active_verification.as_ref().is_some_and(|v| {
                    matches!(
                        v.phase,
                        VerificationPhase::Done | VerificationPhase::Cancelled { .. }
                    )
                }) =>
            {
                self.dispatch(CoreCommand::ClearActiveVerification);
            }
            Some(ActiveModal::WhatsNew) => {
                if let Some((notes, true)) = self.whats_new_modal.take() {
                    self.send_update_command(UpdateUiCommand::MarkWhatsNewSeen {
                        version: notes.version,
                    });
                }
            }
            _ => {}
        }
    }

    pub fn open_whats_new_modal(&mut self, cx: &mut Context<Self>) {
        let manifest = crate::whats_new::load_embedded_whats_new_manifest();
        if let Some(notes) = crate::whats_new::resolve_whats_new_for_review(
            &manifest,
            &self.toasts_and_updates.update_status.current_version,
            crate::whats_new::PlatformTarget::current(),
        ) {
            self.whats_new_modal = Some((notes, false));
            self.active_modal = Some(ActiveModal::WhatsNew);
            self.sync_mic_meter_streaming();
            cx.notify();
        }
    }

    pub fn close_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cleanup_modal_on_close(cx);
        let had_modal = self.active_modal.take().is_some();
        self.sync_mic_meter_streaming();
        if had_modal {
            self.sync_fullscreen_chrome_timer(cx);
            self.restore_workspace_focus(window, cx);
            cx.notify();
        }
    }

    pub fn handle_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.quick_share_modal_open {
            self.close_quick_share_config_modal(cx);
            return;
        }
        if self.rtc_state.pending_takeover_prompt.is_some() {
            self.cancel_takeover_call(cx);
            self.restore_workspace_focus(window, cx);
            return;
        }
        if self.active_modal == Some(ActiveModal::RoomSettings)
            && self
                .room_settings_form
                .logic
                .power_levels_editor
                .editing_custom_target
                .is_some()
        {
            self.cancel_power_levels_custom_input(PowerLevelsEditorOwner::RoomSettings, cx);
            return;
        }
        if self.active_modal == Some(ActiveModal::SpaceSettings)
            && self
                .space_settings_form
                .logic
                .power_levels_editor
                .editing_custom_target
                .is_some()
        {
            self.cancel_power_levels_custom_input(PowerLevelsEditorOwner::SpaceSettings, cx);
            return;
        }
        let autocomplete_open = self
            .active_autocomplete_candidates(PickerTarget::Main, cx)
            .is_some_and(|(_, c)| !c.is_empty())
            || self
                .active_autocomplete_candidates(PickerTarget::Thread, cx)
                .is_some_and(|(_, c)| !c.is_empty())
            || self
                .active_mention_autocomplete_candidates(PickerTarget::Main, cx)
                .is_some_and(|(_, c)| !c.is_empty())
            || self
                .active_mention_autocomplete_candidates(PickerTarget::Thread, cx)
                .is_some_and(|(_, c)| !c.is_empty());

        let ctx = EscapeContext {
            lightbox_open: self.lightbox.is_some(),
            voice_note_recording_active: self.voice_note_recorder.is_recording(),
            sidebar_room_context_menu_open: self.sidebar_room_context_menu.is_some(),
            room_header_actions_menu_open: self.room_header_actions_menu.is_some(),
            space_header_actions_menu_open: self.space_header_actions_menu.is_some(),
            voice_details_popover_open: self.voice_details_popover.is_some(),
            profile_popover_open: self.profile_popover.is_some(),
            participant_mixer_popover_open: self.participant_mixer_popover.is_some(),
            preview_context_menu_open: self.local_preview.context_menu_pos.is_some(),
            remote_stream_context_menu_open: self.remote_stream_context_menu.is_some(),
            member_moderation_confirm_open: self.member_action_popover.as_ref().is_some_and(|p| {
                p.pending_moderation.is_some()
                    || p.pending_bulk_redact_confirm
                    || p.pending_self_demote_level.is_some()
                    || p.editing_custom_pl
            }),
            member_action_popover_open: self.member_action_popover.is_some(),
            pinned_popover_open: self.pinned_popover.is_some(),
            user_profile_open: self.user_profile_target.is_some(),
            account_device_revoke_confirm_open: self.active_modal == Some(ActiveModal::Settings)
                && self.settings_tab == SettingsTab::Account
                && self.account_settings_form.device_revoke.is_armed(),
            keybind_recorder_active: self.active_modal == Some(ActiveModal::Settings)
                && self.settings_tab == SettingsTab::Keybindings
                && (self.keybind_recorder.is_recording()
                    || self.keybind_recorder.pending_conflict.is_some()),
            has_modal: self.active_modal.is_some(),
            encoder_rack_open: self.encoder_rack_open,
            stage_fullscreen: self.stage_fullscreen,
            emoji_picker_open: self.emoji_picker.open_target.is_some(),
            reaction_picker_open: self.reaction_picker_target.is_some(),
            autocomplete_open,
            inline_edit_open: self.inline_edit_target.is_some(),
            pending_redact_open: self.pending_redact_target.is_some(),
            reply_target_open: self.state.active_reply_to_id.is_some(),
            members_invite_bar_open: self.members_invite_open,
            thread_drawer_open: self.state.active_thread_root_id.is_some(),
            members_panel_open: self.members_panel_open,
            search_panel_open: self.search_panel_open,
        };

        let Some(action) = resolve_escape_action(&ctx) else {
            return;
        };

        match action {
            EscapeAction::CloseLightbox => {
                self.close_lightbox(Some(window), cx);
            }
            EscapeAction::CancelVoiceNoteRecording => {
                self.cancel_voice_note_recording(cx);
                self.restore_workspace_focus(window, cx);
            }
            EscapeAction::CloseSidebarRoomContextMenu => self.close_sidebar_room_context_menu(cx),
            EscapeAction::CloseRoomHeaderActionsMenu => self.close_room_header_actions_menu(cx),
            EscapeAction::CloseSpaceHeaderActionsMenu => self.close_space_header_actions_menu(cx),
            EscapeAction::CloseVoiceDetailsPopover => self.close_voice_details_popover(cx),
            EscapeAction::CloseProfilePopover => self.close_profile_popover(cx),
            EscapeAction::CloseParticipantMixerPopover => self.close_participant_volume_mixer(cx),
            EscapeAction::ClosePreviewContextMenu => self.close_local_preview_context_menu(cx),
            EscapeAction::CloseRemoteStreamContextMenu => {
                self.close_remote_stream_context_menu(cx);
            }
            EscapeAction::CancelMemberModeration => self.cancel_member_moderation(cx),
            EscapeAction::CloseMemberActionPopover => self.close_member_action_popover(cx),
            EscapeAction::ClosePinnedPopover => self.close_pinned_popover(cx),
            EscapeAction::CloseUserProfile => self.close_user_profile(window, cx),
            EscapeAction::CancelAccountDeviceRevoke => self.cancel_device_revoke(cx),
            EscapeAction::CancelKeybindRecording => self.cancel_keybind_recording(cx),
            EscapeAction::CloseModal => self.close_modal(window, cx),
            EscapeAction::CollapseCallRack => {
                self.close_encoder_rack(cx);
            }
            EscapeAction::ExitStageFullscreen => {
                self.set_stage_fullscreen(false, window, cx);
            }
            EscapeAction::CloseEmojiPicker => self.close_emoji_picker(window, cx),
            EscapeAction::CloseReactionPicker => {
                self.reaction_picker_target = None;
                self.reaction_picker_filter
                    .update(cx, |inp, cx| inp.clear(cx));
                self.sync_timeline_lists();
                self.restore_workspace_focus(window, cx);
                cx.notify();
            }
            EscapeAction::DismissAutocomplete => {
                let _ = self.dismiss_active_autocomplete(PickerTarget::Main, cx)
                    || self.dismiss_active_autocomplete(PickerTarget::Thread, cx)
                    || self.dismiss_active_mention_autocomplete(PickerTarget::Main, cx)
                    || self.dismiss_active_mention_autocomplete(PickerTarget::Thread, cx);
            }
            EscapeAction::CancelInlineEdit => {
                self.inline_edit_target = None;
                self.inline_edit_input.update(cx, |inp, cx| inp.clear(cx));
                self.sync_timeline_lists();
                self.restore_workspace_focus(window, cx);
                cx.notify();
            }
            EscapeAction::CancelPendingRedact => {
                self.pending_redact_target = None;
                self.sync_timeline_lists();
                cx.notify();
            }
            EscapeAction::ClearReplyTarget => {
                self.set_main_reply_target(None, cx);
                self.restore_workspace_focus(window, cx);
            }
            EscapeAction::CloseMembersInviteBar => {
                self.close_members_invite_bar(cx);
                self.restore_workspace_focus(window, cx);
            }
            EscapeAction::CloseThreadDrawer => {
                self.dispatch(CoreCommand::SelectThread(None));
                self.composer_input
                    .update(cx, |input, cx| input.focus(window, cx));
            }
            EscapeAction::CloseMembersPanel => {
                self.close_members_panel(cx);
                self.restore_workspace_focus(window, cx);
            }
            EscapeAction::CloseSearchPanel => {
                self.close_search_panel(cx);
                self.restore_workspace_focus(window, cx);
            }
        }
    }

    pub fn quit_application(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.flush_main_room_draft();
        self.cancel_main_room_draft();
        self.clear_gpu_resources(Some(window), cx);
        let _ = close_popout_window_internally(cx);
        self.popped_out_stream_key = None;
        if self.active_ringtone.take().is_some() {
            self.dispatch_desktop(DesktopCommand::StopRingtone);
        }
        if cx.has_global::<ForegroundCoordinator>() {
            dispatch_app_quit_shutdown(cx);
        } else {
            self.dispatch_rtc(RtcViewCommand::Shutdown);
            cx.quit();
        }
    }

    pub fn open_account_recovery_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_tab = SettingsTab::Security;
        self.active_modal = Some(ActiveModal::Settings);
        self.sync_mic_meter_streaming();
        self.on_enter_security_settings_tab(cx);
        let focus = self.recovery_key_input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    pub fn submit_recover_with_key(&mut self, cx: &mut Context<Self>) {
        let key_raw = self.recovery_key_input.read(cx).text().trim().to_owned();
        self.recovery_key_revealed = false;
        self.recovery_reset_confirm.cancel();
        self.recovery_key_input.update(cx, |inp, cx| {
            inp.set_masked(true, cx);
            inp.clear(cx);
        });
        if key_raw.is_empty() {
            cx.notify();
            return;
        }
        self.dispatch(CoreCommand::RecoverWithKey {
            recovery_key: RedactedSecret::new(key_raw),
        });
        cx.notify();
    }

    pub fn confirm_reset_recovery_key(&mut self, cx: &mut Context<Self>) {
        if let Some(cmd) = self
            .recovery_reset_confirm
            .confirm(self.state.recovery_status.busy)
        {
            self.dispatch(cmd);
            cx.notify();
        }
    }

    pub fn clear_generated_recovery_key(&mut self, cx: &mut Context<Self>) {
        self.dispatch(CoreCommand::ClearGeneratedRecoveryKey);
        cx.notify();
    }

    pub fn handle_recovery_key_generated(
        &mut self,
        _recovery_key: SecretString,
        cx: &mut Context<Self>,
    ) {
        self.settings_tab = SettingsTab::Security;
        self.active_modal = Some(ActiveModal::Settings);
        self.sync_mic_meter_streaming();
        cx.notify();
    }

    pub fn wipe_private_cache(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.private_image_assets.clear_all(Some(window), cx);
        self.sync_timeline_lists();
        self.dispatch(CoreCommand::WipePrivateCache);
        cx.notify();
    }

    pub fn submit_start_verification(&mut self, cx: &mut Context<Self>) {
        let raw_user = self
            .verification_form
            .target_user_input
            .read(cx)
            .text()
            .trim()
            .to_owned();
        let target_user = if raw_user.is_empty() {
            match self.state.auth.user_id() {
                Some(me) => me.to_owned(),
                None => return,
            }
        } else {
            raw_user
        };
        let target_device = self
            .verification_form
            .target_device_input
            .read(cx)
            .text()
            .trim()
            .to_owned();

        self.verification_form.force_new_flow = false;
        self.dispatch(CoreCommand::RequestDeviceVerification {
            user_id: target_user,
            device_id: target_device,
        });
        cx.notify();
    }

    pub fn open_forward_modal(
        &mut self,
        target: crate::modals::forward_modal::ForwardMessageTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cleanup_modal_on_close(cx);
        self.dispatch(CoreCommand::ClearForwardState);
        self.forward_modal_form.open_for(target, cx);
        self.active_modal = Some(ActiveModal::ForwardMessage);
        self.forward_modal_form.focus_filter(window, cx);
        cx.notify();
    }

    pub fn open_explore_public_rooms_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.room_modal_form.tab = crate::modals::room_modal::RoomModalTab::Explore;
        self.room_modal_form.validation_error = None;
        self.room_modal_form.focus_active_tab(window, cx);
        if self.state.public_rooms.rooms.is_empty() && !self.state.public_rooms.loading {
            self.fetch_public_rooms_now(None, cx);
        }
        cx.notify();
    }

    pub fn schedule_public_rooms_search(&mut self, cx: &mut Context<Self>) {
        self.public_rooms_debounce_gen = self.public_rooms_debounce_gen.wrapping_add(1);
        let gen = self.public_rooms_debounce_gen;
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            bg.timer(std::time::Duration::from_millis(
                crate::modals::room_modal::PUBLIC_ROOMS_SEARCH_DEBOUNCE_MS,
            ))
            .await;
            let _ = this.update(cx, |shell, cx| {
                if shell.public_rooms_debounce_gen != gen {
                    return;
                }
                if shell.active_modal != Some(ActiveModal::RoomManager)
                    || shell.room_modal_form.tab != crate::modals::room_modal::RoomModalTab::Explore
                {
                    return;
                }
                shell.fetch_public_rooms_now(None, cx);
            });
        })
        .detach();
    }

    pub fn fetch_public_rooms_now(&mut self, since: Option<String>, cx: &mut Context<Self>) {
        self.public_rooms_debounce_gen = self.public_rooms_debounce_gen.wrapping_add(1);
        let server_raw = self
            .room_modal_form
            .explore_server_input
            .read(cx)
            .text()
            .to_owned();
        let search_raw = self
            .room_modal_form
            .explore_search_input
            .read(cx)
            .text()
            .to_owned();
        self.dispatch(crate::modals::room_modal::build_public_rooms_fetch_command(
            &server_raw,
            &search_raw,
            since,
        ));
        cx.notify();
    }

    pub fn prompt_export_room_keys_path(&mut self, cx: &mut Context<Self>) {
        let default_dir = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let save_rx = cx.prompt_for_new_path(&default_dir, Some("ratrix-room-keys.txt"));
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(path))) = save_rx.await {
                let _ = this.update(cx, |shell, cx| {
                    shell.room_key_backup_form.export_path = Some(path);
                    shell.room_key_backup_form.local_validation_error = None;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub fn prompt_import_room_keys_path(&mut self, cx: &mut Context<Self>) {
        let paths_rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select Matrix Room Keys Backup".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(mut paths))) = paths_rx.await {
                if let Some(path) = paths.pop() {
                    let _ = this.update(cx, |shell, cx| {
                        shell.room_key_backup_form.import_path = Some(path);
                        shell.room_key_backup_form.local_validation_error = None;
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    pub fn submit_export_room_keys(&mut self, cx: &mut Context<Self>) {
        if self.state.room_key_backup.busy {
            return;
        }
        let path = self.room_key_backup_form.export_path.clone();
        let passphrase = self
            .room_key_backup_form
            .export_passphrase_input
            .read(cx)
            .text()
            .to_owned();
        let confirm = self
            .room_key_backup_form
            .export_confirm_input
            .read(cx)
            .text()
            .to_owned();
        if let Err(err) = crate::modals::settings_modal::validate_export_key_form(
            path.as_deref(),
            &passphrase,
            &confirm,
        ) {
            self.room_key_backup_form.local_validation_error = Some(err);
            cx.notify();
            return;
        }
        let Some(export_path) = path else {
            return;
        };
        self.room_key_backup_form.local_validation_error = None;
        self.room_key_backup_form
            .export_passphrase_input
            .update(cx, |inp, cx| {
                inp.set_masked(true, cx);
                inp.clear(cx);
            });
        self.room_key_backup_form
            .export_confirm_input
            .update(cx, |inp, cx| {
                inp.set_masked(true, cx);
                inp.clear(cx);
            });
        self.room_key_backup_form.export_revealed = false;
        self.dispatch(CoreCommand::ExportRoomKeys {
            path: export_path,
            passphrase: SecretString::new(passphrase),
        });
        cx.notify();
    }

    pub fn submit_import_room_keys(&mut self, cx: &mut Context<Self>) {
        if self.state.room_key_backup.busy {
            return;
        }
        let path = self.room_key_backup_form.import_path.clone();
        let passphrase = self
            .room_key_backup_form
            .import_passphrase_input
            .read(cx)
            .text()
            .to_owned();
        if let Err(err) =
            crate::modals::settings_modal::validate_import_key_form(path.as_deref(), &passphrase)
        {
            self.room_key_backup_form.local_validation_error = Some(err);
            cx.notify();
            return;
        }
        let Some(import_path) = path else {
            return;
        };
        self.room_key_backup_form.local_validation_error = None;
        self.room_key_backup_form
            .import_passphrase_input
            .update(cx, |inp, cx| {
                inp.set_masked(true, cx);
                inp.clear(cx);
            });
        self.room_key_backup_form.import_revealed = false;
        self.dispatch(CoreCommand::ImportRoomKeys {
            path: import_path,
            passphrase: SecretString::new(passphrase),
        });
        cx.notify();
    }
}
