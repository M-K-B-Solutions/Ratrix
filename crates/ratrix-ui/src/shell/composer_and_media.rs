//! Autocomplete, typing heartbeats, auto-read, composer drafts/attachments/voice notes, auth, media cache, and lightbox.

use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    px, App, ClipboardItem, Context, Focusable, PathPromptOptions, RenderImage, ScrollEvent, Window,
};
use ratrix_core::{CoreCommand, LightboxMediaSource, SecretString};

use crate::{
    components::text_input::InputEvent,
    composer_state::{DraftDebounceStep, PendingRoomDraft},
    desktop_bridge::{DesktopCommand, StagedAttachment},
    lightbox::{
        apply_decoded_lightbox_image, apply_lightbox_error, compute_lightbox_base_size,
        lightbox_canvas_size, LightboxState, LIGHTBOX_TOOLBAR_HEIGHT, LIGHTBOX_WHEEL_STEP_PX,
    },
    media_assets::{decode_bytes_to_render_image, probe_image_dimensions, MAX_SOURCE_DIMENSION},
    mention_autocomplete::{
        build_mention_replacement, collect_active_room_mention_candidates, extract_mention_trigger,
        rank_mention_candidates, MentionCandidate, MentionTrigger, MAX_MENTION_CANDIDATES,
    },
    modals::pack_manager_modal::StagedPackImage,
    quick_jump::{plan_quick_switcher_activation_with_call_state, QuickSwitcherItem},
    rtc_bridge::RtcViewCommand,
    shortcode_autocomplete::{
        build_completion_replacement, extract_shortcode_trigger, rank_shortcode_candidates,
        ShortcodeCandidate, ShortcodeTrigger, MAX_AUTOCOMPLETE_CANDIDATES,
    },
    timeline_state::infer_mime_type,
    typing_idle::TypingIdleStep,
    views::{
        call_stage::CallStageOverride,
        emoji_picker::PickerTarget,
        login_view::{
            is_allowed_browser_url, resolve_create_account_action, validate_homeserver_input,
            validate_login_form_detailed, CreateAccountAction, LoginField,
        },
    },
};

use super::*;

impl RatrixShell {
    pub(super) fn dismiss_active_autocomplete(
        &mut self,
        target: PickerTarget,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((trigger, candidates)) = self.active_autocomplete_candidates(target, cx) else {
            return false;
        };
        if candidates.is_empty() {
            return false;
        }
        let ac = match target {
            PickerTarget::Main => &mut self.main_autocomplete,
            PickerTarget::Thread => &mut self.thread_autocomplete,
        };
        ac.dismissed_trigger = Some((trigger.replace_range.start, trigger.query));
        cx.notify();
        true
    }

    pub fn active_autocomplete_candidates(
        &self,
        target: PickerTarget,
        cx: &App,
    ) -> Option<(ShortcodeTrigger, Vec<ShortcodeCandidate>)> {
        let (input_ent, ac) = match target {
            PickerTarget::Main => (&self.composer_input, &self.main_autocomplete),
            PickerTarget::Thread => (&self.thread_composer_input, &self.thread_autocomplete),
        };
        let input = input_ent.read(cx);
        let trigger =
            extract_shortcode_trigger(input.text(), input.cursor_offset(), input.has_selection())?;
        if let Some((ref start, ref q)) = ac.dismissed_trigger {
            if *start == trigger.replace_range.start && *q == trigger.query {
                return None;
            }
        }
        let resolved = self.state.resolved_packs_for_active_room();
        let candidates = rank_shortcode_candidates(
            &resolved.emoticons,
            &trigger.query,
            MAX_AUTOCOMPLETE_CANDIDATES,
        );
        if candidates.is_empty() {
            None
        } else {
            Some((trigger, candidates))
        }
    }

    pub fn accept_autocomplete_candidate(
        &mut self,
        target: PickerTarget,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((trigger, candidates)) = self.active_autocomplete_candidates(target, cx) else {
            return;
        };
        let Some(chosen) = candidates.get(idx).or_else(|| candidates.first()) else {
            return;
        };
        let replacement = build_completion_replacement(&chosen.shortcode);
        let input_ent = match target {
            PickerTarget::Main => self.composer_input.clone(),
            PickerTarget::Thread => self.thread_composer_input.clone(),
        };
        input_ent.update(cx, |input, cx| {
            input.replace_byte_range(trigger.replace_range, &replacement, cx);
            input.focus(window, cx);
        });
        let ac = match target {
            PickerTarget::Main => &mut self.main_autocomplete,
            PickerTarget::Thread => &mut self.thread_autocomplete,
        };
        ac.selected_idx = 0;
        ac.dismissed_trigger = None;
        cx.notify();
    }

    pub(super) fn dismiss_active_mention_autocomplete(
        &mut self,
        target: PickerTarget,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((trigger, candidates)) = self.active_mention_autocomplete_candidates(target, cx)
        else {
            return false;
        };
        if candidates.is_empty() {
            return false;
        }
        let ac = match target {
            PickerTarget::Main => &mut self.main_mention_autocomplete,
            PickerTarget::Thread => &mut self.thread_mention_autocomplete,
        };
        ac.dismissed_trigger = Some((trigger.replace_range.start, trigger.query));
        cx.notify();
        true
    }

    pub fn active_mention_autocomplete_candidates(
        &self,
        target: PickerTarget,
        cx: &App,
    ) -> Option<(MentionTrigger, Vec<MentionCandidate>)> {
        if self.active_autocomplete_candidates(target, cx).is_some() {
            return None;
        }
        let room_id = self.state.active_room_id.as_str();
        if room_id.trim().is_empty() {
            return None;
        }
        if target == PickerTarget::Thread && self.state.active_thread_root_id.is_none() {
            return None;
        }
        let (input_ent, ac) = match target {
            PickerTarget::Main => (&self.composer_input, &self.main_mention_autocomplete),
            PickerTarget::Thread => (
                &self.thread_composer_input,
                &self.thread_mention_autocomplete,
            ),
        };
        let input = input_ent.read(cx);
        let trigger =
            extract_mention_trigger(input.text(), input.cursor_offset(), input.has_selection())?;
        if let Some((ref start, ref q)) = ac.dismissed_trigger {
            if *start == trigger.replace_range.start && *q == trigger.query {
                return None;
            }
        }
        let collected = collect_active_room_mention_candidates(&self.state);
        let candidates =
            rank_mention_candidates(&collected, &trigger.query, MAX_MENTION_CANDIDATES);
        if candidates.is_empty() {
            None
        } else {
            Some((trigger, candidates))
        }
    }

    pub fn accept_mention_autocomplete_candidate(
        &mut self,
        target: PickerTarget,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((trigger, candidates)) = self.active_mention_autocomplete_candidates(target, cx)
        else {
            return;
        };
        let Some(chosen) = candidates.get(idx).or_else(|| candidates.first()) else {
            return;
        };
        let replacement = build_mention_replacement(&chosen.user_id);
        let input_ent = match target {
            PickerTarget::Main => self.composer_input.clone(),
            PickerTarget::Thread => self.thread_composer_input.clone(),
        };
        input_ent.update(cx, |input, cx| {
            input.replace_byte_range(trigger.replace_range, &replacement, cx);
            input.focus(window, cx);
        });
        let ac = match target {
            PickerTarget::Main => &mut self.main_mention_autocomplete,
            PickerTarget::Thread => &mut self.thread_mention_autocomplete,
        };
        ac.selected_idx = 0;
        ac.dismissed_trigger = None;
        cx.notify();
    }

    pub(super) fn stop_local_typing(&mut self, _cx: &mut Context<Self>) {
        self.composer_runtime.typing_idle.cancel();
        self.composer_runtime.last_typing_sent_at = None;
        if let Some(room_id) = self.composer_runtime.local_typing_room_id.take() {
            self.dispatch(CoreCommand::SetTyping {
                room_id,
                typing: false,
            });
        }
    }

