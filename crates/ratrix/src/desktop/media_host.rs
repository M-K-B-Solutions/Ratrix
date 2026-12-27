//! Shared platform-agnostic host worker for attachment export and chat audio playback.
//!
//! Runs on `bg_runtime` for both Linux and Windows desktop hosts, keeping disk I/O and
//! `cpal` audio device lifecycle strictly out of `ratrix-ui`.

use std::{
    io::Write,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use ratrix_media::{
    decode_chat_audio_attachment, sanitize_cue_sounds_volume, AudioChannels, CallCue,
    RawAudioFrame, VoiceNoteRecorder, CANONICAL_AUDIO_SAMPLE_RATE_HZ, DEFAULT_CUE_SOUNDS_VOLUME,
};
use ratrix_rtc::{CpalAudioDevice, LocalAudioDevice};
use ratrix_ui::{
    desktop_bridge::{
        detect_staged_attachment_metadata, normalize_clipboard_image_bytes, RingtoneKind,
        MAX_DROPPED_ATTACHMENTS_PER_BATCH, MAX_STAGED_ATTACHMENT_BYTES,
    },
    DesktopEvent, StagedAttachment,
};

const AUDIO_CHUNK_FRAMES_48K: usize = 960; // 20 ms at 48 kHz
const RINGTONE_MAX_DURATION: Duration = Duration::from_secs(65);
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(250);
const VOICE_NOTE_PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const PAUSE_POLL_INTERVAL: Duration = Duration::from_millis(25);
const TAIL_DRAIN_DURATION: Duration = Duration::from_millis(250);
const VOICE_NOTE_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(1_500);

static NEXT_STAGED_ATTACHMENT_ID: AtomicU64 = AtomicU64::new(1);

fn next_staged_attachment_id() -> String {
    let seq = NEXT_STAGED_ATTACHMENT_ID.fetch_add(1, Ordering::Relaxed);
    format!("staged-{seq}")
}

fn format_utc_timestamp_compact(now: SystemTime) -> String {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let sod = (secs % 86_400) as u32;
    let hour = sod / 3_600;
    let minute = (sod % 3_600) / 60;
    let second = sod % 60;

    // Howard Hinnant's civil-from-days algorithm (UTC).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);

    format!("{year:04}{m:02}{d:02}-{hour:02}{minute:02}{second:02}")
}

enum VoiceNoteCommand {
    Stop,
    Cancel,
}

struct ActiveVoiceNoteTask {
    cmd_tx: tokio::sync::oneshot::Sender<VoiceNoteCommand>,
    join: tokio::task::JoinHandle<()>,
}

struct ActiveAudioTask {
    room_id: String,
    event_id: String,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    join: tokio::task::JoinHandle<()>,
}

struct ActiveRingtoneTask {
    stop: Arc<AtomicBool>,
    join: tokio::task::JoinHandle<()>,
}

/// Synthesizes a 48 kHz interleaved stereo PCM chunk (`frame_count * 2` samples) for an
/// incoming ring or outgoing ringback using the modern harmonic [`CallCue`] buffers,
/// scaled by `volume` (`0.0..=1.0`).
pub fn synthesize_ringtone_chunk_scaled(
    kind: RingtoneKind,
    start_frame: u64,
    frame_count: usize,
    volume: f32,
) -> Vec<f32> {
    let cue = match kind {
        RingtoneKind::Incoming => CallCue::RingIncoming,
        RingtoneKind::OutgoingRingback => CallCue::RingOutgoing,
    };
    let buf = cue.samples_48k_stereo();
    let total_frames = (buf.len() / 2) as u64;
    let gain = sanitize_cue_sounds_volume(volume);

    let mut samples = Vec::with_capacity(frame_count * 2);
    if total_frames == 0 || gain <= 0.0 {
        samples.resize(frame_count * 2, 0.0);
        return samples;
    }

    for i in 0..frame_count {
        let phase_frame = (start_frame.saturating_add(i as u64) % total_frames) as usize;
        let idx = phase_frame * 2;
        samples.push(buf[idx] * gain);
        samples.push(buf[idx + 1] * gain);
    }
    samples
}

/// Synthesizes a 48 kHz interleaved stereo PCM chunk (`frame_count * 2` samples) for an
/// incoming ring or outgoing ringback at unity cue scale (`1.0`).
pub fn synthesize_ringtone_chunk(
    kind: RingtoneKind,
    start_frame: u64,
    frame_count: usize,
) -> Vec<f32> {
    synthesize_ringtone_chunk_scaled(kind, start_frame, frame_count, 1.0)
}

/// Shared host media worker handling explicit attachment saves, composer staging,
/// voice-note recording, call ringtones, and inline audio playback.
pub struct DesktopMediaHost {
    evt_tx: flume::Sender<DesktopEvent>,
    ringtone_settings: tokio::sync::watch::Receiver<(f32, bool)>,
    active_audio: Option<ActiveAudioTask>,
    active_voice_note: Option<ActiveVoiceNoteTask>,
    active_ringtone: Option<ActiveRingtoneTask>,
    draining_voice_notes: Vec<tokio::task::JoinHandle<()>>,
}

impl DesktopMediaHost {
    pub fn new(evt_tx: flume::Sender<DesktopEvent>) -> Self {
        let (_tx, rx) = tokio::sync::watch::channel((DEFAULT_CUE_SOUNDS_VOLUME, true));
        Self::with_ringtone_settings(evt_tx, rx)
    }

    pub fn with_ringtone_settings(
        evt_tx: flume::Sender<DesktopEvent>,
        ringtone_settings: tokio::sync::watch::Receiver<(f32, bool)>,
    ) -> Self {
        Self {
            evt_tx,
            ringtone_settings,
            active_audio: None,
            active_voice_note: None,
            active_ringtone: None,
            draining_voice_notes: Vec::new(),
        }
    }

    pub fn handle_save_attachment(&self, path: PathBuf, filename: String, data: Arc<[u8]>) {
        let evt_tx = self.evt_tx.clone();
        tokio::task::spawn_blocking(move || {
            let result = (|| -> Result<String, String> {
                if let Some(parent) = path.parent() {
                    if !parent.as_os_str().is_empty() && !parent.exists() {
                        std::fs::create_dir_all(parent)
                            .map_err(|e| format!("failed creating parent directory: {e}"))?;
                    }
                }
                let mut file = std::fs::File::create(&path)
                    .map_err(|e| format!("failed creating file: {e}"))?;
                file.write_all(&data)
                    .map_err(|e| format!("failed writing file: {e}"))?;
                file.flush()
                    .map_err(|e| format!("failed flushing file: {e}"))?;
                Ok(path.display().to_string())
            })();

            match result {
                Ok(path_display) => {
                    let _ = evt_tx.try_send(DesktopEvent::AttachmentSaved {
                        filename,
                        path_display,
                    });
                }
                Err(reason) => {
                    let _ =
                        evt_tx.try_send(DesktopEvent::AttachmentSaveFailed { filename, reason });
                }
            }
        });
    }

    pub fn handle_read_space_avatar(&self, space_id: String, path: PathBuf) {
        let evt_tx = self.evt_tx.clone();
        tokio::task::spawn_blocking(move || match read_and_validate_space_avatar_file(&path) {
            Ok((data, mime_type)) => {
                let _ = evt_tx.try_send(DesktopEvent::SpaceAvatarFileLoaded {
                    space_id,
                    data,
                    mime_type,
                });
            }
            Err(reason) => {
                let _ =
                    evt_tx.try_send(DesktopEvent::SpaceAvatarFileReadFailed { space_id, reason });
            }
        });
    }

    pub fn handle_open_path(&self, path: PathBuf) {
        let evt_tx = self.evt_tx.clone();
        tokio::task::spawn_blocking(move || {
            #[cfg(target_os = "linux")]
            let mut cmd = {
                let mut c = std::process::Command::new("xdg-open");
                c.arg(&path);
                c
            };
            #[cfg(target_os = "windows")]
            let mut cmd = {
                let mut c = std::process::Command::new("explorer.exe");
                c.arg(&path);
                c
            };

            crate::startup_env::scrub_injected_env(&mut cmd)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());

            if let Err(err) = cmd.spawn() {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "Failed to open path in OS file manager"
                );
                let _ = evt_tx.try_send(DesktopEvent::OpenPathFailed {
                    path_display: path.display().to_string(),
                    reason: err.to_string(),
                });
            }
        });
    }

    pub fn handle_play_audio(
        &mut self,
        room_id: String,
        event_id: String,
        filename: String,
        mime_type: String,
        data: Arc<[u8]>,
    ) {
        self.handle_play_audio_with_device(
            CpalAudioDevice::default(),
            room_id,
            event_id,
            filename,
            mime_type,
            data,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn handle_play_audio_with_device<D: LocalAudioDevice + 'static>(
        &mut self,
        device: D,
        room_id: String,
        event_id: String,
        filename: String,
        mime_type: String,
        data: Arc<[u8]>,
    ) {
        if let Some(prev) = self.active_audio.take() {
            prev.stop.store(true, Ordering::Release);
        }

        let paused = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let join = tokio::spawn(play_audio_task_with_device(
            device,
            room_id.clone(),
            event_id.clone(),
            filename,
            mime_type,
            data,
            Arc::clone(&paused),
            Arc::clone(&stop),
            self.evt_tx.clone(),
        ));

        self.active_audio = Some(ActiveAudioTask {
            room_id,
            event_id,
            paused,
            stop,
            join,
        });
    }

    pub fn handle_toggle_pause_audio(&mut self) {
        if let Some(ref active) = self.active_audio {
            active.paused.fetch_xor(true, Ordering::AcqRel);
        }
    }

    pub fn handle_stop_audio(&mut self) {
        if let Some(active) = self.active_audio.take() {
            active.stop.store(true, Ordering::Release);
            let _ = self.evt_tx.try_send(DesktopEvent::AudioPlaybackFinished {
                room_id: active.room_id,
                event_id: active.event_id,
                error: None,
            });
        }
    }

    pub fn handle_stage_clipboard_image(
        &self,
        bytes: Vec<u8>,
        suggested_filename: Option<String>,
        format_hint: Option<String>,
    ) {
        let evt_tx = self.evt_tx.clone();
        tokio::task::spawn_blocking(move || {
            match stage_clipboard_image_sync(bytes, suggested_filename, format_hint) {
                Ok(attachment) => {
                    let _ = evt_tx.try_send(DesktopEvent::AttachmentsStaged {
                        attachments: vec![attachment],
                    });
                }
                Err(err) => {
                    let _ =
                        evt_tx.try_send(DesktopEvent::AttachmentStageFailed { errors: vec![err] });
                }
            }
        });
    }

    pub fn handle_stage_dropped_paths(&self, paths: Vec<PathBuf>) {
        let evt_tx = self.evt_tx.clone();
        tokio::task::spawn_blocking(move || {
            let (attachments, errors) = stage_dropped_paths_sync(paths);
            if !attachments.is_empty() {
                let _ = evt_tx.try_send(DesktopEvent::AttachmentsStaged { attachments });
            }
            if !errors.is_empty() {
                let _ = evt_tx.try_send(DesktopEvent::AttachmentStageFailed { errors });
            }
        });
    }

    pub fn handle_start_voice_note_recording(&mut self) {
        self.draining_voice_notes.retain(|h| !h.is_finished());
        if let Some(ref active) = self.active_voice_note {
            if !active.join.is_finished() {
                let _ = self
                    .evt_tx
                    .try_send(DesktopEvent::VoiceNoteRecordingFailed {
                        message: "A voice note recording is already in progress.".to_owned(),
                    });
                return;
            }
            self.active_voice_note = None;
        }

        // Pause/stop any active inline audio playback before opening the mic.
        self.handle_stop_audio();

        let (cmd_tx, cmd_rx) = tokio::sync::oneshot::channel();
        let evt_tx = self.evt_tx.clone();
        let join = tokio::spawn(run_voice_note_recording_task(cmd_rx, evt_tx));
        self.active_voice_note = Some(ActiveVoiceNoteTask { cmd_tx, join });
    }

    pub fn handle_stop_voice_note_recording(&mut self) {
        if let Some(active) = self.active_voice_note.take() {
            let _ = active.cmd_tx.send(VoiceNoteCommand::Stop);
            self.draining_voice_notes.push(active.join);
        }
    }

    pub fn handle_cancel_voice_note_recording(&mut self) {
        if let Some(active) = self.active_voice_note.take() {
            let _ = active.cmd_tx.send(VoiceNoteCommand::Cancel);
            self.draining_voice_notes.push(active.join);
        }
    }

    pub fn handle_start_ringtone(&mut self, kind: RingtoneKind) {
        self.handle_start_ringtone_with_device(CpalAudioDevice::default(), kind);
    }

    pub fn handle_start_ringtone_with_device<D: LocalAudioDevice + 'static>(
        &mut self,
        device: D,
        kind: RingtoneKind,
    ) {
        self.handle_stop_ringtone();
        let (volume, enabled) = *self.ringtone_settings.borrow();
        if !enabled || sanitize_cue_sounds_volume(volume) <= 0.0 {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let settings_rx = self.ringtone_settings.clone();
        let join = tokio::spawn(run_ringtone_task_with_device(
            device,
            kind,
            settings_rx,
            Arc::clone(&stop),
        ));
        self.active_ringtone = Some(ActiveRingtoneTask { stop, join });
    }

    pub fn handle_stop_ringtone(&mut self) {
        if let Some(active) = self.active_ringtone.take() {
            active.stop.store(true, Ordering::Release);
            active.join.abort();
        }
    }

    pub fn is_ringtone_active(&self) -> bool {
        self.active_ringtone
            .as_ref()
            .is_some_and(|task| !task.join.is_finished())
    }

    pub async fn shutdown(&mut self) {
        if let Some(active) = self.active_ringtone.take() {
            active.stop.store(true, Ordering::Release);
            let _ = tokio::time::timeout(Duration::from_millis(500), active.join).await;
        }
        if let Some(active) = self.active_audio.take() {
            active.stop.store(true, Ordering::Release);
            let _ = tokio::time::timeout(Duration::from_millis(500), active.join).await;
        }
        let mut voice_note_handles: Vec<tokio::task::JoinHandle<()>> =
            std::mem::take(&mut self.draining_voice_notes);
        if let Some(active) = self.active_voice_note.take() {
            let _ = active.cmd_tx.send(VoiceNoteCommand::Cancel);
            voice_note_handles.push(active.join);
        }
        if !voice_note_handles.is_empty() {
            let abort_handles: Vec<tokio::task::AbortHandle> = voice_note_handles
                .iter()
                .map(tokio::task::JoinHandle::abort_handle)
                .collect();
            let mut join_set = tokio::task::JoinSet::new();
            for handle in voice_note_handles {
                join_set.spawn(async move {
                    let _ = handle.await;
                });
            }
            let drain_result = tokio::time::timeout(VOICE_NOTE_SHUTDOWN_TIMEOUT, async {
                while join_set.join_next().await.is_some() {}
            })
            .await;
            if drain_result.is_err() {
                tracing::warn!(
                    timeout_ms = VOICE_NOTE_SHUTDOWN_TIMEOUT.as_millis() as u64,
                    remaining = join_set.len(),
                    "Timed out draining voice note tasks during shutdown; aborting remaining tasks"
                );
                for abort in abort_handles {
                    abort.abort();
                }
                join_set.abort_all();
            }
        }
    }
}

