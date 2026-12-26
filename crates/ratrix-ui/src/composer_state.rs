//! Pure presentation-layer state machines and formatters for Composer Power Features:
//! per-room draft hydration/deduplication, staged attachment queues, and voice-note recording.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use ratrix_core::{CoreCommand, RoomDraft};

use crate::desktop_bridge::StagedAttachment;

/// Hard maximum voice-note duration (`300 s` / 5 minutes) matching `ratrix-media`.
pub const VOICE_NOTE_MAX_DURATION_MS: u64 = 300_000;

/// Maximum number of staged attachments retained simultaneously per room.
pub const MAX_STAGED_ATTACHMENTS_PER_ROOM: usize = 16;

/// Formats a byte count into a crisp tabular monospace size label (`B`, `KB`, `MB`).
pub fn format_attachment_size(size_bytes: u64) -> String {
    if size_bytes < 1024 {
        format!("{size_bytes} B")
    } else if size_bytes < 1024 * 1024 {
        let kb = size_bytes.div_ceil(1024).max(1);
        format!("{kb} KB")
    } else {
        format!("{:.1} MB", size_bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Formats optional image dimensions as `WxH` when both edges are positive.
pub fn format_image_dimensions(width: Option<u32>, height: Option<u32>) -> Option<String> {
    match (width, height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some(format!("{w}x{h}")),
        _ => None,
    }
}

/// Formats elapsed and max voice-note duration as tabular `MM:SS / MM:SS`.
pub fn format_voice_note_timer(elapsed_ms: u64, max_ms: u64) -> String {
    let elapsed_secs = (elapsed_ms / 1_000).min(max_ms / 1_000);
    let max_secs = max_ms / 1_000;
    format!(
        "{:02}:{:02} / {:02}:{:02}",
        elapsed_secs / 60,
        elapsed_secs % 60,
        max_secs / 60,
        max_secs % 60
    )
}

use ratrix_core::DmPeerStatus;

/// Exact monochrome notice rendered when the current user's effective power level is below `events_default`.
pub const COMPOSER_NO_SEND_PERMISSION_MESSAGE: &str =
    "You do not have permission to send messages in this room";

/// Returns `true` when sending messages in a room is blocked by an unaccepted DM/room invitation:
/// either an incoming invite not yet accepted by us (`is_invited`), or an outgoing 1:1 DM awaiting
/// the peer's acceptance (`is_direct && dm_peer_status == Some(DmPeerStatus::Invited)`).
#[inline]
pub const fn is_composer_send_blocked(
    is_invited: bool,
    is_direct: bool,
    dm_peer_status: Option<DmPeerStatus>,
) -> bool {
    is_invited || (is_direct && matches!(dm_peer_status, Some(DmPeerStatus::Invited)))
}

/// Returns `true` when sending is blocked either by invitation state OR by insufficient room power level.
#[inline]
pub const fn is_composer_send_blocked_with_permissions(
    is_invited: bool,
    is_direct: bool,
    dm_peer_status: Option<DmPeerStatus>,
    can_send_messages: bool,
) -> bool {
    !can_send_messages || is_composer_send_blocked(is_invited, is_direct, dm_peer_status)
}

/// Returns `true` when an inactive, joined room has a non-empty persisted draft.
#[inline]
pub fn should_show_room_draft_badge(
    room_id: &str,
    active_room_id: &str,
    is_invited: bool,
    draft: Option<&RoomDraft>,
) -> bool {
    !is_invited
        && !room_id.is_empty()
        && room_id != active_room_id
        && draft.is_some_and(|d| !d.is_empty())
}

/// Decides whether `composer_input` and `active_reply_to_id` should be hydrated from `next_draft`.
///
/// - On room switch (`room_changed = true`): always hydrates from `next_draft` (or clears if none).
/// - On background state update (`room_changed = false`): hydrates ONLY once when `next_room_id`
///   has not yet been hydrated AND the user has not typed anything or selected a reply target,
///   guaranteeing active typing is never clobbered.
pub fn decide_draft_hydration(
    room_changed: bool,
    next_room_id: &str,
    next_draft: Option<&RoomDraft>,
    current_input_text: &str,
    current_reply_to: Option<&str>,
    already_hydrated_active_room: bool,
) -> Option<(String, Option<String>)> {
    if next_room_id.trim().is_empty() {
        return room_changed.then(|| (String::new(), None));
    }

    if room_changed {
        let (body, reply) = match next_draft {
            Some(d) => (d.body.clone(), d.reply_to_event_id.clone()),
            None => (String::new(), None),
        };
        return Some((body, reply));
    }

    if !already_hydrated_active_room
        && current_input_text.trim().is_empty()
        && current_reply_to.is_none()
    {
        if let Some(d) = next_draft.filter(|d| !d.is_empty()) {
            return Some((d.body.clone(), d.reply_to_event_id.clone()));
        }
    }

    None
}

/// Trailing debounce interval for `CoreCommand::SetRoomDraft` dispatch.
pub const DRAFT_SYNC_DEBOUNCE: Duration = Duration::from_millis(400);

/// Draft snapshot waiting for the trailing debounce deadline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRoomDraft {
    pub room_id: String,
    pub body: String,
    pub reply_to_event_id: Option<String>,
}

/// Outcome of polling [`DraftDebounceTimer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftDebounceStep {
    /// Keep the timer task alive and check again after this long.
    Sleep(Duration),
    /// Deadline reached: dispatch this draft synchronously and end the task.
    Flush(PendingRoomDraft),
    /// Timer was cancelled/flushed: end the task.
    Idle,
}

/// Trailing debounce state machine for main-room draft sync.
///
/// One timer task serves a whole typing burst (matching `typing_idle.rs`); each keystroke moves
/// the deadline and replaces the pending snapshot. A generation counter advances on every
/// schedule, synchronous flush, and cancel so stale timer generations cannot flush stale drafts.
#[derive(Debug, Default)]
pub struct DraftDebounceTimer {
    deadline: Option<Instant>,
    pending: Option<PendingRoomDraft>,
    task_running: bool,
    generation: u64,
}

impl DraftDebounceTimer {
    /// Re-arms the trailing deadline for `(room_id, body, reply_to_event_id)`.
    /// Returns `true` if the caller must spawn the timer task.
    #[must_use]
    pub fn schedule(
        &mut self,
        now: Instant,
        room_id: &str,
        body: String,
        reply_to_event_id: Option<String>,
    ) -> bool {
        if room_id.trim().is_empty() {
            return false;
        }
        self.pending = Some(PendingRoomDraft {
            room_id: room_id.to_owned(),
            body,
            reply_to_event_id,
        });
        self.deadline = Some(now + DRAFT_SYNC_DEBOUNCE);
        self.generation = self.generation.wrapping_add(1);
        !std::mem::replace(&mut self.task_running, true)
    }

    /// Called by the timer task on start and after every sleep.
    pub fn poll(&mut self, now: Instant) -> DraftDebounceStep {
        match self.deadline {
            Some(deadline) if now < deadline => DraftDebounceStep::Sleep(deadline - now),
            Some(_) => {
                self.deadline = None;
                self.task_running = false;
                match self.pending.take() {
                    Some(pending) => DraftDebounceStep::Flush(pending),
                    None => DraftDebounceStep::Idle,
                }
            }
            None => {
                self.task_running = false;
                DraftDebounceStep::Idle
            }
        }
    }

    /// Synchronously consumes the pending draft and cancels the trailing timer.
    pub fn take_pending(&mut self) -> Option<PendingRoomDraft> {
        self.deadline = None;
        self.generation = self.generation.wrapping_add(1);
        self.pending.take()
    }

    /// Drops the pending draft and cancels the trailing timer.
    pub fn cancel(&mut self) -> Option<PendingRoomDraft> {
        self.take_pending()
    }

    #[inline]
    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    #[inline]
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// Tracks per-room draft synchronization to prevent redundant `CoreCommand::SetRoomDraft` dispatches.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DraftSyncTracker {
    last_dispatched: Option<(String, String, Option<String>)>,
    hydrated_room_id: Option<String>,
}

impl DraftSyncTracker {
    #[inline]
    pub fn is_room_hydrated(&self, room_id: &str) -> bool {
        !room_id.is_empty() && self.hydrated_room_id.as_deref() == Some(room_id)
    }

    #[inline]
    pub fn mark_room_hydrated(&mut self, room_id: &str) {
        if room_id.is_empty() {
            self.hydrated_room_id = None;
        } else {
            self.hydrated_room_id = Some(room_id.to_owned());
        }
    }

    #[inline]
    pub fn record_synced(
        &mut self,
        room_id: &str,
        body: String,
        reply_to_event_id: Option<String>,
    ) {
        self.last_dispatched = Some((room_id.to_owned(), body, reply_to_event_id));
    }

    /// Returns `Some(CoreCommand::SetRoomDraft)` only if `(room_id, body, reply_to_event_id)`
    /// differs from the last synced tuple.
    pub fn next_command_if_changed(
        &mut self,
        room_id: &str,
        body: String,
        reply_to_event_id: Option<String>,
    ) -> Option<CoreCommand> {
        if room_id.trim().is_empty() {
            return None;
        }
        let next = (room_id.to_owned(), body.clone(), reply_to_event_id.clone());
        if self.last_dispatched.as_ref() == Some(&next) {
            return None;
        }
        self.last_dispatched = Some(next);
        Some(CoreCommand::SetRoomDraft {
            room_id: room_id.to_owned(),
            body,
            reply_to_event_id,
        })
    }

    pub fn reset(&mut self) {
        self.last_dispatched = None;
        self.hydrated_room_id = None;
    }
}

/// Per-room queue of staged clipboard/dropped attachments awaiting composer send.
#[derive(Debug, Default, Clone)]
pub struct StagedAttachmentQueue {
    by_room: HashMap<String, Vec<StagedAttachment>>,
}

impl StagedAttachmentQueue {
    pub fn add(&mut self, room_id: &str, items: Vec<StagedAttachment>) {
        if room_id.trim().is_empty() || items.is_empty() {
            return;
        }
        let list = self.by_room.entry(room_id.to_owned()).or_default();
        for item in items {
            if list.len() >= MAX_STAGED_ATTACHMENTS_PER_ROOM {
                break;
            }
            if !list.iter().any(|existing| existing.id == item.id) {
                list.push(item);
            }
        }
    }

    pub fn for_room(&self, room_id: &str) -> &[StagedAttachment] {
        self.by_room.get(room_id).map(Vec::as_slice).unwrap_or(&[])
    }

    pub fn remove(&mut self, room_id: &str, attachment_id: &str) -> bool {
        let Some(list) = self.by_room.get_mut(room_id) else {
            return false;
        };
        let before = list.len();
        list.retain(|item| item.id != attachment_id);
        let removed = list.len() != before;
        if list.is_empty() {
            self.by_room.remove(room_id);
        }
        removed
    }

    pub fn clear_room(&mut self, room_id: &str) -> bool {
        self.by_room.remove(room_id).is_some()
    }

    pub fn take_room(&mut self, room_id: &str) -> Vec<StagedAttachment> {
        self.by_room.remove(room_id).unwrap_or_default()
    }

    pub fn clear_all(&mut self) {
        self.by_room.clear();
    }

    /// Returns `true` if the composer has either non-whitespace text or at least one staged attachment.
    pub fn can_send_composer(&self, room_id: &str, body: &str) -> bool {
        !room_id.trim().is_empty()
            && (!body.trim().is_empty() || !self.for_room(room_id).is_empty())
    }
}

/// Active voice-note recording state locked to the room where `[REC]` was initiated.
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveVoiceNoteRecording {
    pub room_id: String,
    pub reply_to_event_id: Option<String>,
    pub elapsed_ms: u64,
    pub peak_level: f32,
    pub preview_bars: Vec<f32>,
    pub stopping: bool,
}

/// UI state machine for the composer's voice-note recording bar.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct VoiceNoteRecorderUiState {
    pub active: Option<ActiveVoiceNoteRecording>,
    pub error: Option<String>,
}