    pub(super) fn emit_typing_for_composer_text(
        &mut self,
        trimmed_text: &str,
        cx: &mut Context<Self>,
    ) {
        if self.state.auth.user_id().is_none() {
            return;
        }
        let room_id = self.state.active_room_id.clone();
        if room_id.trim().is_empty() || self.state.active_room().is_some_and(|r| r.is_invited) {
            return;
        }
        if trimmed_text.is_empty() {
            self.stop_local_typing(cx);
            return;
        }

        let elapsed = self
            .composer_runtime
            .last_typing_sent_at
            .map(|t| t.elapsed());
        if should_send_typing_heartbeat(
            self.composer_runtime.local_typing_room_id.as_deref(),
            &room_id,
            elapsed,
            TYPING_HEARTBEAT_INTERVAL,
        ) {
            self.composer_runtime.local_typing_room_id = Some(room_id.clone());
            self.composer_runtime.last_typing_sent_at = Some(Instant::now());
            self.dispatch(CoreCommand::SetTyping {
                room_id: room_id.clone(),
                typing: true,
            });
        }

        if !self.composer_runtime.typing_idle.keystroke(Instant::now()) {
            return;
        }
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| loop {
            let step = this.update(cx, |shell, cx| {
                let step = shell.composer_runtime.typing_idle.poll(Instant::now());
                if step == TypingIdleStep::Expired {
                    shell.stop_local_typing(cx);
                }
                step
            });
            match step {
                Ok(TypingIdleStep::Sleep(remaining)) => bg.timer(remaining).await,
                Ok(TypingIdleStep::Expired | TypingIdleStep::Idle) | Err(_) => break,
            }
        })
        .detach();
    }

    pub(super) fn on_main_composer_text_changed(&mut self, cx: &mut Context<Self>) {
        self.sync_main_room_draft(None, cx);
        let text = self.composer_input.read(cx).text().trim().to_owned();
        self.emit_typing_for_composer_text(&text, cx);
    }

    pub(super) fn on_thread_composer_text_changed(&mut self, cx: &mut Context<Self>) {
        let text = self.thread_composer_input.read(cx).text().trim().to_owned();
        self.emit_typing_for_composer_text(&text, cx);
    }

    pub fn mark_room_as_read(
        &mut self,
        room_id: String,
        event_id: Option<String>,
        _cx: &mut Context<Self>,
    ) {
        if room_id.trim().is_empty() {
            return;
        }
        self.dispatch(CoreCommand::MarkRoomAsRead { room_id, event_id });
    }

    pub fn schedule_auto_mark_room_read(&mut self, cx: &mut Context<Self>) {
        if !self.can_auto_mark_active_room_read() {
            return;
        }
        let room_id = self.state.active_room_id.clone();
        if room_id.trim().is_empty() || self.state.active_room().is_some_and(|r| r.is_invited) {
            return;
        }
        let latest_eid = self
            .state
            .main_timeline_for_active_room()
            .into_iter()
            .rev()
            .find(|i| {
                !matches!(i.delivery, ratrix_core::DeliveryState::Sending { .. })
                    && !matches!(
                        i.payload,
                        ratrix_core::TimelinePayload::SystemPinNotice { .. }
                            | ratrix_core::TimelinePayload::SystemCallNotice { .. }
                    )
                    && ratrix_core::is_server_context_event_id(&i.event_id)
            })
            .map(|i| i.event_id.clone());
        let Some(latest_eid) = latest_eid else {
            return;
        };
        let last_read = self
            .state
            .room_read_state_for(&room_id)
            .and_then(|rs| rs.last_read_event_id.as_deref());
        let has_unread = self.state.active_room().is_some_and(|r| r.unread_count > 0)
            || self
                .state
                .room_read_state_for(&room_id)
                .is_some_and(|rs| rs.unread_divider_after_event_id.is_some());
        if last_read == Some(latest_eid.as_str()) && !has_unread {
            return;
        }
        if self.timeline_sync.auto_read_last_dispatched.as_ref()
            == Some(&(room_id.clone(), latest_eid.clone()))
        {
            return;
        }

        self.timeline_sync.auto_read_generation =
            self.timeline_sync.auto_read_generation.wrapping_add(1);
        let generation = self.timeline_sync.auto_read_generation;
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            bg.timer(Duration::from_millis(600)).await;
            let _ = this.update(cx, |shell, _cx| {
                if shell.timeline_sync.auto_read_generation != generation
                    || !shell.can_auto_mark_active_room_read()
                    || shell.state.active_room_id != room_id
                    || shell.state.active_room().is_some_and(|r| r.is_invited)
                {
                    return;
                }
                shell.timeline_sync.auto_read_last_dispatched =
                    Some((room_id.clone(), latest_eid.clone()));
                shell.dispatch(CoreCommand::MarkRoomAsRead {
                    room_id,
                    event_id: Some(latest_eid),
                });
            });
        })
        .detach();
    }

    pub(super) fn handle_composer_input_event(
        &mut self,
        target: PickerTarget,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Changed | InputEvent::CursorMoved => {
                if matches!(event, InputEvent::Changed) {
                    match target {
                        PickerTarget::Main => self.on_main_composer_text_changed(cx),
                        PickerTarget::Thread => self.on_thread_composer_text_changed(cx),
                    }
                }
                let (input_ent, ac) = match target {
                    PickerTarget::Main => (&self.composer_input, &mut self.main_autocomplete),
                    PickerTarget::Thread => {
                        (&self.thread_composer_input, &mut self.thread_autocomplete)
                    }
                };
                let (current_trig, current_mention_trig) = {
                    let input = input_ent.read(cx);
                    let sc_trig = extract_shortcode_trigger(
                        input.text(),
                        input.cursor_offset(),
                        input.has_selection(),
                    )
                    .map(|t| (t.replace_range.start, t.query));
                    let m_trig = extract_mention_trigger(
                        input.text(),
                        input.cursor_offset(),
                        input.has_selection(),
                    )
                    .map(|t| (t.replace_range.start, t.query));
                    (sc_trig, m_trig)
                };
                if ac.dismissed_trigger != current_trig {
                    ac.dismissed_trigger = None;
                }
                ac.selected_idx = 0;

                let mention_ac = match target {
                    PickerTarget::Main => &mut self.main_mention_autocomplete,
                    PickerTarget::Thread => &mut self.thread_mention_autocomplete,
                };
                if mention_ac.dismissed_trigger != current_mention_trig {
                    mention_ac.dismissed_trigger = None;
                }
                mention_ac.selected_idx = 0;
                if current_mention_trig.is_some()
                    && !self.state.active_room_id.trim().is_empty()
                    && !self.state.active_room().is_some_and(|r| r.is_invited)
                    && self
                        .state
                        .room_members_for(&self.state.active_room_id)
                        .is_none()
                    && self
                        .composer_runtime
                        .mention_members_fetched_rooms
                        .insert(self.state.active_room_id.clone())
                {
                    self.dispatch(CoreCommand::FetchRoomMembers {
                        room_id: self.state.active_room_id.clone(),
                    });
                }
                cx.notify();
            }
            InputEvent::MoveUp => {
                if self.active_autocomplete_candidates(target, cx).is_some() {
                    let ac = match target {
                        PickerTarget::Main => &mut self.main_autocomplete,
                        PickerTarget::Thread => &mut self.thread_autocomplete,
                    };
                    ac.selected_idx = ac.selected_idx.saturating_sub(1);
                    cx.notify();
                } else if self
                    .active_mention_autocomplete_candidates(target, cx)
                    .is_some()
                {
                    let mention_ac = match target {
                        PickerTarget::Main => &mut self.main_mention_autocomplete,
                        PickerTarget::Thread => &mut self.thread_mention_autocomplete,
                    };
                    mention_ac.selected_idx = mention_ac.selected_idx.saturating_sub(1);
                    cx.notify();
                } else {
                    let input_ent = match target {
                        PickerTarget::Main => self.composer_input.clone(),
                        PickerTarget::Thread => self.thread_composer_input.clone(),
                    };
                    input_ent.update(cx, |input, cx| {
                        input.move_line_up(cx);
                    });
                }
            }
            InputEvent::MoveDown => {
                if let Some((_, candidates)) = self.active_autocomplete_candidates(target, cx) {
                    let count = candidates.len();
                    let ac = match target {
                        PickerTarget::Main => &mut self.main_autocomplete,
                        PickerTarget::Thread => &mut self.thread_autocomplete,
                    };
                    if count > 0 {
                        ac.selected_idx = (ac.selected_idx + 1).min(count - 1);
                    }
                    cx.notify();
                } else if let Some((_, candidates)) =
                    self.active_mention_autocomplete_candidates(target, cx)
                {
                    let count = candidates.len();
                    let mention_ac = match target {
                        PickerTarget::Main => &mut self.main_mention_autocomplete,
                        PickerTarget::Thread => &mut self.thread_mention_autocomplete,
                    };
                    if count > 0 {
                        mention_ac.selected_idx = (mention_ac.selected_idx + 1).min(count - 1);
                    }
                    cx.notify();
                } else {
                    let input_ent = match target {
                        PickerTarget::Main => self.composer_input.clone(),
                        PickerTarget::Thread => self.thread_composer_input.clone(),
                    };
                    input_ent.update(cx, |input, cx| {
                        input.move_line_down(cx);
                    });
                }
            }
            InputEvent::TabNext => {
                if self.active_autocomplete_candidates(target, cx).is_some() {
                    let idx = match target {
                        PickerTarget::Main => self.main_autocomplete.selected_idx,
                        PickerTarget::Thread => self.thread_autocomplete.selected_idx,
                    };
                    self.accept_autocomplete_candidate(target, idx, window, cx);
                } else if self
                    .active_mention_autocomplete_candidates(target, cx)
                    .is_some()
                {
                    let idx = match target {
                        PickerTarget::Main => self.main_mention_autocomplete.selected_idx,
                        PickerTarget::Thread => self.thread_mention_autocomplete.selected_idx,
                    };
                    self.accept_mention_autocomplete_candidate(target, idx, window, cx);
                }
            }
            InputEvent::Submit => {
                if self.active_autocomplete_candidates(target, cx).is_some() {
                    let idx = match target {
                        PickerTarget::Main => self.main_autocomplete.selected_idx,
                        PickerTarget::Thread => self.thread_autocomplete.selected_idx,
                    };
                    self.accept_autocomplete_candidate(target, idx, window, cx);
                    return;
                }
                if self
                    .active_mention_autocomplete_candidates(target, cx)
                    .is_some()
                {
                    let idx = match target {
                        PickerTarget::Main => self.main_mention_autocomplete.selected_idx,
                        PickerTarget::Thread => self.thread_mention_autocomplete.selected_idx,
                    };
                    self.accept_mention_autocomplete_candidate(target, idx, window, cx);
                    return;
                }
                match target {
                    PickerTarget::Main => self.send_main_message(cx),
                    PickerTarget::Thread => {
                        if let Some(root_id) = self.state.active_thread_root_id.clone() {
                            self.send_thread_message(root_id, cx);
                        }
                    }
                }
            }
            InputEvent::ShiftSubmit | InputEvent::TabPrev => {}
            InputEvent::PasteImage { bytes, format_hint } => {
                if target == PickerTarget::Main {
                    self.stage_clipboard_image(bytes.clone(), format_hint.clone(), cx);
                }
            }
            InputEvent::PasteFiles(paths) => {
                if target == PickerTarget::Main {
                    let room_id = self.state.active_room_id.clone();
                    self.stage_dropped_paths(room_id, paths.clone(), cx);
                }
            }
        }
    }

    pub fn set_main_reply_target(
        &mut self,
        reply_to_event_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.dispatch(CoreCommand::SetReplyTarget(reply_to_event_id.clone()));
        self.sync_main_room_draft(Some(reply_to_event_id), cx);
    }

    pub(super) fn dispatch_pending_draft(&mut self, pending: PendingRoomDraft) {
        if let Some(cmd) = self.composer_runtime.draft_sync.next_command_if_changed(
            &pending.room_id,
            pending.body,
            pending.reply_to_event_id,
        ) {
            self.dispatch(cmd);
        }
    }

    /// Synchronously dispatches any trailing-debounced `SetRoomDraft` for its recorded room.
    pub(super) fn flush_main_room_draft(&mut self) {
        if let Some(pending) = self.composer_runtime.draft_debounce.take_pending() {
            self.dispatch_pending_draft(pending);
        }
    }

    /// Drops any pending debounced draft (programmatic clear/send).
    pub(super) fn cancel_main_room_draft(&mut self) {
        let _ = self.composer_runtime.draft_debounce.cancel();
    }

    pub(super) fn poll_main_draft_debounce(&mut self) -> Option<Duration> {
        match self.composer_runtime.draft_debounce.poll(Instant::now()) {
            DraftDebounceStep::Sleep(remaining) => Some(remaining),
            DraftDebounceStep::Flush(pending) => {
                self.dispatch_pending_draft(pending);
                None
            }
            DraftDebounceStep::Idle => None,
        }
    }

    pub(super) fn sync_main_room_draft(
        &mut self,
        reply_override: Option<Option<String>>,
        cx: &mut Context<Self>,
    ) {
        let room_id = self.state.active_room_id.clone();
        if room_id.trim().is_empty() || self.state.active_room().is_some_and(|r| r.is_invited) {
            return;
        }
        let body = self.composer_input.read(cx).text().to_owned();
        let reply_to = reply_override.unwrap_or_else(|| self.state.active_reply_to_id.clone());
        self.composer_runtime
            .draft_sync
            .mark_room_hydrated(&room_id);
        if !self
            .composer_runtime
            .draft_debounce
            .schedule(Instant::now(), &room_id, body, reply_to)
        {
            return;
        }
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| loop {
            let next = this.update(cx, |shell, _cx| shell.poll_main_draft_debounce());
            match next {
                Ok(Some(remaining)) => bg.timer(remaining).await,
                Ok(None) | Err(_) => break,
            }
        })
        .detach();
    }

    pub fn stage_clipboard_image(
        &mut self,
        bytes: Vec<u8>,
        format_hint: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let room_id = self.state.active_room_id.clone();
        if room_id.trim().is_empty() || self.state.active_room().is_some_and(|r| r.is_invited) {
            return;
        }
        self.pending_stage_room_id = Some(room_id);
        self.composer_error_notice = None;
        self.dispatch_desktop(DesktopCommand::StageClipboardImage {
            bytes,
            suggested_filename: None,
            format_hint,
        });
        cx.notify();
    }

    pub fn stage_dropped_paths(
        &mut self,
        room_id: String,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if room_id.trim().is_empty()
            || paths.is_empty()
            || self.state.active_room().is_some_and(|r| r.is_invited)
        {
            return;
        }
        self.pending_stage_room_id = Some(room_id);
        self.composer_error_notice = None;
        self.dispatch_desktop(DesktopCommand::StageDroppedPaths { paths });
        cx.notify();
    }

    pub fn remove_staged_attachment(
        &mut self,
        room_id: &str,
        attachment_id: &str,
        cx: &mut Context<Self>,
    ) {
        if self.staged_attachments.remove(room_id, attachment_id) {
            let key = format!("staged::{attachment_id}");
            self.private_image_assets
                .evict_where(|k| k == key, None, cx);
            cx.notify();
        }
    }

    pub fn clear_staged_attachments(&mut self, room_id: &str, cx: &mut Context<Self>) {
        let removed_ids: Vec<String> = self
            .staged_attachments
            .for_room(room_id)
            .iter()
            .map(|a| format!("staged::{}", a.id))
            .collect();
        if self.staged_attachments.clear_room(room_id) {
            self.private_image_assets.evict_where(
                |k| removed_ids.iter().any(|id| id == k),
                None,
                cx,
            );
            cx.notify();
        }
    }

    pub fn dismiss_composer_error(&mut self, cx: &mut Context<Self>) {
        self.composer_error_notice = None;
        self.voice_note_recorder.dismiss_error();
        cx.notify();
    }

    pub fn start_voice_note_recording(&mut self, cx: &mut Context<Self>) {
        let room_id = self.state.active_room_id.clone();
        if room_id.trim().is_empty() || self.state.active_room().is_some_and(|r| r.is_invited) {
            return;
        }
        let reply_to = self.state.active_reply_to_id.clone();
        if self.voice_note_recorder.start(room_id, reply_to) {
            self.composer_error_notice = None;
            self.dispatch_desktop(DesktopCommand::StartVoiceNoteRecording);
            cx.notify();
        }
    }

    pub fn stop_and_send_voice_note(&mut self, cx: &mut Context<Self>) {
        if self.voice_note_recorder.mark_stopping() {
            self.dispatch_desktop(DesktopCommand::StopVoiceNoteRecording);
            cx.notify();
        }
    }

    pub fn cancel_voice_note_recording(&mut self, cx: &mut Context<Self>) {
        if self.voice_note_recorder.is_recording() {
            self.voice_note_recorder.finish_cancelled();
            self.dispatch_desktop(DesktopCommand::CancelVoiceNoteRecording);
            cx.notify();
        }
    }

    pub fn on_attachments_staged(
        &mut self,
        attachments: Vec<StagedAttachment>,
        cx: &mut Context<Self>,
    ) {
        let target_room = self
            .pending_stage_room_id
            .take()
            .unwrap_or_else(|| self.state.active_room_id.clone());
        if target_room.trim().is_empty() || attachments.is_empty() {
            return;
        }
        let image_previews_to_decode: Vec<(String, Arc<[u8]>)> = attachments
            .iter()
            .filter(|a| a.is_image)
            .map(|a| (format!("staged::{}", a.id), Arc::clone(&a.data)))
            .collect();
        self.staged_attachments.add(&target_room, attachments);
        for (cache_key, data) in image_previews_to_decode {
            self.private_image_assets.mark_decoding(&cache_key);
            let bg = cx.background_executor().clone();
            cx.spawn(async move |this, cx| {
                let res = bg
                    .spawn(async move { decode_bytes_to_render_image(&data, 128) })
                    .await;
                let _ = this.update(cx, |shell, cx| {
                    if let Ok((render_img, approx_bytes)) = res {
                        shell.private_image_assets.insert_ready(
                            cache_key,
                            render_img,
                            approx_bytes,
                            None,
                            cx,
                        );
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }

    pub fn on_attachment_stage_failed(&mut self, errors: Vec<String>, cx: &mut Context<Self>) {
        self.pending_stage_room_id = None;
        if !errors.is_empty() {
            self.composer_error_notice = Some(errors.join(" • "));
            cx.notify();
        }
    }

    pub fn on_voice_note_progress(
        &mut self,
        elapsed_ms: u64,
        peak_level: f32,
        preview_bars: Vec<f32>,
        cx: &mut Context<Self>,
    ) {
        if self
            .voice_note_recorder
            .update_progress(elapsed_ms, peak_level, preview_bars)
        {
            cx.notify();
        }
    }

    pub fn on_voice_note_recorded(
        &mut self,
        filename: String,
        mime_type: String,
        duration_ms: u64,
        waveform: Vec<u16>,
        data: Vec<u8>,
        cx: &mut Context<Self>,
    ) {
        if let Some(cmd) = self.voice_note_recorder.finish_recorded(
            filename,
            mime_type,
            duration_ms,
            waveform,
            data,
        ) {
            if let CoreCommand::SendVoiceNote { ref room_id, .. } = cmd {
                if room_id == &self.state.active_room_id {
                    self.cancel_main_room_draft();
                    self.composer_input
                        .update(cx, |inp, cx| inp.set_text_silent(String::new(), cx));
                    self.composer_runtime
                        .draft_sync
                        .record_synced(room_id, String::new(), None);
                }
            }
            self.dispatch(cmd);
            cx.notify();
        }
    }

    pub fn on_voice_note_cancelled(&mut self, cx: &mut Context<Self>) {
        self.voice_note_recorder.finish_cancelled();
        cx.notify();
    }

    pub fn on_voice_note_failed(&mut self, message: String, cx: &mut Context<Self>) {
        self.voice_note_recorder.finish_failed(message);
        cx.notify();
    }

    pub fn insert_emoji_into_composer(
        &mut self,
        target: PickerTarget,
        shortcode: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let insertion = build_completion_replacement(shortcode);
        self.insert_text_into_composer(target, &insertion, window, cx);
    }

    pub fn insert_unicode_emoji_into_composer(
        &mut self,
        target: PickerTarget,
        emoji: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.insert_text_into_composer(target, emoji, window, cx);
    }

    pub(super) fn insert_text_into_composer(
        &mut self,
        target: PickerTarget,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input_ent = match target {
            PickerTarget::Main => self.composer_input.clone(),
            PickerTarget::Thread => self.thread_composer_input.clone(),
        };
        input_ent.update(cx, |input, cx| {
            let pos = input.cursor_offset();
            input.replace_byte_range(pos..pos, text, cx);
        });
        self.close_emoji_picker(window, cx);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn send_sticker_from_picker(
        &mut self,
        target: PickerTarget,
        shortcode: String,
        body: String,
        mxc_uri: String,
        mime_type: String,
        width: Option<u32>,
        height: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let room_id = self.state.active_room_id.clone();
        if room_id.is_empty() {
            return;
        }
        let thread_root_event_id = match target {
            PickerTarget::Main => None,
            PickerTarget::Thread => self.state.active_thread_root_id.clone(),
        };
        self.window_lifecycle.next_txn_seq += 1;
        let client_txn_id = format!("ratrix-stk-{}", self.window_lifecycle.next_txn_seq);
        self.stop_local_typing(cx);
        self.dispatch(CoreCommand::SendSticker {
            room_id,
            client_txn_id,
            shortcode,
            body,
            mxc_uri,
            mime_type,
            width,
            height,
            thread_root_event_id,
        });
        self.close_emoji_picker(window, cx);
    }

    pub fn pick_pack_image_file(&mut self, cx: &mut Context<Self>) {
        let paths_rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select image for pack".into()),
        });
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let paths = match paths_rx.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) => return,
                Ok(Err(err)) => {
                    let _ = this.update(cx, |shell, cx| {
                        shell.pack_manager_form.validation_error =
                            Some(format!("File picker failed: {err}"));
                        cx.notify();
                    });
                    return;
                }
                Err(_) => return,
            };
            let Some(raw_path) = paths.into_iter().next() else {
                return;
            };
            let res = bg
                .spawn(async move {
                    let path = ratrix_core::normalize_local_pathbuf(&raw_path)?;
                    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                    let (width, height, mime_type) = probe_image_dimensions(&bytes)?;
                    let preview = decode_bytes_to_render_image(&bytes, 128)
                        .ok()
                        .map(|(img, _)| img);
                    let filename = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("emote.png")
                        .to_owned();
                    let stem = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .chars()
                        .map(|c| {
                            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                                c
                            } else {
                                '_'
                            }
                        })
                        .collect::<String>();
                    Ok::<_, String>((
                        StagedPackImage {
                            filename,
                            mime_type,
                            bytes: Arc::from(bytes),
                            width,
                            height,
                            preview,
                        },
                        stem,
                    ))
                })
                .await;

            let _ = this.update(cx, |shell, cx| {
                match res {
                    Ok((staged, stem)) => {
                        shell.pack_manager_form.clear_staged_file(None, cx);
                        shell.pack_manager_form.staged_file = Some(staged);
                        shell.pack_manager_form.validation_error = None;
                        if shell
                            .pack_manager_form
                            .upload_shortcode_input
                            .read(cx)
                            .text()
                            .trim()
                            .is_empty()
                            && !stem.is_empty()
                        {
                            shell
                                .pack_manager_form
                                .upload_shortcode_input
                                .update(cx, |i, cx| i.set_text(stem, cx));
                        }
                    }
                    Err(err) => {
                        shell.pack_manager_form.validation_error = Some(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn submit_pack_entry_upload(
        &mut self,
        target_id: String,
        state_key: String,
        cx: &mut Context<Self>,
    ) {
        let Some(staged) = self.pack_manager_form.staged_file.clone() else {
            self.pack_manager_form.validation_error =
                Some("Select an image file first.".to_owned());
            cx.notify();
            return;
        };
        let shortcode = self
            .pack_manager_form
            .upload_shortcode_input
            .read(cx)
            .text()
            .trim()
            .to_owned();
        if let Err(err) = ratrix_core::validate_shortcode(&shortcode) {
            self.pack_manager_form.validation_error = Some(err);
            cx.notify();
            return;
        }
        let usage = ratrix_core::ImagePackUsage {
            emoticon: self.pack_manager_form.upload_use_emoticon,
            sticker: self.pack_manager_form.upload_use_sticker,
        };
        if usage.is_empty() {
            self.pack_manager_form.validation_error =
                Some("Enable at least [EMOTE] or [STICKER] usage.".to_owned());
            cx.notify();
            return;
        }
        self.pack_manager_form.validation_error = None;
        self.pack_manager_form.clear_staged_file(None, cx);
        self.pack_manager_form
            .upload_shortcode_input
            .update(cx, |i, cx| i.clear(cx));
        self.dispatch(CoreCommand::UploadPackEntry {
            target_id,
            state_key,
            pack_display_name: None,
            shortcode,
            mime_type: staged.mime_type,
            bytes: staged.bytes,
            width: Some(staged.width),
            height: Some(staged.height),
            usage,
        });
        cx.notify();
    }

    pub fn activate_quick_jump_target(
        &mut self,
        item: QuickSwitcherItem,
        join_voice: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let call_active = self.rtc_state.connection.is_active();
        let plan = plan_quick_switcher_activation_with_call_state(&item, join_voice, call_active);
        self.recent_nav_history.record_key(plan.recent_key);
        for cmd in plan.core_commands {
            self.dispatch(cmd);
        }
        if let Some(rtc_cmd) = plan.rtc_command {
            match rtc_cmd {
                RtcViewCommand::JoinCall { room_id } => self.join_call_in_room(room_id),
                other => self.dispatch_rtc(other),
            }
        }
        self.active_modal = None;
        self.sync_mic_meter_streaming();
        self.quick_jump_selected_idx = 0;
        self.quick_jump_input
            .update(cx, |input, cx| input.clear(cx));
        if plan.focus_composer {
            self.composer_input
                .update(cx, |input, cx| input.focus(window, cx));
        } else {
            self.restore_workspace_focus(window, cx);
        }
        cx.notify();
    }

    pub fn submit_login_form(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let hs = self.login_form.homeserver_input.read(cx).text().to_owned();
        let user = self.login_form.username_input.read(cx).text().to_owned();
        let pw = self.login_form.password_input.read(cx).text().to_owned();
        let passphrase_opt = if self.login_form.bootstrap.keyring_available {
            None
        } else {
            Some(
                self.login_form
                    .store_passphrase_input
                    .read(cx)
                    .text()
                    .to_owned(),
            )
        };

        let validated =
            match validate_login_form_detailed(&hs, &user, &pw, passphrase_opt.as_deref()) {
                Ok(v) => v,
                Err((field, err)) => {
                    self.login_form
                        .set_validation_error(Some(field), err, window, cx);
                    return;
                }
            };

        self.login_form.clear_validation_error(cx);
        let store_dir = self.login_form.bootstrap.store_dir.clone();

        if let Some(manual_passphrase) = validated.store_passphrase {
            self.dispatch(CoreCommand::Login {
                homeserver_url: validated.homeserver_url,
                username: validated.username,
                password: validated.password,
                store_dir,
                store_passphrase: manual_passphrase,
            });
            return;
        }

        let resolver = Arc::clone(&self.login_form.bootstrap.resolve_or_create_passphrase);
        let prior_clear = self.login_form.pending_keyring_clear.take();
        let window_handle = window.map(|w| w.window_handle());
        self.login_form.pending_keyring_lookup = true;
        cx.notify();

        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            if let Some(rx) = prior_clear {
                let _ = rx.recv_async().await;
            }
            let res = bg.spawn(async move { resolver() }).await;
            let mut focus_passphrase_handle = None;
            let _ = this.update(cx, |shell, cx| {
                shell.login_form.pending_keyring_lookup = false;
                match res {
                    Ok(passphrase) => {
                        shell.dispatch(CoreCommand::Login {
                            homeserver_url: validated.homeserver_url,
                            username: validated.username,
                            password: validated.password,
                            store_dir,
                            store_passphrase: SecretString::new(passphrase),
                        });
                    }
                    Err(err) => {
                        // Flip keyring_available = false so the manual passphrase input
                        // immediately appears instead of stranding the user.
                        shell.login_form.bootstrap.apply_runtime_keyring_failure();
                        shell.login_form.set_validation_error(
                            Some(LoginField::StorePassphrase),
                            err,
                            None,
                            cx,
                        );
                        focus_passphrase_handle = Some(
                            shell
                                .login_form
                                .store_passphrase_input
                                .read(cx)
                                .focus_handle(cx),
                        );
                    }
                }
            });
            if let (Some(wh), Some(fh)) = (window_handle, focus_passphrase_handle) {
                let _ = wh.update(cx, |_, window, cx| {
                    window.focus(&fh, cx);
                });
            }
        })
        .detach();
    }

    pub fn submit_restore_with_passphrase(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let passphrase = self
            .login_form
            .store_passphrase_input
            .read(cx)
            .text()
            .to_owned();
        if passphrase.is_empty() {
            self.login_form.set_validation_error(
                Some(LoginField::StorePassphrase),
                "Enter your local store passphrase to unlock the saved session.".to_owned(),
                window,
                cx,
            );
            return;
        }
        self.login_form.clear_validation_error(cx);
        self.dispatch(CoreCommand::RestoreSession {
            store_dir: self.login_form.bootstrap.store_dir.clone(),
            store_passphrase: SecretString::new(passphrase),
        });
    }

    pub fn discover_homeserver_auth(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let raw_hs = self.login_form.homeserver_input.read(cx).text().to_owned();
        let validated_hs = match validate_homeserver_input(&raw_hs) {
            Ok(v) => v,
            Err(err) => {
                self.login_form
                    .set_validation_error(Some(LoginField::Homeserver), err, window, cx);
                return;
            }
        };
        self.login_form.clear_validation_error(cx);
        self.dispatch(CoreCommand::DiscoverHomeserverAuth {
            homeserver_input: validated_hs,
        });
    }

    pub fn start_oauth_login(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.start_oauth_login_with_prompt(false, window, cx);
    }

    pub fn start_oauth_login_with_prompt(
        &mut self,
        prompt_create: bool,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let raw_hs = self.login_form.homeserver_input.read(cx).text().to_owned();
        let validated_hs = match validate_homeserver_input(&raw_hs) {
            Ok(v) => v,
            Err(err) => {
                self.login_form
                    .set_validation_error(Some(LoginField::Homeserver), err, window, cx);
                return;
            }
        };

        let store_dir = self.login_form.bootstrap.store_dir.clone();
        if !self.login_form.bootstrap.keyring_available {
            let pass = self
                .login_form
                .store_passphrase_input
                .read(cx)
                .text()
                .to_owned();
            if pass.is_empty() {
                self.login_form.set_validation_error(
                    Some(LoginField::StorePassphrase),
                    "Local store passphrase is required when the OS keyring is unavailable."
                        .to_owned(),
                    window,
                    cx,
                );
                return;
            }
            self.login_form.clear_validation_error(cx);
            self.dispatch(CoreCommand::StartOAuthLogin {
                homeserver_input: validated_hs,
                store_dir,
                store_passphrase: SecretString::new(pass),
                prompt_create,
            });
            return;
        }

        self.login_form.clear_validation_error(cx);
        let resolver = Arc::clone(&self.login_form.bootstrap.resolve_or_create_passphrase);
        let prior_clear = self.login_form.pending_keyring_clear.take();
        let window_handle = window.map(|w| w.window_handle());
        self.login_form.pending_keyring_lookup = true;
        cx.notify();

        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            if let Some(rx) = prior_clear {
                let _ = rx.recv_async().await;
            }
            let res = bg.spawn(async move { resolver() }).await;
            let mut focus_passphrase_handle = None;
            let _ = this.update(cx, |shell, cx| {
                shell.login_form.pending_keyring_lookup = false;
                match res {
                    Ok(passphrase) => {
                        shell.dispatch(CoreCommand::StartOAuthLogin {
                            homeserver_input: validated_hs,
                            store_dir,
                            store_passphrase: SecretString::new(passphrase),
                            prompt_create,
                        });
                    }
                    Err(err) => {
                        shell.login_form.bootstrap.apply_runtime_keyring_failure();
                        shell.login_form.set_validation_error(
                            Some(LoginField::StorePassphrase),
                            err,
                            None,
                            cx,
                        );
                        focus_passphrase_handle = Some(
                            shell
                                .login_form
                                .store_passphrase_input
                                .read(cx)
                                .focus_handle(cx),
                        );
                    }
                }
            });
            if let (Some(wh), Some(fh)) = (window_handle, focus_passphrase_handle) {
                let _ = wh.update(cx, |_, window, cx| {
                    window.focus(&fh, cx);
                });
            }
        })
        .detach();
    }

    pub fn trigger_create_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current_hs = self
            .login_form
            .homeserver_input
            .read(cx)
            .text()
            .trim()
            .to_owned();
        let matching_disc = self
            .state
            .auth_discovery
            .as_ref()
            .filter(|d| d.input == current_hs)
            .cloned();
        match resolve_create_account_action(&current_hs, matching_disc.as_ref()) {
            CreateAccountAction::StartOAuthCreate => {
                self.start_oauth_login_with_prompt(true, Some(window), cx);
            }
            CreateAccountAction::OpenUrl(url) => {
                if is_allowed_browser_url(&url) {
                    cx.open_url(&url);
                }
            }
        }
    }

    pub fn reset_local_store_for_fresh_login(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.login_form.bootstrap.mark_session_cleared();
        self.login_form.confirm_reset_store = false;
        self.login_form.clear_sensitive(cx);
        self.dispatch(CoreCommand::DismissError);

        let prior_clear = self.login_form.pending_keyring_clear.take();
        let reset_fn = Arc::clone(&self.login_form.bootstrap.clear_local_session_store);
        let (done_tx, done_rx) = flume::bounded::<()>(1);
        self.login_form.pending_keyring_clear = Some(done_rx);
        cx.background_executor()
            .spawn(async move {
                if let Some(rx) = prior_clear {
                    let _ = rx.recv_async().await;
                }
                reset_fn();
                let _ = done_tx.send(());
            })
            .detach();

        self.login_form.focus_initial(window, cx);
        cx.notify();
    }

    pub fn mark_oauth_url_copied(&mut self, cx: &mut Context<Self>) {
        self.login_form.oauth_url_copied = true;
        self.login_form.oauth_url_copied_gen = self.login_form.oauth_url_copied_gen.wrapping_add(1);
        let expected_gen = self.login_form.oauth_url_copied_gen;
        cx.notify();

        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            bg.timer(std::time::Duration::from_secs(2)).await;
            let _ = this.update(cx, |shell, cx| {
                if shell.login_form.oauth_url_copied_gen == expected_gen
                    && shell.login_form.oauth_url_copied
                {
                    shell.login_form.oauth_url_copied = false;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn logout_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.outgoing_ringing_room_id = None;
        if self.active_ringtone.take().is_some() {
            self.dispatch_desktop(DesktopCommand::StopRingtone);
        }
        if self.stage_fullscreen {
            self.set_stage_fullscreen(false, window, cx);
        }
        self.remote_stream_context_menu = None;
        if self.popped_out_stream_key.take().is_some() {
            let _ = close_popout_window_internally(cx);
        }
        self.call_stage_override = CallStageOverride::Auto;
        self.dispatch_rtc(RtcViewCommand::SetIdleMicTest(false));
        self.dispatch_rtc(RtcViewCommand::LeaveCall);
        self.clear_gpu_resources(Some(window), cx);
        self.room_header_actions_menu = None;
        self.sidebar_room_context_menu = None;
        self.room_modal_form.reset(cx);
        if cx.has_global::<ForegroundCoordinator>() {
            let coord = cx.global_mut::<ForegroundCoordinator>();
            coord.attached_video_streams.clear();
            coord.outgoing_ringing_room_id = None;
            coord.active_ringtone = None;
        }
        // Keep `has_saved_session` synchronized immediately on Logout.
        self.login_form.bootstrap.mark_session_cleared();
        self.login_form.confirm_reset_store = false;
        self.login_form.oauth_url_copied = false;

        // Serialize `clear_saved_passphrase` via completion channel so an immediate re-login
        // cannot race with the background keyring deletion.
        let prior_clear = self.login_form.pending_keyring_clear.take();
        let clear_fn = Arc::clone(&self.login_form.bootstrap.clear_saved_passphrase);
        let (done_tx, done_rx) = flume::bounded::<()>(1);
        self.login_form.pending_keyring_clear = Some(done_rx);
        cx.background_executor()
            .spawn(async move {
                if let Some(rx) = prior_clear {
                    let _ = rx.recv_async().await;
                }
                clear_fn();
                let _ = done_tx.send(());
            })
            .detach();
        self.stop_local_typing(cx);
        self.flush_main_room_draft();
        self.cancel_main_room_draft();
        self.dispatch(CoreCommand::Logout);
        self.close_modal(window, cx);
    }

    pub fn send_main_message(&mut self, cx: &mut Context<Self>) {
        let room_id = self.state.active_room_id.clone();
        if room_id.is_empty() || !self.state.can_send_messages_in_room(&room_id) {
            return;
        }
        let body = self.composer_input.read(cx).text().to_owned();
        let staged = self.staged_attachments.take_room(&room_id);
        let has_text = !body.trim().is_empty();
        if !has_text && staged.is_empty() {
            return;
        }

        let reply_to_event_id = self.state.active_reply_to_id.clone();
        self.flush_main_room_draft();
        self.cancel_main_room_draft();
        self.stop_local_typing(cx);
        self.composer_input
            .update(cx, |input, cx| input.set_text_silent(String::new(), cx));
        self.composer_runtime
            .draft_sync
            .record_synced(&room_id, String::new(), None);
        self.scroll_main_timeline_to_bottom(cx);

        for item in staged {
            let key = format!("staged::{}", item.id);
            self.private_image_assets
                .evict_where(|k| k == key, None, cx);
            self.dispatch(item.into_send_command(room_id.clone(), None));
        }

        if has_text {
            self.window_lifecycle.next_txn_seq += 1;
            let client_txn_id = format!("ratrix-txn-{}", self.window_lifecycle.next_txn_seq);
            self.dispatch(CoreCommand::SendMessage {
                room_id,
                client_txn_id,
                body,
                reply_to_event_id,
                thread_root_event_id: None,
            });
        } else {
            if reply_to_event_id.is_some() {
                self.dispatch(CoreCommand::SetReplyTarget(None));
            }
            self.dispatch(CoreCommand::SetRoomDraft {
                room_id,
                body: String::new(),
                reply_to_event_id: None,
            });
        }
        cx.notify();
    }

    pub fn send_thread_message(&mut self, root_event_id: String, cx: &mut Context<Self>) {
        let room_id = self.state.active_room_id.clone();
        if room_id.is_empty() || !self.state.can_send_messages_in_room(&room_id) {
            return;
        }
        let body = self.thread_composer_input.read(cx).text().to_owned();
        if body.trim().is_empty() {
            return;
        }
        self.window_lifecycle.next_txn_seq += 1;
        let client_txn_id = format!("ratrix-txn-{}", self.window_lifecycle.next_txn_seq);

        self.stop_local_typing(cx);
        self.thread_composer_input
            .update(cx, |input, cx| input.clear(cx));
        self.dispatch(CoreCommand::SendMessage {
            room_id,
            client_txn_id,
            body,
            reply_to_event_id: None,
            thread_root_event_id: Some(root_event_id),
        });
    }

    pub fn pick_and_send_attachment(
        &mut self,
        room_id: String,
        thread_root_event_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if room_id.is_empty() || !self.state.can_send_messages_in_room(&room_id) {
            return;
        }
        let paths_rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select file to encrypt & send".into()),
        });
        let bg = cx.background_executor().clone();

        cx.spawn(async move |this, cx| {
            let paths = match paths_rx.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) => return,
                Ok(Err(err)) => {
                    let _ = this.update(cx, |shell, cx| {
                        shell.composer_error_notice = Some(format!("File picker failed: {err}"));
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
                    let path = ratrix_core::normalize_local_pathbuf(&raw_path)?;
                    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                    let filename = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("attachment.bin")
                        .to_owned();
                    let mime_type = infer_mime_type(&path);
                    Ok::<_, String>((filename, mime_type, Arc::<[u8]>::from(bytes)))
                })
                .await;

            let _ = this.update(cx, |shell, cx| match read_res {
                Ok((filename, mime_type, bytes)) => {
                    shell.composer_error_notice = None;
                    shell.stop_local_typing(cx);
                    shell.dispatch(CoreCommand::SendAttachment {
                        room_id,
                        filename,
                        mime_type,
                        bytes,
                        thread_root_event_id,
                    });
                    cx.notify();
                }
                Err(err) => {
                    tracing::warn!(%err, "Failed to read attachment from disk");
                    shell.composer_error_notice =
                        Some(format!("Failed reading selected file: {err}"));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn request_attachment_save(
        &mut self,
        room_id: String,
        event_id: String,
        filename: String,
        cx: &mut Context<Self>,
    ) {
        let default_dir = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let save_rx = cx.prompt_for_new_path(&default_dir, Some(&filename));

        cx.spawn(async move |this, cx| {
            match save_rx.await {
                Ok(Ok(Some(dest_path))) => {
                    let _ = this.update(cx, |shell, cx| {
                        shell
                            .pending_attachment_saves
                            .insert((room_id.clone(), event_id.clone()), dest_path);
                        shell.attachment_downloads.insert(
                            (room_id.clone(), event_id.clone()),
                            AttachmentDownloadStatus::Downloading,
                        );
                        shell.dispatch(CoreCommand::DownloadAttachment { room_id, event_id });
                        cx.notify();
                    });
                }
                Ok(Ok(None)) => {
                    // User cancelled Save-As dialog cleanly.
                }
                _ => {
                    let _ = this.update(cx, |shell, cx| {
                        shell.attachment_downloads.insert(
                            (room_id, event_id),
                            AttachmentDownloadStatus::Failed("Save dialog failed".to_owned()),
                        );
                        shell.desktop_error_notice = Some("Failed opening Save dialog".to_owned());
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    pub fn handle_attachment_downloaded(
        &mut self,
        room_id: String,
        event_id: String,
        filename: String,
        mime_type: String,
        data: Arc<[u8]>,
        cx: &mut Context<Self>,
    ) {
        let key = (room_id.clone(), event_id.clone());
        if let Some(path) = self.pending_attachment_saves.remove(&key) {
            self.in_flight_attachment_saves
                .insert(filename.clone(), key.clone());
            self.dispatch_desktop(DesktopCommand::SaveAttachmentToFile {
                path,
                filename: filename.clone(),
                data: Arc::clone(&data),
            });
        }

        if self.pending_audio_play.as_ref() == Some(&key) {
            self.pending_audio_play = None;
            self.audio_playback_error = None;
            self.dispatch_desktop(DesktopCommand::PlayAudioAttachment {
                room_id,
                event_id,
                filename,
                mime_type,
                data,
            });
        }
        cx.notify();
    }

    pub fn toggle_audio_attachment_playback(
        &mut self,
        room_id: String,
        event_id: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(active) = self.active_audio_playback.as_mut() {
            if active.room_id == room_id && active.event_id == event_id {
                active.is_playing = !active.is_playing;
                self.dispatch_desktop(DesktopCommand::TogglePauseAudioAttachment);
                cx.notify();
                return;
            }
        }

        self.audio_playback_error = None;
        self.pending_audio_play = Some((room_id.clone(), event_id.clone()));
        self.dispatch(CoreCommand::DownloadAttachment { room_id, event_id });
        cx.notify();
    }

    pub fn stop_audio_attachment_playback(&mut self, cx: &mut Context<Self>) {
        self.pending_audio_play = None;
        self.active_audio_playback = None;
        self.dispatch_desktop(DesktopCommand::StopAudioAttachment);
        cx.notify();
    }

    pub fn copy_to_clipboard_with_feedback(
        &mut self,
        feedback_key: String,
        text: String,
        cx: &mut Context<Self>,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copied_feedback_key = Some(feedback_key.clone());
        self.copied_feedback_generation = self.copied_feedback_generation.wrapping_add(1);
        let gen = self.copied_feedback_generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1500))
                .await;
            let _ = this.update(cx, |shell, cx| {
                if shell.copied_feedback_generation == gen
                    && shell.copied_feedback_key.as_deref() == Some(feedback_key.as_str())
                {
                    shell.copied_feedback_key = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub fn ensure_media_requested(&mut self, mxc_uri: &str) {
        if self.media_assets.mark_fetching_if_absent(mxc_uri) {
            self.dispatch(CoreCommand::FetchPublicMedia {
                mxc_uri: mxc_uri.to_owned(),
            });
        }
    }

    pub fn handle_public_media_loaded(
        &mut self,
        mxc_uri: String,
        data: Arc<[u8]>,
        cx: &mut Context<Self>,
    ) {
        self.media_assets.mark_decoding(&mxc_uri);
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let decode_res = bg
                .spawn(async move { decode_bytes_to_render_image(&data, 256) })
                .await;
            let _ = this.update(cx, |shell, cx| {
                match decode_res {
                    Ok((render_img, approx_bytes)) => {
                        shell.media_assets.insert_ready(
                            mxc_uri,
                            render_img,
                            approx_bytes,
                            None,
                            cx,
                        );
                    }
                    Err(reason) => {
                        shell.media_assets.mark_failed(&mxc_uri, reason, None, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn handle_public_media_failed(
        &mut self,
        mxc_uri: String,
        reason: String,
        cx: &mut Context<Self>,
    ) {
        self.media_assets.mark_failed(&mxc_uri, reason, None, cx);
        cx.notify();
    }

    pub fn begin_inline_edit(
        &mut self,
        room_id: String,
        event_id: String,
        current_body: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_redact_target = None;
        self.reaction_picker_target = None;
        self.inline_edit_target = Some((room_id, event_id));
        self.inline_edit_input.update(cx, |inp, cx| {
            inp.set_text(current_body, cx);
        });
        let focus = self.inline_edit_input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        self.sync_timeline_lists();
        cx.notify();
    }

    pub fn cancel_inline_edit(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if self.inline_edit_target.take().is_some() {
            self.inline_edit_input.update(cx, |inp, cx| inp.clear(cx));
            self.sync_timeline_lists();
            if let Some(w) = window {
                self.composer_input
                    .update(cx, |input, cx| input.focus(w, cx));
            }
            cx.notify();
        }
    }

    pub fn save_inline_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((room_id, target_event_id)) = self.inline_edit_target.clone() else {
            return;
        };
        let new_body = self.inline_edit_input.read(cx).text().to_owned();
        if new_body.trim().is_empty() {
            return;
        }
        self.inline_edit_target = None;
        self.inline_edit_input.update(cx, |inp, cx| inp.clear(cx));
        self.sync_timeline_lists();
        self.composer_input
            .update(cx, |input, cx| input.focus(window, cx));
        self.dispatch(CoreCommand::EditMessage {
            room_id,
            target_event_id,
            new_body,
        });
        cx.notify();
    }

    pub fn arm_redact_confirmation(
        &mut self,
        room_id: String,
        event_id: String,
        cx: &mut Context<Self>,
    ) {
        self.inline_edit_target = None;
        self.reaction_picker_target = None;
        self.pending_redact_target = Some((room_id, event_id));
        self.sync_timeline_lists();
        cx.notify();
    }

    pub fn cancel_redact_confirmation(&mut self, cx: &mut Context<Self>) {
        if self.pending_redact_target.take().is_some() {
            self.sync_timeline_lists();
            cx.notify();
        }
    }

    pub fn confirm_redact(&mut self, room_id: String, event_id: String, cx: &mut Context<Self>) {
        self.pending_redact_target = None;
        self.sync_timeline_lists();
        self.dispatch(CoreCommand::RedactMessage {
            room_id,
            target_event_id: event_id,
            reason: None,
        });
        cx.notify();
    }

    pub fn toggle_reaction_picker(
        &mut self,
        room_id: String,
        event_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = (room_id, event_id);
        if self.reaction_picker_target.as_ref() == Some(&target) {
            self.reaction_picker_target = None;
            self.reaction_picker_filter
                .update(cx, |inp, cx| inp.clear(cx));
        } else {
            self.inline_edit_target = None;
            self.pending_redact_target = None;
            self.reaction_picker_target = Some(target);
            self.reaction_picker_filter
                .update(cx, |inp, cx| inp.clear(cx));
            let focus = self.reaction_picker_filter.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
        }
        self.sync_timeline_lists();
        cx.notify();
    }

    pub fn close_reaction_picker(&mut self, cx: &mut Context<Self>) {
        if self.reaction_picker_target.take().is_some() {
            self.reaction_picker_filter
                .update(cx, |inp, cx| inp.clear(cx));
            self.sync_timeline_lists();
            cx.notify();
        }
    }

    pub fn pick_quick_reaction(
        &mut self,
        room_id: String,
        target_event_id: String,
        key: String,
        cx: &mut Context<Self>,
    ) {
        self.reaction_picker_target = None;
        self.reaction_picker_filter
            .update(cx, |inp, cx| inp.clear(cx));
        self.sync_timeline_lists();
        self.dispatch(CoreCommand::ToggleReaction {
            room_id,
            target_event_id,
            key,
        });
        cx.notify();
    }

    pub fn request_private_image_preview(&mut self, room_id: &str, event_id: &str) {
        let key = private_asset_key(room_id, event_id);
        if self.private_image_assets.mark_fetching_if_absent(&key) {
            self.dispatch(CoreCommand::FetchPrivateImagePreview {
                room_id: room_id.to_owned(),
                event_id: event_id.to_owned(),
            });
        }
    }

    pub fn handle_private_image_preview_loaded(
        &mut self,
        room_id: String,
        event_id: String,
        data: Arc<[u8]>,
        cx: &mut Context<Self>,
    ) {
        let key = private_asset_key(&room_id, &event_id);
        self.private_image_assets.mark_decoding(&key);
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let decode_res = bg
                .spawn(async move { decode_bytes_to_render_image(&data, 840) })
                .await;
            let _ = this.update(cx, |shell, cx| {
                match decode_res {
                    Ok((render_img, approx_bytes)) => {
                        shell.private_image_assets.insert_ready(
                            key,
                            render_img,
                            approx_bytes,
                            None,
                            cx,
                        );
                    }
                    Err(reason) => {
                        shell
                            .private_image_assets
                            .mark_failed(&key, reason, None, cx);
                    }
                }
                shell.sync_timeline_lists();
                cx.notify();
            });
        })
        .detach();
    }

    pub fn handle_private_image_preview_failed(
        &mut self,
        room_id: String,
        event_id: String,
        reason: String,
        cx: &mut Context<Self>,
    ) {
        let key = private_asset_key(&room_id, &event_id);
        self.private_image_assets
            .mark_failed(&key, reason, None, cx);
        self.sync_timeline_lists();
        cx.notify();
    }

    pub(super) fn drop_lightbox_state(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut App,
    ) -> bool {
        self.lightbox_generation = self.lightbox_generation.wrapping_add(1);
        if let Some(lb) = self.lightbox.take() {
            if let Some(img) = lb.full_image {
                cx.drop_image(img, window);
            }
            return true;
        }
        false
    }

    pub fn open_lightbox(
        &mut self,
        source: LightboxMediaSource,
        filename: String,
        dimensions: Option<(u32, u32)>,
        placeholder_image: Option<Arc<RenderImage>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Exit path 2: replacing an open lightbox drops its previous dedicated full-res image
        // and invalidates any in-flight async decode from the prior generation.
        let _ = self.drop_lightbox_state(Some(window), cx);
        let gen = self.lightbox_generation;
        self.lightbox = Some(LightboxState::new(
            gen,
            source.clone(),
            filename,
            dimensions,
            placeholder_image,
        ));
        self.dispatch(CoreCommand::FetchLightboxImage {
            request_id: gen,
            source,
        });
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    pub fn close_lightbox(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        // Exit path 1: closing the lightbox drops its dedicated full-res image immediately.
        if self.drop_lightbox_state(window, cx) {
            cx.notify();
        }
    }

    pub fn handle_lightbox_image_loaded(
        &mut self,
        request_id: u64,
        data: Arc<[u8]>,
        cx: &mut Context<Self>,
    ) {
        if !self
            .lightbox
            .as_ref()
            .is_some_and(|lb| lb.generation == request_id)
        {
            return;
        }
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let decode_res = bg
                .spawn(async move { decode_bytes_to_render_image(&data, MAX_SOURCE_DIMENSION) })
                .await;
            let _ = this.update(cx, |shell, cx| match decode_res {
                Ok((render_img, approx_bytes)) => {
                    let sz = render_img.size(0);
                    let w = i32::from(sz.width);
                    let h = i32::from(sz.height);
                    let natural_dims = (w > 0 && h > 0).then_some((w as u32, h as u32));
                    if let Some(img_to_drop) = apply_decoded_lightbox_image(
                        &mut shell.lightbox,
                        shell.lightbox_generation,
                        request_id,
                        render_img,
                        approx_bytes,
                        natural_dims,
                    ) {
                        cx.drop_image(img_to_drop, None);
                    }
                    cx.notify();
                }
                Err(reason) => {
                    if apply_lightbox_error(
                        &mut shell.lightbox,
                        shell.lightbox_generation,
                        request_id,
                        reason,
                    ) {
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub fn handle_lightbox_image_failed(
        &mut self,
        request_id: u64,
        reason: String,
        cx: &mut Context<Self>,
    ) {
        if apply_lightbox_error(
            &mut self.lightbox,
            self.lightbox_generation,
            request_id,
            reason,
        ) {
            cx.notify();
        }
    }

    pub fn handle_lightbox_scroll_wheel(
        &mut self,
        ev: &ScrollEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let (canvas_w, canvas_h) = lightbox_canvas_size(window);
        let Some(lb) = self.lightbox.as_mut() else {
            return;
        };
        let (base_w, base_h) =
            compute_lightbox_base_size(lb.effective_dimensions(), canvas_w, canvas_h);
        let delta_y = f32::from(ev.delta.pixel_delta(px(LIGHTBOX_WHEEL_STEP_PX)).y);
        let cursor_x = f32::from(ev.position.x);
        let cursor_y = f32::from(ev.position.y) - LIGHTBOX_TOOLBAR_HEIGHT;
        if lb.viewport.zoom_at(
            delta_y, cursor_x, cursor_y, base_w, base_h, canvas_w, canvas_h,
        ) {
            cx.notify();
        }
    }

    pub fn start_lightbox_drag(&mut self, pointer_x: f32, pointer_y: f32, cx: &mut Context<Self>) {
        if let Some(lb) = self.lightbox.as_mut() {
            lb.viewport.start_drag(pointer_x, pointer_y);
            cx.notify();
        }
    }

    pub fn update_lightbox_drag(
        &mut self,
        pointer_x: f32,
        pointer_y: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let (canvas_w, canvas_h) = lightbox_canvas_size(window);
        let Some(lb) = self.lightbox.as_mut() else {
            return;
        };
        let (base_w, base_h) =
            compute_lightbox_base_size(lb.effective_dimensions(), canvas_w, canvas_h);
        if lb
            .viewport
            .update_drag(pointer_x, pointer_y, base_w, base_h, canvas_w, canvas_h)
        {
            cx.notify();
        }
    }

    pub fn finish_lightbox_drag(&mut self, cx: &mut Context<Self>) {
        if let Some(lb) = self.lightbox.as_mut() {
            if lb.viewport.finish_drag() {
                cx.notify();
            }
        }
    }

    pub fn reset_lightbox_viewport(&mut self, cx: &mut Context<Self>) {
        if let Some(lb) = self.lightbox.as_mut() {
            if lb.viewport.reset() {
                cx.notify();
            }
        }
    }

    pub fn send_dropped_files(
        &mut self,
        paths: Vec<PathBuf>,
        room_id: String,
        thread_root_event_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if room_id.is_empty() || paths.is_empty() {
            return;
        }
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let loaded = bg
                .spawn(async move {
                    let mut out = Vec::new();
                    for path in paths.into_iter().take(6) {
                        let Ok(meta) = std::fs::metadata(&path) else {
                            continue;
                        };
                        if !meta.is_file() || meta.len() > MAX_DROPPED_ATTACHMENT_BYTES as u64 {
                            continue;
                        }
                        if let Ok(bytes) = std::fs::read(&path) {
                            let filename = path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("attachment.bin")
                                .to_owned();
                            let mime_type = infer_mime_type(&path);
                            out.push((filename, mime_type, Arc::<[u8]>::from(bytes)));
                        }
                    }
                    out
                })
                .await;
            let _ = this.update(cx, |shell, cx| {
                if !loaded.is_empty() {
                    shell.stop_local_typing(cx);
                }
                for (filename, mime_type, bytes) in loaded {
                    shell.dispatch(CoreCommand::SendAttachment {
                        room_id: room_id.clone(),
                        filename,
                        mime_type,
                        bytes,
                        thread_root_event_id: thread_root_event_id.clone(),
                    });
                }
            });
        })
        .detach();
    }
}