impl Drop for DesktopMediaHost {
    fn drop(&mut self) {
        if let Some(active) = self.active_ringtone.take() {
            active.stop.store(true, Ordering::Release);
            active.join.abort();
        }
        if let Some(active) = self.active_audio.take() {
            active.stop.store(true, Ordering::Release);
            active.join.abort();
        }
        if let Some(active) = self.active_voice_note.take() {
            let _ = active.cmd_tx.send(VoiceNoteCommand::Cancel);
        }
    }
}

async fn run_ringtone_task_with_device<D: LocalAudioDevice>(
    device: D,
    kind: RingtoneKind,
    ringtone_settings: tokio::sync::watch::Receiver<(f32, bool)>,
    stop: Arc<AtomicBool>,
) {
    let mut session = match device.start_playback_output().await {
        Ok(session) => session,
        Err(err) => {
            tracing::debug!(%err, ?kind, "Ringtone audio output unavailable");
            return;
        }
    };

    let started = Instant::now();
    let mut cursor_frames: u64 = 0;
    let mut ticker = tokio::time::interval(Duration::from_millis(20));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;

    while !stop.load(Ordering::Acquire) && started.elapsed() < RINGTONE_MAX_DURATION {
        let (volume, enabled) = *ringtone_settings.borrow();
        if !enabled {
            break;
        }
        let samples =
            synthesize_ringtone_chunk_scaled(kind, cursor_frames, AUDIO_CHUNK_FRAMES_48K, volume);
        let timestamp_us = (cursor_frames * 1_000_000) / u64::from(CANONICAL_AUDIO_SAMPLE_RATE_HZ);
        if let Ok(frame) = RawAudioFrame::new_48khz(AudioChannels::Stereo, samples, timestamp_us) {
            if session.frames.send_drop_oldest(frame).is_err() {
                break;
            }
        }
        cursor_frames = cursor_frames.saturating_add(AUDIO_CHUNK_FRAMES_48K as u64);
        ticker.tick().await;
    }

    session.stop().await;
}

