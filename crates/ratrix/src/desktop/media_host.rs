//! Shared platform-agnostic host worker for attachment export and chat audio playback.
//!
//! Runs on `bg_runtime` for both Linux and Windows desktop hosts, keeping disk I/O and
//! `cpal` audio device lifecycle strictly out of `ratrix-ui`.

use std::{
    io::Write,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use ratrix_media::{
    decode_chat_audio_attachment, AudioChannels, RawAudioFrame, CANONICAL_AUDIO_SAMPLE_RATE_HZ,
};
use ratrix_rtc::{CpalAudioDevice, LocalAudioDevice};
use ratrix_ui::DesktopEvent;

const AUDIO_CHUNK_FRAMES_48K: usize = 960; // 20 ms at 48 kHz
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(250);
const PAUSE_POLL_INTERVAL: Duration = Duration::from_millis(25);
const TAIL_DRAIN_DURATION: Duration = Duration::from_millis(60);

struct ActiveAudioTask {
    room_id: String,
    event_id: String,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    join: tokio::task::JoinHandle<()>,
}

/// Shared host media worker handling explicit attachment saves and inline audio playback.
pub struct DesktopMediaHost {
    evt_tx: flume::Sender<DesktopEvent>,
    active_audio: Option<ActiveAudioTask>,
}

impl DesktopMediaHost {
    pub fn new(evt_tx: flume::Sender<DesktopEvent>) -> Self {
        Self {
            evt_tx,
            active_audio: None,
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

    pub async fn shutdown(&mut self) {
        if let Some(active) = self.active_audio.take() {
            active.stop.store(true, Ordering::Release);
            let _ = tokio::time::timeout(Duration::from_millis(500), active.join).await;
        }
    }
}

impl Drop for DesktopMediaHost {
    fn drop(&mut self) {
        if let Some(active) = self.active_audio.take() {
            active.stop.store(true, Ordering::Release);
            active.join.abort();
        }
    }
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
                tokio::time::sleep(Duration::from_millis(20)).await;
                drained += Duration::from_millis(20);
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

/// Reads and validates a local Space avatar image file (PNG, JPEG, or WebP, max 8 MiB).
pub fn read_and_validate_space_avatar_file(
    path: &std::path::Path,
) -> Result<(Vec<u8>, String), String> {
    let meta = std::fs::metadata(path)
        .map_err(|e| format!("Failed to inspect selected avatar file: {e}"))?;
    if meta.len() > ratrix_core::MAX_SPACE_AVATAR_BYTES as u64 {
        return Err(format!(
            "Space avatar image must be {} MiB or smaller.",
            ratrix_core::MAX_SPACE_AVATAR_BYTES / (1024 * 1024)
        ));
    }
    let bytes =
        std::fs::read(path).map_err(|e| format!("Failed to read selected avatar file: {e}"))?;
    let mime_type = ratrix_core::validate_space_avatar_bytes(&bytes)?;
    Ok((bytes, mime_type.to_owned()))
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
}