impl VoiceNoteRecorderUiState {
    #[inline]
    pub fn is_recording(&self) -> bool {
        self.active.is_some()
    }

    /// Locks recording to `room_id` and `reply_to_event_id`; returns `false` if already active.
    pub fn start(&mut self, room_id: String, reply_to_event_id: Option<String>) -> bool {
        if room_id.trim().is_empty() || self.active.is_some() {
            return false;
        }
        self.error = None;
        self.active = Some(ActiveVoiceNoteRecording {
            room_id,
            reply_to_event_id,
            elapsed_ms: 0,
            peak_level: 0.0,
            preview_bars: Vec::new(),
            stopping: false,
        });
        true
    }

    pub fn update_progress(
        &mut self,
        elapsed_ms: u64,
        peak_level: f32,
        preview_bars: Vec<f32>,
    ) -> bool {
        let Some(ref mut active) = self.active else {
            return false;
        };
        active.elapsed_ms = elapsed_ms;
        active.peak_level = peak_level;
        active.preview_bars = preview_bars;
        true
    }

    pub fn mark_stopping(&mut self) -> bool {
        let Some(ref mut active) = self.active else {
            return false;
        };
        if active.stopping {
            return false;
        }
        active.stopping = true;
        true
    }

    /// Consumes the active recording and builds `CoreCommand::SendVoiceNote` targeting the locked room.
    pub fn finish_recorded(
        &mut self,
        filename: String,
        mime_type: String,
        duration_ms: u64,
        waveform: Vec<u16>,
        data: Vec<u8>,
    ) -> Option<CoreCommand> {
        let active = self.active.take()?;
        self.error = None;
        Some(CoreCommand::SendVoiceNote {
            room_id: active.room_id,
            filename,
            mime_type,
            duration_ms,
            waveform,
            data,
            reply_to_event_id: active.reply_to_event_id,
        })
    }