#[allow(clippy::too_many_arguments)]
async fn play_audio_task_with_device<D: LocalAudioDevice>(
    device: D,
    room_id: String,
    event_id: String,
    filename: String,
    mime_type: String,
    data: Arc<[u8]>,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    evt_tx: flume::Sender<DesktopEvent>,
) {
    let decode_res = tokio::task::spawn_blocking(move || {
        let hint = if mime_type.trim().is_empty() {
            None
        } else {
            Some(mime_type)
        };
        decode_chat_audio_attachment(&data, hint.as_deref())
    })
    .await;

    if stop.load(Ordering::Acquire) {
        return;
    }

    let clip = match decode_res {
        Ok(Ok(clip)) => clip,
        Ok(Err(err)) => {
            let _ = evt_tx.try_send(DesktopEvent::AudioPlaybackFinished {
                room_id,
                event_id,
                error: Some(format!("Decode failed for {filename}: {err}")),
            });
            return;
        }
        Err(err) => {
            let _ = evt_tx.try_send(DesktopEvent::AudioPlaybackFinished {
                room_id,
                event_id,
                error: Some(format!("Audio decode task failed: {err}")),
            });
            return;
        }
    };

    let mut session = match device.start_playback_output().await {
        Ok(session) => session,
        Err(err) => {
            let _ = evt_tx.try_send(DesktopEvent::AudioPlaybackFinished {
                room_id,
                event_id,
                error: Some(format!("Audio output error: {err}")),
            });
            return;
        }
    };

    let total_frames = clip.frame_count();
    let duration_ms = clip.duration_ms;

    let _ = evt_tx.try_send(DesktopEvent::AudioPlaybackProgress {
        room_id: room_id.clone(),
        event_id: event_id.clone(),
        is_playing: true,
        position_ms: 0,
        duration_ms,
    });

    let mut cursor_frames = 0usize;
    let mut last_paused = false;
    let mut last_progress_emit = Instant::now();
    let mut ticker = tokio::time::interval(Duration::from_millis(20));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume the immediate first tick so pacing starts cleanly.
    ticker.tick().await;

    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }

        let is_paused = paused.load(Ordering::Acquire);
        if is_paused != last_paused {
            last_paused = is_paused;
            session.set_output_muted(is_paused);
            let pos_ms =
                ((cursor_frames as u64) * 1_000) / u64::from(CANONICAL_AUDIO_SAMPLE_RATE_HZ);
            let _ = evt_tx.try_send(DesktopEvent::AudioPlaybackProgress {
                room_id: room_id.clone(),
                event_id: event_id.clone(),
                is_playing: !is_paused,
                position_ms: pos_ms.min(duration_ms),
                duration_ms,
            });
            last_progress_emit = Instant::now();
        }

        if is_paused {
            tokio::time::sleep(PAUSE_POLL_INTERVAL).await;
            continue;
        }

        if cursor_frames >= total_frames {
            let mut drained = Duration::ZERO;
            while drained < TAIL_DRAIN_DURATION {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let step = (TAIL_DRAIN_DURATION - drained).min(Duration::from_millis(20));
                tokio::time::sleep(step).await;
                drained += step;
            }
            break;
        }

        let end_frames = (cursor_frames + AUDIO_CHUNK_FRAMES_48K).min(total_frames);
        let slice = &clip.samples_48k_stereo[cursor_frames * 2..end_frames * 2];
        let mut chunk = Vec::with_capacity(AUDIO_CHUNK_FRAMES_48K * 2);
        chunk.extend_from_slice(slice);
        if chunk.len() < AUDIO_CHUNK_FRAMES_48K * 2 {
            chunk.resize(AUDIO_CHUNK_FRAMES_48K * 2, 0.0);
        }
        let timestamp_us =
            ((cursor_frames as u64) * 1_000_000) / u64::from(CANONICAL_AUDIO_SAMPLE_RATE_HZ);
        if let Ok(frame) = RawAudioFrame::new_48khz(AudioChannels::Stereo, chunk, timestamp_us) {
            if session.frames.send_drop_oldest(frame).is_err() {
                break;
            }
        }
        cursor_frames = end_frames;

        if last_progress_emit.elapsed() >= PROGRESS_EMIT_INTERVAL {
            let pos_ms =
                ((cursor_frames as u64) * 1_000) / u64::from(CANONICAL_AUDIO_SAMPLE_RATE_HZ);
            let _ = evt_tx.try_send(DesktopEvent::AudioPlaybackProgress {
                room_id: room_id.clone(),
                event_id: event_id.clone(),
                is_playing: true,
                position_ms: pos_ms.min(duration_ms),
                duration_ms,
            });
            last_progress_emit = Instant::now();
        }

        ticker.tick().await;
    }

    session.stop().await;

    if !stop.load(Ordering::Acquire) {
        let _ = evt_tx.try_send(DesktopEvent::AudioPlaybackFinished {
            room_id,
            event_id,
            error: None,
        });
    }
}

