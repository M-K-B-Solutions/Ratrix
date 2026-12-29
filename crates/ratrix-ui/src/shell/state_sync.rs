//! GPU resource eviction, `AppState` snapshot synchronization, and timeline list diffing.

use std::{sync::Arc, time::Instant};

use gpui::{App, Context, Window};
use ratrix_core::{
    format_typing_summary, state::REMOTE_TYPING_EXPIRY_TTL, AppState, AuthState, CoreCommand,
    LayoutMode, TimelineEventItem, VerificationPhase, SYNTHETIC_DM_SPACE_ID,
};

use crate::{
    composer_state::decide_draft_hydration,
    desktop_bridge::DesktopCommand,
    modals::{room_settings_modal::RoomSettingsFormState, settings_modal::SettingsTab},
    rtc_bridge::RtcViewCommand,
    timeline_state::{
        compute_row_date_dividers, compute_row_groupings_with_dividers,
        compute_row_groupings_with_dividers_and_unread, compute_timeline_sync_ops,
        format_read_receipts_summary, reconcile_timeline_scroll_anchor,
        resolve_timeline_jump_target_index, resolve_unread_divider_target_index,
        should_auto_backfill_short_timeline, should_show_unread_divider_before,
        TimelineRowFingerprint, TimelineRowGrouping, TimelineScrollAnchorAction, TimelineSyncOp,
    },
    views::call_stage::CallStageOverride,
};

use super::*;

impl RatrixShell {
    /// Drops all decoded GPU `RenderImage`s (emoji/stickers + active video viewport textures)
    /// and halts any idle microphone test cleanly on close-to-tray, logout, or app exit.
    pub fn clear_gpu_resources(&mut self, mut window: Option<&mut Window>, cx: &mut App) {
        self.flush_main_room_draft();
        if self.mic_meter.testing_idle_mic || self.rtc_state.local_testing_mic {
            self.rtc_bridge.send(RtcViewCommand::SetIdleMicTest(false));
            self.mic_meter.testing_idle_mic = false;
        }
        if self.mic_meter_streaming {
            self.mic_meter_streaming = false;
            self.rtc_bridge
                .send(RtcViewCommand::SetMicMeterStreaming(false));
        }
        self.media_assets.clear_all(window.as_deref_mut(), cx);
        self.private_image_assets
            .clear_all(window.as_deref_mut(), cx);
        self.drop_lightbox_state(window.as_deref_mut(), cx);
        self.recovery_key_revealed = false;
        self.recovery_reset_confirm.cancel();
        self.recovery_key_input.update(cx, |inp, cx| inp.clear(cx));
        self.account_settings_form
            .reset_with_window(window.as_deref_mut(), cx);
        self.space_settings_form
            .avatar_converter
            .clear(window.as_deref_mut(), cx);
        self.room_settings_form
            .avatar_converter
            .clear(window.as_deref_mut(), cx);
        self.pack_manager_form
            .clear_staged_file(window.as_deref_mut(), cx);
        self.video_viewport.update(cx, |vp, cx| {
            vp.clear_stream(window, cx);
        });
        report_main_viewport_visibility(None, false, cx);
        self.active_video_stream = None;
        self.available_video_streams.clear();
        self.local_preview.on_detached();
        if self.local_preview.last_dispatched_enabled == Some(true) {
            self.local_preview.last_dispatched_enabled = Some(false);
            self.rtc_bridge
                .send(RtcViewCommand::SetLocalScreensharePreviewEnabled(false));
        }
    }

    pub(super) fn row_fingerprint_for(
        &self,
        item: &TimelineEventItem,
        grouping: TimelineRowGrouping,
        date_divider: Option<String>,
        show_unread_divider_before: bool,
        receipt_summary: Option<String>,
    ) -> TimelineRowFingerprint {
        let key = (item.room_id.clone(), item.event_id.clone());
        let is_editing = self.inline_edit_target.as_ref() == Some(&key);
        let is_confirming = self.pending_redact_target.as_ref() == Some(&key);
        let is_picker = self.reaction_picker_target.as_ref() == Some(&key);
        let preview_tag = self
            .private_image_assets
            .state_tag(&private_asset_key(&item.room_id, &item.event_id));
        let is_highlighted = self.highlighted_event_id.as_ref() == Some(&key);
        let is_pinned = self
            .state
            .room_pinned_for(&item.room_id)
            .is_some_and(|snap| snap.is_pinned(&item.event_id));
        TimelineRowFingerprint::from_item(item)
            .with_grouping(grouping)
            .with_date_divider(date_divider)
            .with_ui_flags(is_editing, is_confirming, is_picker, preview_tag)
            .with_read_state(show_unread_divider_before, receipt_summary)
            .with_highlight_and_pin(is_highlighted, is_pinned)
    }