    pub fn finish_cancelled(&mut self) {
        self.active = None;
    }

    pub fn finish_failed(&mut self, message: String) {
        self.active = None;
        self.error = Some(message);
    }

    pub fn dismiss_error(&mut self) {
        self.error = None;
    }

    pub fn reset(&mut self) {
        self.active = None;
        self.error = None;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn sample_attachment(id: &str, name: &str, is_image: bool) -> StagedAttachment {
        StagedAttachment {
            id: id.to_owned(),
            filename: name.to_owned(),
            mime_type: if is_image {
                "image/png".to_owned()
            } else {
                "text/plain".to_owned()
            },
            size_bytes: 2048,
            width: is_image.then_some(1920),
            height: is_image.then_some(1080),
            data: Arc::from(b"payload".as_slice()),
            is_image,
        }
    }

    #[test]
    fn formatting_helpers_format_sizes_dimensions_and_timers() {
        assert_eq!(format_attachment_size(0), "0 B");
        assert_eq!(format_attachment_size(512), "512 B");
        assert_eq!(format_attachment_size(1024), "1 KB");
        assert_eq!(format_attachment_size(245_760), "240 KB");
        assert_eq!(format_attachment_size(1_572_864), "1.5 MB");

        assert_eq!(
            format_image_dimensions(Some(1920), Some(1080)),
            Some("1920x1080".to_owned())
        );
        assert_eq!(format_image_dimensions(Some(0), Some(1080)), None);
        assert_eq!(format_image_dimensions(None, Some(1080)), None);

        assert_eq!(
            format_voice_note_timer(0, VOICE_NOTE_MAX_DURATION_MS),
            "00:00 / 05:00"
        );
        assert_eq!(
            format_voice_note_timer(65_400, VOICE_NOTE_MAX_DURATION_MS),
            "01:05 / 05:00"
        );
        assert_eq!(
            format_voice_note_timer(400_000, VOICE_NOTE_MAX_DURATION_MS),
            "05:00 / 05:00"
        );
    }

    #[test]
    fn draft_hydration_dedup_and_badge_logic_never_clobber_active_typing() {
        let draft = RoomDraft {
            body: "saved draft".to_owned(),
            reply_to_event_id: Some("$ev1".to_owned()),
        };
        // Badge shown only for inactive, joined rooms with non-empty draft.
        assert!(should_show_room_draft_badge(
            "!r1:hs",
            "!r2:hs",
            false,
            Some(&draft)
        ));
        assert!(!should_show_room_draft_badge(
            "!r1:hs",
            "!r1:hs",
            false,
            Some(&draft)
        ));
        assert!(!should_show_room_draft_badge(
            "!r1:hs",
            "!r2:hs",
            true,
            Some(&draft)
        ));
        assert!(!should_show_room_draft_badge(
            "!r1:hs",
            "!r2:hs",
            false,
            Some(&RoomDraft::default())
        ));

        // Room switch always hydrates (or clears when None).
        assert_eq!(
            decide_draft_hydration(true, "!r1:hs", Some(&draft), "stale", None, false),
            Some(("saved draft".to_owned(), Some("$ev1".to_owned())))
        );
        assert_eq!(
            decide_draft_hydration(true, "!r2:hs", None, "stale", None, false),
            Some((String::new(), None))
        );

        // Background tick hydrates once when empty & unhydrated, never when user is typing.
        assert_eq!(
            decide_draft_hydration(false, "!r1:hs", Some(&draft), "", None, false),
            Some(("saved draft".to_owned(), Some("$ev1".to_owned())))
        );
        assert_eq!(
            decide_draft_hydration(false, "!r1:hs", Some(&draft), "", None, true),
            None
        );
        assert_eq!(
            decide_draft_hydration(false, "!r1:hs", Some(&draft), "typing...", None, false),
            None
        );

        // DraftSyncTracker deduplicates identical SetRoomDraft commands.
        let mut tracker = DraftSyncTracker::default();
        assert!(tracker
            .next_command_if_changed("!r1:hs", "hello".to_owned(), None)
            .is_some());
        assert!(tracker
            .next_command_if_changed("!r1:hs", "hello".to_owned(), None)
            .is_none());
        assert!(tracker
            .next_command_if_changed("!r1:hs", "hello".to_owned(), Some("$ev1".to_owned()))
            .is_some());
    }

    #[test]
    fn staged_attachment_queue_manages_items_and_allows_empty_text_send() {
        let mut queue = StagedAttachmentQueue::default();
        assert!(!queue.can_send_composer("!r1:hs", "   "));

        queue.add(
            "!r1:hs",
            vec![
                sample_attachment("a1", "shot.png", true),
                sample_attachment("a1", "dup.png", true),
                sample_attachment("a2", "notes.txt", false),
            ],
        );
        assert_eq!(queue.for_room("!r1:hs").len(), 2);
        assert!(queue.can_send_composer("!r1:hs", ""));

        assert!(queue.remove("!r1:hs", "a1"));
        assert_eq!(queue.for_room("!r1:hs").len(), 1);
        assert_eq!(queue.for_room("!r1:hs")[0].id, "a2");

        let taken = queue.take_room("!r1:hs");
        assert_eq!(taken.len(), 1);
        assert!(queue.for_room("!r1:hs").is_empty());
        assert!(!queue.can_send_composer("!r1:hs", ""));
    }

    #[test]
    fn voice_note_state_machine_locks_target_room_updates_progress_and_resets() {
        let mut rec = VoiceNoteRecorderUiState::default();
        assert!(!rec.is_recording());

        assert!(rec.start("!room-a:hs".to_owned(), Some("$reply1".to_owned())));
        assert!(rec.is_recording());
        assert!(!rec.start("!room-b:hs".to_owned(), None));

        assert!(rec.update_progress(2_500, 0.75, vec![0.1, 0.5, 0.75]));
        assert_eq!(rec.active.as_ref().unwrap().elapsed_ms, 2_500);
        assert_eq!(rec.active.as_ref().unwrap().preview_bars.len(), 3);

        let cmd = rec
            .finish_recorded(
                "voice-note.wav".to_owned(),
                "audio/wav".to_owned(),
                2_500,
                vec![100, 500, 1024],
                vec![1, 2, 3, 4],
            )
            .expect("SendVoiceNote command");
        assert!(!rec.is_recording());
        assert!(matches!(
            cmd,
            CoreCommand::SendVoiceNote {
                room_id,
                reply_to_event_id: Some(ref reply_id),
                duration_ms: 2_500,
                ..
            } if room_id == "!room-a:hs" && reply_id == "$reply1"
        ));

        assert!(rec.start("!room-a:hs".to_owned(), None));
        rec.finish_failed("Mic unavailable".to_owned());
        assert!(!rec.is_recording());
        assert_eq!(rec.error.as_deref(), Some("Mic unavailable"));

        assert!(rec.start("!room-a:hs".to_owned(), None));
        assert!(rec.error.is_none());
        rec.finish_cancelled();
        assert!(!rec.is_recording());
    }

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    #[test]
    fn rapid_keystrokes_coalesce_to_one_draft_dispatch_after_debounce_window() {
        let t0 = Instant::now();
        let mut timer = DraftDebounceTimer::default();
        let mut tracker = DraftSyncTracker::default();
        let mut commands = Vec::new();

        for (i, body) in ["h", "he", "hel", "hell", "hello"].iter().enumerate() {
            let spawn = timer.schedule(t0 + ms(i as u64 * 40), "!r1:hs", (*body).to_owned(), None);
            assert_eq!(
                spawn,
                i == 0,
                "only the first keystroke spawns the timer task"
            );
            assert_eq!(
                timer.poll(t0 + ms(i as u64 * 40)),
                DraftDebounceStep::Sleep(DRAFT_SYNC_DEBOUNCE)
            );
        }

        // Last keystroke at +160 ms; no flush before +560 ms.
        assert_eq!(timer.poll(t0 + ms(559)), DraftDebounceStep::Sleep(ms(1)));
        match timer.poll(t0 + ms(560)) {
            DraftDebounceStep::Flush(pending) => {
                assert_eq!(pending.room_id, "!r1:hs");
                assert_eq!(pending.body, "hello");
                if let Some(cmd) = tracker.next_command_if_changed(
                    &pending.room_id,
                    pending.body,
                    pending.reply_to_event_id,
                ) {
                    commands.push(cmd);
                }
            }
            other => panic!("expected Flush, got {other:?}"),
        }
        assert_eq!(commands.len(), 1);
        assert!(matches!(
            &commands[0],
            CoreCommand::SetRoomDraft { room_id, body, reply_to_event_id: None }
                if room_id == "!r1:hs" && body == "hello"
        ));
        assert_eq!(timer.poll(t0 + ms(600)), DraftDebounceStep::Idle);
    }

    #[test]
    fn flushing_before_room_switch_dispatches_to_previous_room_and_cancels_stale_timer() {
        let t0 = Instant::now();
        let mut timer = DraftDebounceTimer::default();
        let mut tracker = DraftSyncTracker::default();

        assert!(timer.schedule(
            t0,
            "!old:hs",
            "draft in old room".to_owned(),
            Some("$ev1".to_owned())
        ));
        let gen_before = timer.generation();

        let pending = timer.take_pending().expect("pending draft flushed");
        assert_eq!(pending.room_id, "!old:hs");
        assert_eq!(pending.body, "draft in old room");
        assert_eq!(pending.reply_to_event_id.as_deref(), Some("$ev1"));
        assert!(timer.generation() != gen_before);
        assert!(!timer.has_pending());

        let cmd = tracker
            .next_command_if_changed(&pending.room_id, pending.body, pending.reply_to_event_id)
            .expect("previous room command");
        assert!(matches!(
            cmd,
            CoreCommand::SetRoomDraft {
                room_id,
                body,
                reply_to_event_id
            } if room_id == "!old:hs"
                && body == "draft in old room"
                && reply_to_event_id.as_deref() == Some("$ev1")
        ));

        // The stale timer must not emit or match a new room's pending draft.
        assert_eq!(timer.poll(t0 + ms(400)), DraftDebounceStep::Idle);
        assert!(timer.schedule(t0 + ms(500), "!new:hs", "new draft".to_owned(), None));
        assert_eq!(timer.poll(t0 + ms(899)), DraftDebounceStep::Sleep(ms(1)));
        match timer.poll(t0 + ms(900)) {
            DraftDebounceStep::Flush(p) => {
                assert_eq!(p.room_id, "!new:hs");
                assert_eq!(p.body, "new draft");
            }
            other => panic!("expected new room flush, got {other:?}"),
        }
    }

    #[test]
    fn send_and_programmatic_clear_cancel_pending_draft() {
        let t0 = Instant::now();
        let mut timer = DraftDebounceTimer::default();
        assert!(timer.schedule(t0, "!r1:hs", "half typed".to_owned(), None));
        assert!(timer.has_pending());

        let dropped = timer.cancel().expect("pending draft cancelled");
        assert_eq!(dropped.body, "half typed");
        assert!(!timer.has_pending());
        assert_eq!(timer.poll(t0 + ms(400)), DraftDebounceStep::Idle);

        // Re-arming after a clear starts a fresh burst and deadline.
        assert!(timer.schedule(t0 + ms(500), "!r1:hs", "fresh".to_owned(), None));
        assert_eq!(timer.poll(t0 + ms(899)), DraftDebounceStep::Sleep(ms(1)));
        assert!(matches!(
            timer.poll(t0 + ms(900)),
            DraftDebounceStep::Flush(PendingRoomDraft { body, .. }) if body == "fresh"
        ));
    }
}