/// Reads and validates a local avatar image file (PNG, JPEG, WebP, or GIF, max 8 MiB),
/// normalizing `file://` portal URIs first.
pub fn read_and_validate_space_avatar_file(
    path: &std::path::Path,
) -> Result<(Vec<u8>, String), String> {
    let normalized = ratrix_core::normalize_local_pathbuf(path)?;
    let meta = std::fs::metadata(&normalized)
        .map_err(|e| format!("Failed to inspect selected avatar file: {e}"))?;
    if meta.len() > ratrix_core::MAX_SPACE_AVATAR_BYTES as u64 {
        return Err(format!(
            "Avatar image must be {} MiB or smaller.",
            ratrix_core::MAX_SPACE_AVATAR_BYTES / (1024 * 1024)
        ));
    }
    let bytes = std::fs::read(&normalized)
        .map_err(|e| format!("Failed to read selected avatar file: {e}"))?;
    let mime_type = ratrix_core::validate_space_avatar_bytes(&bytes)?;
    Ok((bytes, mime_type.to_owned()))
}

/// Validates and normalizes clipboard image bytes to PNG, returning a [`StagedAttachment`].
pub fn stage_clipboard_image_sync(
    bytes: Vec<u8>,
    suggested_filename: Option<String>,
    format_hint: Option<String>,
) -> Result<StagedAttachment, String> {
    let normalized = normalize_clipboard_image_bytes(
        &bytes,
        format_hint.as_deref(),
        MAX_STAGED_ATTACHMENT_BYTES,
    )?;
    let filename = sanitize_clipboard_png_filename(suggested_filename.as_deref());
    let size_bytes = normalized.png_bytes.len() as u64;
    Ok(StagedAttachment {
        id: next_staged_attachment_id(),
        filename,
        mime_type: "image/png".to_owned(),
        size_bytes,
        width: Some(normalized.width),
        height: Some(normalized.height),
        data: Arc::from(normalized.png_bytes.into_boxed_slice()),
        is_image: true,
    })
}