    pub fn scroll_main_timeline_to_bottom(&mut self, cx: &mut Context<Self>) {
        let count = self.state.main_timeline_for_active_room().len();
        self.main_timeline_list.reset(count);
        self.main_timeline_scrolled_up = false;
        self.main_unread_while_scrolled = 0;
        cx.notify();
    }

    pub fn jump_to_unread_divider(&mut self, cx: &mut Context<Self>) -> bool {
        self.sync_timeline_lists();
        let active_room_id = self.state.active_room_id.clone();
        let unread_after = self
            .state
            .room_read_state_for(&active_room_id)
            .and_then(|rs| rs.unread_divider_after_event_id.as_deref());
        let items = self.state.main_timeline_for_active_room();
        if let Some(idx) = resolve_unread_divider_target_index(&items, unread_after) {
            self.main_timeline_list.scroll_to_reveal_item(idx);
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn sync_timeline_lists(&mut self) {
        let next_room_id = self.state.active_room_id.clone();
        let main_items = self.state.main_timeline_for_active_room();
        let main_dividers = compute_row_date_dividers(&main_items);
        let read_state = self.state.room_read_state_for(&next_room_id);
        let unread_after = read_state.and_then(|rs| rs.unread_divider_after_event_id.as_deref());
        let main_groupings = compute_row_groupings_with_dividers_and_unread(
            &main_items,
            &main_dividers,
            unread_after,
            false,
        );
        let mut next_main_fps = Vec::with_capacity(main_items.len());
        let mut prev_event_id: Option<&str> = None;
        for ((item, grouping), divider) in main_items
            .into_iter()
            .zip(main_groupings)
            .zip(main_dividers)
        {
            let show_unread = should_show_unread_divider_before(prev_event_id, unread_after);
            let receipt_summary = read_state
                .and_then(|rs| rs.receipts_by_event.get(&item.event_id))
                .and_then(|users| format_read_receipts_summary(users));
            prev_event_id = Some(item.event_id.as_str());
            next_main_fps.push(self.row_fingerprint_for(
                item,
                grouping,
                divider,
                show_unread,
                receipt_summary,
            ));
        }

        let room_changed = self.timeline_sync.prev_main_room_id != next_room_id;
        let typing_now = Instant::now();
        let next_has_typing_strip = !next_room_id.is_empty()
            && !self.state.active_room().is_some_and(|r| r.is_invited)
            && format_typing_summary(self.state.active_typing_users_at(
                &next_room_id,
                typing_now,
                REMOTE_TYPING_EXPIRY_TTL,
            ))
            .is_some();
        let anchor = reconcile_timeline_scroll_anchor(
            room_changed,
            self.main_timeline_scrolled_up,
            self.main_unread_while_scrolled,
            &self.timeline_sync.prev_main_fps,
            &next_main_fps,
            self.timeline_sync.prev_main_has_typing_strip,
            next_has_typing_strip,
            self.state.auth.user_id(),
        );
        self.main_timeline_scrolled_up = anchor.scrolled_up;
        self.main_unread_while_scrolled = anchor.unread_while_scrolled;

        for op in compute_timeline_sync_ops(
            &self.timeline_sync.prev_main_room_id,
            &next_room_id,
            &self.timeline_sync.prev_main_fps,
            &next_main_fps,
        ) {
            match op {
                TimelineSyncOp::Reset(count) => self.main_timeline_list.reset(count),
                TimelineSyncOp::Splice { range, new_count } => {
                    self.main_timeline_list.splice(range, new_count)
                }
            }
        }
        if !room_changed
            && anchor.action == TimelineScrollAnchorAction::PinToBottom
            && !next_main_fps.is_empty()
        {
            self.main_timeline_list
                .scroll_to_reveal_item(next_main_fps.len() - 1);
        }
        self.timeline_sync.prev_main_room_id = next_room_id.clone();
        self.timeline_sync.prev_main_fps = next_main_fps;
        self.timeline_sync.prev_main_has_typing_strip = next_has_typing_strip;

        let next_thread_scope_id = format!(
            "{}::{}",
            next_room_id,
            self.state.active_thread_root_id.as_deref().unwrap_or("")
        );
        let thread_items = self.state.thread_timeline_for_active_room();
        let thread_dividers = compute_row_date_dividers(&thread_items);
        let thread_groupings =
            compute_row_groupings_with_dividers(&thread_items, &thread_dividers, true);
        let next_thread_fps: Vec<TimelineRowFingerprint> = thread_items
            .into_iter()
            .zip(thread_groupings)
            .zip(thread_dividers)
            .map(|((item, grouping), divider)| {
                self.row_fingerprint_for(item, grouping, divider, false, None)
            })
            .collect();
        for op in compute_timeline_sync_ops(
            &self.timeline_sync.prev_thread_scope_id,
            &next_thread_scope_id,
            &self.timeline_sync.prev_thread_fps,
            &next_thread_fps,
        ) {
            match op {
                TimelineSyncOp::Reset(count) => self.thread_timeline_list.reset(count),
                TimelineSyncOp::Splice { range, new_count } => {
                    self.thread_timeline_list.splice(range, new_count)
                }
            }
        }
        self.timeline_sync.prev_thread_scope_id = next_thread_scope_id;
        self.timeline_sync.prev_thread_fps = next_thread_fps;
    }

    pub(super) fn clear_sensitive_recovery_inputs(&mut self, cx: &mut Context<Self>) {
        self.recovery_key_revealed = false;
        self.recovery_reset_confirm.cancel();
        self.recovery_key_input.update(cx, |inp, cx| {
            inp.set_masked(true, cx);
            inp.clear(cx);
        });
        self.room_key_backup_form.reset(cx);
    }

    pub fn apply_state_snapshot(
        &mut self,
        next_state: Arc<AppState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_logged_in = matches!(self.state.auth, AuthState::LoggedIn(_));
        let is_logged_in = matches!(next_state.auth, AuthState::LoggedIn(_));
        let prev_own_avatar = self
            .state
            .account_profile
            .as_ref()
            .and_then(|p| p.avatar_url.clone());
        let open_space_id = self.space_settings_form.logic.space_id.clone();
        let prev_space_avatar = (!open_space_id.is_empty())
            .then(|| {
                self.state
                    .space_avatar_url(&open_space_id)
                    .map(str::to_owned)
            })
            .flatten();
        let open_room_id = self.room_settings_form.logic.room_id.clone();
        let prev_room_avatar = (!open_room_id.is_empty())
            .then(|| self.state.room_avatar_url(&open_room_id).map(str::to_owned))
            .flatten();
        let private_cache_wiped = (self.state.cache_stats.private_ram_bytes_used > 0
            && next_state.cache_stats.private_ram_bytes_used == 0)
            || (self.state.cache_stats.private_disk_bytes_used > 0
                && next_state.cache_stats.private_disk_bytes_used == 0);

        let space_changed = self.state.active_space_id != next_state.active_space_id;
        let room_changed = self.state.active_room_id != next_state.active_room_id;
        let logging_out = was_logged_in && !is_logged_in;
        let prev_incoming_event_id = self
            .state
            .incoming_call
            .as_ref()
            .map(|i| i.event_id.clone());
        let thread_opened = next_state.active_thread_root_id.is_some()
            && self.state.active_thread_root_id != next_state.active_thread_root_id;
        let layout_changed = self.state.layout != next_state.layout;
        if room_changed || logging_out {
            // Flush to the room recorded in the pending snapshot before swapping state.
            self.flush_main_room_draft();
        }
        if thread_opened {
            self.members_panel_open = false;
            self.search_panel_open = false;
            self.search_jump_notice = None;
            self.members_invite_open = false;
            self.members_invite_error = None;
            self.member_action_popover = None;
        }
        if room_changed {
            self.composer_runtime.local_typing_room_id = None;
            self.composer_runtime.last_typing_sent_at = None;
            self.composer_runtime.typing_idle.cancel();
            self.composer_error_notice = None;
            self.main_autocomplete = AutocompleteState::default();
            self.main_mention_autocomplete = AutocompleteState::default();
            self.thread_autocomplete = AutocompleteState::default();
            self.thread_mention_autocomplete = AutocompleteState::default();
            self.composer_runtime
                .mention_members_fetched_rooms
                .remove(&next_state.active_room_id);
            self.inline_edit_target = None;
            self.pending_redact_target = None;
            self.reaction_picker_target = None;
            self.member_action_popover = None;
            self.pinned_popover = None;
            self.highlighted_event_id = None;
            self.pending_jump_event = None;
            self.highlight_generation = self.highlight_generation.wrapping_add(1);
            self.search_jump_notice = None;
            self.search_debounce_generation = self.search_debounce_generation.wrapping_add(1);
            self.search_input.update(cx, |inp, cx| inp.clear(cx));
            if self.state.room_search.is_some() || next_state.room_search.is_some() {
                self.dispatch(CoreCommand::ClearRoomSearch);
            }
            self.members_invite_error = None;
            self.member_moderation_reason_input
                .update(cx, |inp, cx| inp.clear(cx));
            if next_state.active_room_id.trim().is_empty() {
                self.members_panel_open = false;
                self.members_invite_open = false;
                self.search_panel_open = false;
            }
            if self.rtc_state.connection.is_active()
                && self.rtc_state.active_room_id.as_deref()
                    != Some(next_state.active_room_id.as_str())
                && next_state.layout != LayoutMode::LayoutB
            {
                self.call_stage_override = CallStageOverride::Auto;
            }
        }

        // 1 & 2. Reconcile main and thread timeline virtualization (handled cleanly after `self.state` swaps,
        // or swap `self.state` first while keeping `was_logged_in` / `private_cache_wiped` flags).
        // Keep verification & placeholder updates aligned before calling `sync_timeline_lists`.
        if let Some(ref ver) = next_state.active_verification {
            let is_non_terminal = !matches!(
                ver.phase,
                VerificationPhase::Done | VerificationPhase::Cancelled { .. }
            );
            if self.timeline_sync.last_seen_verification_flow_id.as_deref()
                != Some(ver.flow_id.as_str())
            {
                self.timeline_sync.last_seen_verification_flow_id = Some(ver.flow_id.clone());
                self.verification_form.force_new_flow = false;
                if is_logged_in && is_non_terminal {
                    self.active_modal = Some(ActiveModal::Verification);
                }
            }
        } else {
            self.timeline_sync.last_seen_verification_flow_id = None;
        }

        if let Some(room) = next_state.active_room() {
            let ph = format!("Message #{}...", room.name);
            self.composer_input
                .update(cx, |input, cx| input.set_placeholder(ph, cx));
        }

        let was_drawer_collapsed = self.is_layout_b_chat_drawer_collapsed();
        self.toasts_and_updates
            .error_toast
            .sync_with_last_error(next_state.last_error.as_deref());
        self.state = next_state;
        let now_drawer_collapsed = self.is_layout_b_chat_drawer_collapsed();
        let (next_auto_read_gen, auto_read_transition) = reconcile_auto_read_generation(
            self.timeline_sync.auto_read_generation,
            !was_drawer_collapsed,
            !now_drawer_collapsed,
        );
        self.timeline_sync.auto_read_generation = next_auto_read_gen;
        let should_flush_after_drawer_open = auto_read_transition == AutoReadTransition::Schedule;

        if !is_logged_in {
            self.recent_nav_history.clear();
            self.outgoing_ringing_room_id = None;
            self.profile_popover = None;
            self.call_stage_override = CallStageOverride::Auto;
            if self.stage_fullscreen {
                self.set_stage_fullscreen(false, window, cx);
            }
        } else {
            if space_changed && !self.state.active_space_id.trim().is_empty() {
                self.recent_nav_history
                    .record_space(&self.state.active_space_id);
            }
            if room_changed && !self.state.active_room_id.trim().is_empty() {
                self.recent_nav_history
                    .record_room(&self.state.active_room_id);
            }
            if let Some(inc) = self.state.incoming_call.clone() {
                if prev_incoming_event_id.as_deref() != Some(inc.event_id.as_str()) {
                    self.schedule_incoming_call_expiry_timer(
                        inc.event_id,
                        inc.room_id,
                        inc.expires_at_ms,
                        cx,
                    );
                }
            }
        }
        self.sync_ringtone_state(cx);

        let active_room_id_after = self.state.active_room_id.clone();
        let current_composer_text = self.composer_input.read(cx).text().to_owned();
        if let Some((draft_body, draft_reply)) = decide_draft_hydration(
            room_changed,
            &active_room_id_after,
            self.state.room_draft_for(&active_room_id_after),
            &current_composer_text,
            self.state.active_reply_to_id.as_deref(),
            self.composer_runtime
                .draft_sync
                .is_room_hydrated(&active_room_id_after),
        ) {
            if current_composer_text != draft_body {
                let body_for_input = draft_body.clone();
                self.composer_input
                    .update(cx, |input, cx| input.set_text_silent(body_for_input, cx));
            }
            if draft_reply != self.state.active_reply_to_id
                && (!room_changed || draft_reply.is_some())
            {
                self.dispatch(CoreCommand::SetReplyTarget(draft_reply.clone()));
            }
            self.composer_runtime
                .draft_sync
                .mark_room_hydrated(&active_room_id_after);
            self.composer_runtime.draft_sync.record_synced(
                &active_room_id_after,
                draft_body,
                draft_reply,
            );
        } else if room_changed {
            self.composer_runtime
                .draft_sync
                .mark_room_hydrated(&active_room_id_after);
        }
        reconcile_room_leave_ui_state(
            &mut self.room_header_actions_menu,
            &mut self.sidebar_room_context_menu,
            &self.state,
            room_changed,
        );
        if let Some(ref menu) = self.space_header_actions_menu {
            let menu_space_id = menu.space_id.as_str();
            let valid = self.state.active_space_id == menu_space_id
                && self
                    .state
                    .spaces
                    .iter()
                    .any(|s| s.id == menu_space_id && !s.is_synthetic_dm_bucket);
            if !valid {
                self.space_header_actions_menu = None;
            }
        }
        if self.active_modal == Some(ActiveModal::SpaceInvite) {
            let target_space_id = self.space_invite_form.logic.space_id.clone();
            let space_still_exists = !target_space_id.is_empty()
                && target_space_id != SYNTHETIC_DM_SPACE_ID
                && self
                    .state
                    .spaces
                    .iter()
                    .any(|s| s.id == target_space_id && !s.is_synthetic_dm_bucket);
            if !space_still_exists {
                self.space_invite_form.reset(cx);
                self.active_modal = None;
                self.restore_workspace_focus(window, cx);
            } else {
                self.space_invite_form
                    .logic
                    .reconcile_with_state(&self.state);
            }
        }
        if self.active_modal == Some(ActiveModal::SpaceSettings) {
            let target_space_id = self.space_settings_form.logic.space_id.clone();
            let space_still_exists = !target_space_id.is_empty()
                && target_space_id != SYNTHETIC_DM_SPACE_ID
                && self
                    .state
                    .spaces
                    .iter()
                    .any(|s| s.id == target_space_id && !s.is_synthetic_dm_bucket);
            if !space_still_exists {
                self.space_settings_form.reset(cx);
                self.active_modal = None;
                self.restore_workspace_focus(window, cx);
            } else if let Some(snapshot) = self.state.space_settings_for(&target_space_id).cloned()
            {
                self.space_settings_form
                    .hydrate_from_snapshot(&snapshot, cx);
                if let Some(ref err) = snapshot.last_error {
                    if self.space_settings_form.avatar_converter.uploading {
                        self.space_settings_form
                            .avatar_converter
                            .set_error(err.clone());
                    }
                } else if !snapshot.busy && self.space_settings_form.avatar_converter.uploading {
                    self.space_settings_form
                        .avatar_converter
                        .mark_upload_succeeded(Some(window), cx);
                }
            }
        }
        if !open_space_id.is_empty() {
            let next_space_avatar = self
                .state
                .space_avatar_url(&open_space_id)
                .map(str::to_owned);
            if next_space_avatar != prev_space_avatar {
                if let Some(ref old_url) = prev_space_avatar {
                    self.media_assets
                        .evict_where(|k| k == old_url, Some(window), cx);
                }
                if let Some(ref new_url) = next_space_avatar {
                    self.media_assets
                        .evict_where(|k| k == new_url, Some(window), cx);
                    self.ensure_media_requested(new_url);
                }
            }
        }
        if self.active_modal == Some(ActiveModal::RoomSettings) {
            let target_room_id = self.room_settings_form.logic.room_id.clone();
            let room_still_joined = !target_room_id.is_empty()
                && self
                    .state
                    .rooms
                    .iter()
                    .any(|r| r.id == target_room_id && !r.is_invited);
            if !room_still_joined {
                self.room_settings_form.reset(cx);
                self.active_modal = None;
                self.restore_workspace_focus(window, cx);
            } else {
                if let Some(ref err) = self.state.room_settings_last_error {
                    self.room_settings_form.logic.on_server_error();
                    if self.room_settings_form.avatar_converter.uploading {
                        self.room_settings_form
                            .avatar_converter
                            .set_error(err.clone());
                    }
                }
                if let Some(snapshot) = self.state.room_settings_for(&target_room_id).cloned() {
                    let room = self.state.rooms.iter().find(|r| r.id == target_room_id);
                    let fallback_space_id =
                        RoomSettingsFormState::default_parent_space_id(room, &self.state.spaces);
                    self.room_settings_form.hydrate_from_snapshot(
                        &snapshot,
                        &fallback_space_id,
                        cx,
                    );
                    if self.state.room_settings_last_error.is_none()
                        && self.state.pending_action_status.as_deref()
                            != Some("Updating room avatar...")
                        && self.room_settings_form.avatar_converter.uploading
                    {
                        self.room_settings_form
                            .avatar_converter
                            .mark_upload_succeeded(Some(window), cx);
                    }
                }
            }
        }
        if !open_room_id.is_empty() {
            let next_room_avatar = self.state.room_avatar_url(&open_room_id).map(str::to_owned);
            if next_room_avatar != prev_room_avatar {
                if let Some(ref old_url) = prev_room_avatar {
                    self.media_assets
                        .evict_where(|k| k == old_url, Some(window), cx);
                }
                if let Some(ref new_url) = next_room_avatar {
                    self.media_assets
                        .evict_where(|k| k == new_url, Some(window), cx);
                    self.ensure_media_requested(new_url);
                }
            }
        }
        // Keep open User Profile modal synchronized with live `m.room.power_levels` / `m.room.member` updates.
        if let Some(ref existing) = self.user_profile_target {
            let mut refreshed = crate::modals::user_profile_modal::UserProfileTarget::from_state(
                &self.state,
                existing.user_id.clone(),
                Some(existing.display_name.clone()),
            );
            refreshed.mxid_copied = existing.mxid_copied;
            refreshed.pending_action = existing.pending_action;
            self.user_profile_target = Some(refreshed);
        }
        // Keep open member action popover synchronized with live `m.room.power_levels` / `m.room.member` updates.
        if let Some(ref mut popover) = self.member_action_popover {
            if let Some(snap) = self.state.room_members_for(&popover.room_id) {
                if let Some(updated_member) = snap
                    .members
                    .iter()
                    .find(|m| m.user_id == popover.member.user_id)
                {
                    popover.member = updated_member.clone();
                } else {
                    self.member_action_popover = None;
                }
            }
        }
        if self.active_modal == Some(ActiveModal::Settings)
            && self.settings_tab == SettingsTab::Account
        {
            if let Some(ref err) = self.state.account_avatar_last_error {
                self.account_settings_form.profile.avatar_notice = None;
                if self.account_settings_form.avatar_converter.uploading
                    || self.account_settings_form.avatar_converter.error.as_deref()
                        != Some(err.as_str())
                {
                    self.account_settings_form
                        .avatar_converter
                        .set_error(err.clone());
                }
            }
            if let Some(profile) = self.state.account_profile.clone() {
                self.account_settings_form
                    .hydrate_from_profile(&profile, cx);
                if self.state.account_avatar_last_error.is_none()
                    && self.state.pending_action_status.as_deref() != Some("Updating avatar...")
                    && self.account_settings_form.avatar_converter.uploading
                {
                    self.account_settings_form
                        .avatar_converter
                        .mark_upload_succeeded(Some(window), cx);
                }
            }
        }
        let next_own_avatar = self
            .state
            .account_profile
            .as_ref()
            .and_then(|p| p.avatar_url.clone());
        if next_own_avatar != prev_own_avatar {
            if let Some(ref old_url) = prev_own_avatar {
                self.media_assets
                    .evict_where(|k| k == old_url, Some(window), cx);
            }
            if let Some(ref new_url) = next_own_avatar {
                self.media_assets
                    .evict_where(|k| k == new_url, Some(window), cx);
                self.ensure_media_requested(new_url);
            }
        }
        if !self.state.active_call_members.is_empty() {
            let call_avatar_urls: Vec<String> = self
                .state
                .active_call_members
                .iter()
                .flat_map(|(room_id, members)| {
                    members.iter().filter_map(|m| {
                        m.avatar_url
                            .as_deref()
                            .or_else(|| self.state.known_avatar_url_for_user(room_id, &m.user_id))
                            .filter(|u| u.starts_with("mxc://"))
                            .map(str::to_owned)
                    })
                })
                .collect();
            for url in call_avatar_urls {
                self.ensure_media_requested(&url);
            }
        }
        if should_refetch_members_on_room_switch(
            room_changed,
            self.members_panel_open,
            &self.state.active_room_id,
        ) {
            self.dispatch(CoreCommand::FetchRoomMembers {
                room_id: self.state.active_room_id.clone(),
            });
        }
        if let Some(pinned_room_id) =
            should_lazy_fetch_pinned_on_room_switch(&self.state, room_changed)
        {
            self.dispatch(CoreCommand::FetchPinnedMessages {
                room_id: pinned_room_id,
            });
        }
        if room_changed || layout_changed {
            self.sync_video_viewport_visibility(window, cx);
        }
        if private_cache_wiped {
            self.private_image_assets.clear_all(Some(window), cx);
            self.drop_lightbox_state(Some(window), cx);
        } else if room_changed {
            let active_prefix = if self.state.active_room_id.trim().is_empty() {
                None
            } else {
                Some(format!("{}\u{001F}", self.state.active_room_id))
            };
            self.private_image_assets.evict_where(
                |key| {
                    if key.starts_with("staged::") {
                        return false;
                    }
                    match active_prefix.as_deref() {
                        Some(prefix) => !key.starts_with(prefix),
                        None => true,
                    }
                },
                Some(window),
                cx,
            );
            self.drop_lightbox_state(Some(window), cx);
        }
        self.sync_timeline_lists();
        let active_room_for_backfill = self.state.active_room_id.clone();
        let is_active_invited = self.state.active_room().is_some_and(|r| r.is_invited);
        let (active_has_more_back, active_loading_back) = self
            .state
            .room_timeline(&active_room_for_backfill)
            .map(|tl| (tl.has_more_back, tl.loading_back))
            .unwrap_or((false, false));
        let active_main_item_count = self.state.main_timeline_for_active_room().len();
        let already_auto_backfilled = self
            .timeline_sync
            .initial_short_backfill_rooms
            .contains(&active_room_for_backfill);
        if should_auto_backfill_short_timeline(
            &active_room_for_backfill,
            is_active_invited,
            active_has_more_back,
            active_loading_back,
            active_main_item_count,
            already_auto_backfilled,
        ) {
            self.timeline_sync
                .initial_short_backfill_rooms
                .insert(active_room_for_backfill.clone());
            self.dispatch(CoreCommand::PaginateBack {
                room_id: active_room_for_backfill,
                limit: 50,
            });
        }
        if let Some((jump_room, jump_ev)) = self.pending_jump_event.clone() {
            if self.state.active_room_id == jump_room {
                let items = self.state.main_timeline_for_active_room();
                if resolve_timeline_jump_target_index(&items, &jump_ev).is_some() {
                    self.jump_to_timeline_event(&jump_room, &jump_ev, true, cx);
                } else if self
                    .state
                    .timelines
                    .get(&jump_room)
                    .is_some_and(|tl| !tl.loading_back && !tl.has_more_back)
                {
                    self.pending_jump_event = None;
                    if let Some(pop) = self.pinned_popover.as_mut() {
                        pop.jump_notice =
                            Some("Target pinned message was not found in history.".to_owned());
                    }
                }
            } else {
                self.pending_jump_event = None;
            }
        }
        if should_flush_after_drawer_open || !now_drawer_collapsed {
            self.schedule_auto_mark_room_read(cx);
        }
        if !self.state.active_room_id.trim().is_empty()
            && !self.state.active_room().is_some_and(|r| r.is_invited)
            && self
                .state
                .room_members_for(&self.state.active_room_id)
                .is_none()
            && self
                .composer_runtime
                .avatar_members_fetched_rooms
                .insert(self.state.active_room_id.clone())
        {
            self.dispatch(CoreCommand::FetchRoomMembers {
                room_id: self.state.active_room_id.clone(),
            });
        }

        let resolved_sb = self.state.resolved_soundboard_for_active_room();
        if self
            .soundboard_panel
            .upload
            .reconcile_uploaded(&resolved_sb.clips)
        {
            self.soundboard_panel
                .shortcode_input
                .update(cx, |inp, cx| inp.set_text(String::new(), cx));
        }
        crate::views::participant_mixer::reconcile_participant_mixer_popover_with_state(
            &mut self.participant_mixer_popover,
            &self.state,
            &self.rtc_state,
            self.state.auth.user_id(),
            ratrix_core::state::current_unix_ms(),
        );

        // 5. Auth transition focus management & secret scrubbing
        if !matches!(self.state.auth, AuthState::AwaitingOAuthBrowser { .. }) {
            self.login_form.oauth_url_copied = false;
        }
        if !was_logged_in && is_logged_in {
            self.login_form.clear_sensitive(cx);
            if self.active_modal.is_none() {
                self.composer_input
                    .update(cx, |input, cx| input.focus(window, cx));
            }
        } else if was_logged_in && !is_logged_in {
            self.login_form.bootstrap.mark_session_cleared();
            self.login_form.confirm_reset_store = false;
            self.login_form.oauth_url_copied = false;
            self.active_modal = None;
            self.dm_modal_form.reset(cx);
            self.create_space_form.reset(cx);
            self.space_invite_form.reset(cx);
            self.space_settings_form.reset(cx);
            self.space_header_actions_menu = None;
            self.room_settings_form.reset(cx);
            self.user_profile_target = None;
            self.recovery_reset_confirm.cancel();
            self.emoji_picker.open_target = None;
            self.inline_edit_target = None;
            self.pending_redact_target = None;
            self.reaction_picker_target = None;
            self.main_autocomplete = AutocompleteState::default();
            self.main_mention_autocomplete = AutocompleteState::default();
            self.thread_autocomplete = AutocompleteState::default();
            self.thread_mention_autocomplete = AutocompleteState::default();
            self.composer_runtime.mention_members_fetched_rooms.clear();
            self.composer_runtime.avatar_members_fetched_rooms.clear();
            self.timeline_sync.auto_read_generation =
                self.timeline_sync.auto_read_generation.wrapping_add(1);
            self.timeline_sync.auto_read_last_dispatched = None;
            self.timeline_sync.initial_short_backfill_rooms.clear();
            self.composer_runtime.local_typing_room_id = None;
            self.composer_runtime.last_typing_sent_at = None;
            self.composer_runtime.typing_idle.cancel();
            self.attachment_downloads.clear();
            self.pending_attachment_saves.clear();
            self.in_flight_attachment_saves.clear();
            self.pending_audio_play = None;
            self.active_audio_playback = None;
            self.audio_playback_error = None;
            self.desktop_error_notice = None;
            self.composer_error_notice = None;
            self.staged_attachments.clear_all();
            self.pending_stage_room_id = None;
            if self.voice_note_recorder.is_recording() {
                self.dispatch_desktop(DesktopCommand::CancelVoiceNoteRecording);
            }
            self.voice_note_recorder.reset();
            self.cancel_main_room_draft();
            self.composer_runtime.draft_sync.reset();
            self.composer_input
                .update(cx, |inp, cx| inp.set_text_silent(String::new(), cx));
            self.copied_feedback_key = None;
            self.copied_feedback_generation = self.copied_feedback_generation.wrapping_add(1);
            self.dispatch_desktop(DesktopCommand::StopAudioAttachment);
            self.soundboard_panel.active_pads.clear();
            self.soundboard_panel.upload.reset_and_close();
            self.soundboard_panel_open = false;
            self.search_panel_open = false;
            self.search_jump_notice = None;
            self.search_debounce_generation = self.search_debounce_generation.wrapping_add(1);
            self.people_search_debounce_gen = self.people_search_debounce_gen.wrapping_add(1);
            self.public_rooms_debounce_gen = self.public_rooms_debounce_gen.wrapping_add(1);
            self.pinned_popover = None;
            self.highlighted_event_id = None;
            self.pending_jump_event = None;
            self.highlight_generation = self.highlight_generation.wrapping_add(1);
            self.search_input.update(cx, |inp, cx| inp.clear(cx));
            self.room_modal_form.reset(cx);
            self.forward_modal_form.reset(cx);
            self.clear_sensitive_recovery_inputs(cx);
            self.clear_gpu_resources(Some(window), cx);
            self.login_form.focus_initial(window, cx);
        }

        let typing_now = Instant::now();
        let has_live_typing = self.state.typing_users.iter().any(|(room_id, _)| {
            !self
                .state
                .active_typing_users_at(room_id, typing_now, REMOTE_TYPING_EXPIRY_TTL)
                .is_empty()
        });
        if has_live_typing {
            self.composer_runtime.typing_expiry_generation = self
                .composer_runtime
                .typing_expiry_generation
                .wrapping_add(1);
            let generation = self.composer_runtime.typing_expiry_generation;
            let bg = cx.background_executor().clone();
            cx.spawn(async move |this, cx| {
                bg.timer(REMOTE_TYPING_EXPIRY_TTL).await;
                let _ = this.update(cx, |shell, cx| {
                    if shell.composer_runtime.typing_expiry_generation == generation
                        && shell
                            .state
                            .has_expired_typing_users(Instant::now(), REMOTE_TYPING_EXPIRY_TTL)
                    {
                        cx.notify();
                    }
                });
            })
            .detach();
        }

        cx.notify();
    }
}