fn sanitize_clipboard_png_filename(suggested: Option<&str>) -> String {
    if let Some(raw) = suggested.map(str::trim).filter(|s| !s.is_empty()) {
        let base = std::path::Path::new(raw)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(stem) = base {
            let clean: String = stem
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            if !clean.is_empty() {
                return format!("{clean}.png");
            }
        }
    }
    format!(
        "paste-{}.png",
        format_utc_timestamp_compact(SystemTime::now())
    )
}

/// Validates and stages a batch of dropped file paths off the UI thread.
/// Caps batches to [`MAX_DROPPED_ATTACHMENTS_PER_BATCH`] and reports clear per-file errors.
pub fn stage_dropped_paths_sync(paths: Vec<PathBuf>) -> (Vec<StagedAttachment>, Vec<String>) {
    let mut staged = Vec::new();
    let mut errors = Vec::new();

    if paths.is_empty() {
        return (staged, errors);
    }
    if paths.len() > MAX_DROPPED_ATTACHMENTS_PER_BATCH {
        errors.push(format!(
            "Too many files dropped at once (max {MAX_DROPPED_ATTACHMENTS_PER_BATCH} per batch; extra files ignored)."
        ));
    }

    for raw_path in paths.into_iter().take(MAX_DROPPED_ATTACHMENTS_PER_BATCH) {
        let path = match ratrix_core::normalize_local_pathbuf(&raw_path) {
            Ok(p) => p,
            Err(err) => {
                errors.push(err);
                continue;
            }
        };
        let display_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| path.display().to_string());

        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(err) => {
                errors.push(format!("Failed to inspect `{display_name}`: {err}"));
                continue;
            }
        };
        if meta.is_dir() {
            errors.push(format!(
                "`{display_name}` is a directory (only files can be attached)."
            ));
            continue;
        }
        if !meta.is_file() {
            errors.push(format!("`{display_name}` is not a regular file."));
            continue;
        }
        if meta.len() == 0 {
            errors.push(format!("`{display_name}` is empty (0 bytes)."));
            continue;
        }
        if meta.len() > MAX_STAGED_ATTACHMENT_BYTES as u64 {
            errors.push(format!(
                "`{display_name}` exceeds {} MiB attachment limit.",
                MAX_STAGED_ATTACHMENT_BYTES / (1024 * 1024)
            ));
            continue;
        }

        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(err) => {
                errors.push(format!("Failed reading `{display_name}`: {err}"));
                continue;
            }
        };
        if bytes.is_empty() {
            errors.push(format!("`{display_name}` is empty (0 bytes)."));
            continue;
        }
        if bytes.len() > MAX_STAGED_ATTACHMENT_BYTES {
            errors.push(format!(
                "`{display_name}` exceeds {} MiB attachment limit.",
                MAX_STAGED_ATTACHMENT_BYTES / (1024 * 1024)
            ));
            continue;
        }

        let (mime_type, dims, is_image) = detect_staged_attachment_metadata(&path, &bytes);
        let size_bytes = bytes.len() as u64;
        staged.push(StagedAttachment {
            id: next_staged_attachment_id(),
            filename: display_name,
            mime_type,
            size_bytes,
            width: dims.map(|(w, _)| w),
            height: dims.map(|(_, h)| h),
            data: Arc::from(bytes.into_boxed_slice()),
            is_image,
        });
    }

    (staged, errors)
}

async fn run_voice_note_recording_task(
    mut cmd_rx: tokio::sync::oneshot::Receiver<VoiceNoteCommand>,
    evt_tx: flume::Sender<DesktopEvent>,
) {
    let recorder = match tokio::task::spawn_blocking(VoiceNoteRecorder::start).await {
        Ok(Ok(rec)) => rec,
        Ok(Err(err)) => {
            let _ = evt_tx.try_send(DesktopEvent::VoiceNoteRecordingFailed {
                message: err.to_string(),
            });
            return;
        }
        Err(err) => {
            let _ = evt_tx.try_send(DesktopEvent::VoiceNoteRecordingFailed {
                message: format!("Voice note startup task failed: {err}"),
            });
            return;
        }
    };

    let mut ticker = tokio::time::interval(VOICE_NOTE_PROGRESS_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;

    enum Outcome {
        Stop,
        Cancel,
    }

    let outcome = loop {
        tokio::select! {
            cmd = &mut cmd_rx => {
                match cmd {
                    Ok(VoiceNoteCommand::Stop) => break Outcome::Stop,
                    Ok(VoiceNoteCommand::Cancel) | Err(_) => break Outcome::Cancel,
                }
            }
            _ = ticker.tick() => {
                let tel = recorder.telemetry();
                let _ = evt_tx.try_send(DesktopEvent::VoiceNoteRecordingProgress {
                    elapsed_ms: tel.elapsed_ms,
                    peak_level: tel.peak_level,
                    preview_bars: tel.preview_bars,
                });
                if tel.reached_max_duration {
                    break Outcome::Stop;
                }
            }
        }
    };

    match outcome {
        Outcome::Cancel => {
            let _ = tokio::task::spawn_blocking(move || recorder.cancel()).await;
            let _ = evt_tx.try_send(DesktopEvent::VoiceNoteRecordingCancelled);
        }
        Outcome::Stop => {
            let res = tokio::task::spawn_blocking(move || recorder.stop()).await;
            match res {
                Ok(Ok(note)) => {
                    let filename = format!(
                        "voice-note-{}.wav",
                        format_utc_timestamp_compact(SystemTime::now())
                    );
                    let _ = evt_tx.try_send(DesktopEvent::VoiceNoteRecorded {
                        filename,
                        mime_type: note.mime_type,
                        duration_ms: note.duration_ms,
                        waveform: note.waveform,
                        data: note.data,
                    });
                }
                Ok(Err(err)) => {
                    let _ = evt_tx.try_send(DesktopEvent::VoiceNoteRecordingFailed {
                        message: err.to_string(),
                    });
                }
                Err(err) => {
                    let _ = evt_tx.try_send(DesktopEvent::VoiceNoteRecordingFailed {
                        message: format!("Voice note finalize task failed: {err}"),
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{atomic::AtomicBool, Arc};

    use ratrix_rtc::NullAudioDevice;
    use ratrix_ui::DesktopEvent;

    use super::{play_audio_task_with_device, DesktopMediaHost};

    fn build_short_wav() -> Vec<u8> {
        let num_samples: u32 = 960;
        let data_bytes: u32 = num_samples * 2;
        let riff_size: u32 = 36 + data_bytes;
        let mut out = Vec::with_capacity(44 + data_bytes as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_size.to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM format
        out.extend_from_slice(&1u16.to_le_bytes()); // mono
        out.extend_from_slice(&48_000u32.to_le_bytes()); // sample rate
        out.extend_from_slice(&(48_000u32 * 2).to_le_bytes()); // byte rate
        out.extend_from_slice(&2u16.to_le_bytes()); // block align
        out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..num_samples {
            let s = ((i as f32 / 48_000.0) * 440.0 * std::f32::consts::TAU).sin() * 8000.0;
            out.extend_from_slice(&(s as i16).to_le_bytes());
        }
        out
    }

    #[tokio::test]
    async fn save_attachment_writes_bytes_and_reports_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (evt_tx, evt_rx) = flume::bounded(8);
        let host = DesktopMediaHost::new(evt_tx);

        let target = dir.path().join("nested").join("voice.ogg");
        host.handle_save_attachment(
            target.clone(),
            "voice.ogg".to_owned(),
            Arc::from(b"hello-audio".as_slice()),
        );
        let evt = evt_rx.recv_async().await.expect("save event");
        match evt {
            DesktopEvent::AttachmentSaved {
                filename,
                path_display,
            } => {
                assert_eq!(filename, "voice.ogg");
                assert_eq!(path_display, target.display().to_string());
                assert_eq!(std::fs::read(&target).expect("read saved"), b"hello-audio");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Writing to an existing directory path must fail cleanly.
        host.handle_save_attachment(
            dir.path().to_path_buf(),
            "dir.bin".to_owned(),
            Arc::from(b"x".as_slice()),
        );
        let err_evt = evt_rx.recv_async().await.expect("save error event");
        assert!(matches!(
            err_evt,
            DesktopEvent::AttachmentSaveFailed { filename, .. } if filename == "dir.bin"
        ));
    }

    #[tokio::test]
    async fn audio_playback_task_streams_valid_wav_and_reports_corrupt_bytes() {
        let (evt_tx, evt_rx) = flume::bounded(16);
        let paused = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));

        let wav = Arc::from(build_short_wav().into_boxed_slice());
        play_audio_task_with_device(
            NullAudioDevice,
            "!room:example.org".to_owned(),
            "$ev1".to_owned(),
            "clip.wav".to_owned(),
            "audio/wav".to_owned(),
            wav,
            paused.clone(),
            stop.clone(),
            evt_tx.clone(),
        )
        .await;

        let mut saw_progress = false;
        let mut saw_finished_ok = false;
        while let Ok(ev) = evt_rx.try_recv() {
            match ev {
                DesktopEvent::AudioPlaybackProgress {
                    is_playing,
                    duration_ms,
                    ..
                } => {
                    assert!(is_playing);
                    assert!(duration_ms >= 15);
                    saw_progress = true;
                }
                DesktopEvent::AudioPlaybackFinished { error, .. } => {
                    assert!(error.is_none());
                    saw_finished_ok = true;
                }
                _ => {}
            }
        }
        assert!(saw_progress);
        assert!(saw_finished_ok);

        play_audio_task_with_device(
            NullAudioDevice,
            "!room:example.org".to_owned(),
            "$ev2".to_owned(),
            "bad.ogg".to_owned(),
            "audio/ogg".to_owned(),
            Arc::from(b"not-valid-audio".as_slice()),
            paused,
            stop,
            evt_tx,
        )
        .await;
        let err_evt = evt_rx.recv_async().await.expect("decode err event");
        assert!(matches!(
            err_evt,
            DesktopEvent::AudioPlaybackFinished { error: Some(_), .. }
        ));
    }

    #[test]
    fn read_and_validate_space_avatar_file_accepts_png_and_rejects_invalid() {
        let dir = tempfile::tempdir().expect("tempdir");
        let valid_path = dir.path().join("avatar.png");
        let mut png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
        png_bytes.extend_from_slice(&[0u8; 16]);
        std::fs::write(&valid_path, &png_bytes).expect("write png");

        let (bytes, mime) =
            super::read_and_validate_space_avatar_file(&valid_path).expect("valid png");
        assert_eq!(bytes, png_bytes);
        assert_eq!(mime, "image/png");

        let invalid_path = dir.path().join("not_image.txt");
        std::fs::write(&invalid_path, b"not an image").expect("write txt");
        assert!(super::read_and_validate_space_avatar_file(&invalid_path).is_err());
    }

    const TINY_1X1_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x60,
        0x60, 0x60, 0xF8, 0x0F, 0x00, 0x01, 0x04, 0x01, 0x00, 0x5F, 0xE5, 0xC3, 0x4B, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    #[test]
    fn stage_clipboard_image_validates_and_normalizes_filename() {
        let staged_png = super::stage_clipboard_image_sync(
            TINY_1X1_PNG.to_vec(),
            None,
            Some("image/png".to_owned()),
        )
        .expect("stage png clipboard image");
        assert_eq!(staged_png.mime_type, "image/png");
        assert_eq!(staged_png.width, Some(1));
        assert_eq!(staged_png.height, Some(1));
        assert!(staged_png.is_image);
        assert!(staged_png.filename.starts_with("paste-"));
        assert!(staged_png.filename.ends_with(".png"));
        assert!(staged_png.data.starts_with(b"\x89PNG\r\n\x1a\n"));

        let staged_named = super::stage_clipboard_image_sync(
            TINY_1X1_PNG.to_vec(),
            Some("screenshot.jpg".to_owned()),
            None,
        )
        .expect("stage named clipboard image");
        assert_eq!(staged_named.filename, "screenshot.png");
        let cmd = staged_named.into_send_command("!r1:example.org".to_owned(), None);
        assert!(matches!(
            cmd,
            ratrix_core::CoreCommand::SendAttachment { filename, mime_type, .. }
                if filename == "screenshot.png" && mime_type == "image/png"
        ));

        // Rejects empty and corrupt bytes.
        assert!(super::stage_clipboard_image_sync(Vec::new(), None, None).is_err());
        assert!(super::stage_clipboard_image_sync(b"not-an-image".to_vec(), None, None).is_err());
    }

    #[test]
    fn stage_dropped_paths_validates_files_rejects_dirs_and_caps_batch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let subdir = dir.path().join("folder");
        std::fs::create_dir_all(&subdir).expect("create subdir");

        let txt_path = dir.path().join("notes.txt");
        std::fs::write(&txt_path, b"hello attachment").expect("write txt");

        let png_path = dir.path().join("photo.png");
        std::fs::write(&png_path, TINY_1X1_PNG).expect("write png");

        let empty_path = dir.path().join("empty.bin");
        std::fs::write(&empty_path, b"").expect("write empty");

        let missing_path = dir.path().join("missing.bin");

        let (staged, errors) = super::stage_dropped_paths_sync(vec![
            txt_path,
            png_path,
            subdir,
            empty_path,
            missing_path,
        ]);
        assert_eq!(staged.len(), 2);
        assert_eq!(errors.len(), 3);
        assert_eq!(staged[0].filename, "notes.txt");
        assert!(!staged[0].is_image);
        assert_eq!(staged[0].mime_type, "text/plain");
        assert_eq!(staged[1].filename, "photo.png");
        assert!(staged[1].is_image);
        assert_eq!(staged[1].width, Some(1));
        assert_eq!(staged[1].height, Some(1));

        // Oversize file rejection using sparse file metadata check.
        let huge_path = dir.path().join("huge.bin");
        let huge_file = std::fs::File::create(&huge_path).expect("create huge");
        huge_file
            .set_len(ratrix_ui::MAX_STAGED_ATTACHMENT_BYTES as u64 + 1)
            .expect("set_len");
        let (staged_huge, huge_errors) = super::stage_dropped_paths_sync(vec![huge_path]);
        assert!(staged_huge.is_empty());
        assert_eq!(huge_errors.len(), 1);
        assert!(huge_errors[0].contains("exceeds"));

        // Batch cap (> 8 files) stages first 8 and emits a batch error.
        let mut batch = Vec::new();
        for i in 0..10 {
            let p = dir.path().join(format!("f{i}.txt"));
            std::fs::write(&p, b"ok").expect("write batch file");
            batch.push(p);
        }
        let (batch_staged, batch_errors) = super::stage_dropped_paths_sync(batch);
        assert_eq!(
            batch_staged.len(),
            ratrix_ui::MAX_DROPPED_ATTACHMENTS_PER_BATCH
        );
        assert_eq!(batch_errors.len(), 1);
    }

    #[tokio::test]
    async fn synthesized_ringtone_respects_cadence_and_stops_cleanly() {
        use ratrix_ui::desktop_bridge::RingtoneKind;

        let on_chunk = super::synthesize_ringtone_chunk(RingtoneKind::Incoming, 12_000, 960);
        assert_eq!(on_chunk.len(), 960 * 2);
        assert!(on_chunk.iter().any(|&s| s.abs() > 0.01));
        assert!(on_chunk.iter().all(|&s| s.abs() <= 0.50));

        // After ~1.1 s motif, frame 60_000.. (1.25 s) is in the silent cadence gap for Incoming.
        let off_chunk = super::synthesize_ringtone_chunk(RingtoneKind::Incoming, 60_000, 960);
        assert!(off_chunk.iter().all(|&s| s.abs() < 1e-4));

        // OutgoingRingback has ~0.85 s pulse + ~2.15 s silence (quiet at 1.5 s = 72_000).
        let ringback_off =
            super::synthesize_ringtone_chunk(RingtoneKind::OutgoingRingback, 72_000, 960);
        assert!(ringback_off.iter().all(|&s| s.abs() < 1e-4));

        // Disabled ringtone setting skips opening any playback stream.
        let (evt_tx, _evt_rx) = flume::bounded(4);
        let (_settings_tx, settings_rx) = tokio::sync::watch::channel((0.8_f32, false));
        let mut disabled_host = DesktopMediaHost::with_ringtone_settings(evt_tx, settings_rx);
        disabled_host.handle_start_ringtone_with_device(NullAudioDevice, RingtoneKind::Incoming);
        assert!(!disabled_host.is_ringtone_active());
        disabled_host.shutdown().await;

        let (evt_tx, _evt_rx) = flume::bounded(4);
        let mut host = DesktopMediaHost::new(evt_tx);
        host.handle_start_ringtone_with_device(NullAudioDevice, RingtoneKind::Incoming);
        assert!(host.is_ringtone_active());
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        host.handle_stop_ringtone();
        assert!(!host.is_ringtone_active());
        host.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_drains_slow_voice_notes_in_parallel_with_timeout() {
        let (evt_tx, _evt_rx) = flume::bounded(4);
        let mut host = DesktopMediaHost::new(evt_tx);
        let mut abort_handles = Vec::new();
        for _ in 0..3 {
            let handle = tokio::spawn(async {
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            });
            abort_handles.push(handle.abort_handle());
            host.draining_voice_notes.push(handle);
        }

        let started = std::time::Instant::now();
        host.shutdown().await;
        assert!(started.elapsed() < std::time::Duration::from_millis(2_500));
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        for abort in &abort_handles {
            assert!(abort.is_finished());
        }
    }

    #[test]
    fn space_avatar_and_dropped_paths_decode_percent_encoded_file_uris() {
        let dir = tempfile::tempdir().expect("tempdir");
        let spaced = dir.path().join("my avatar pic.png");
        std::fs::write(&spaced, TINY_1X1_PNG).expect("write png");
        let raw_str = spaced.to_string_lossy().replace('\\', "/");
        let uri_str = format!(
            "file://{}{}",
            if raw_str.starts_with('/') { "" } else { "/" },
            raw_str.replace(' ', "%20")
        );
        let uri_path = std::path::PathBuf::from(&uri_str);

        let (bytes, mime) =
            super::read_and_validate_space_avatar_file(&uri_path).expect("read via file:// uri");
        assert_eq!(bytes, TINY_1X1_PNG);
        assert_eq!(mime, "image/png");

        let (staged, errors) = super::stage_dropped_paths_sync(vec![uri_path]);
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].filename, "my avatar pic.png");
        assert!(staged[0].is_image);
    }
}
