//! Soundboard decoded-clip LRU cache, lazy playback handle lifecycle,
//! and clip trigger helpers.

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    pin::Pin,
    sync::Arc,
};

use ratrix_media::DecodedSoundClip;
use ratrix_rtc::{sender_audio_key, RtcError, SoundboardPlaybackHandle, SoundboardReverseTap};
use ratrix_ui::RtcViewEvent;
use tokio::sync::mpsc;

pub(super) const DECODED_CLIP_LRU_MAX_ENTRIES: usize = 16;
pub(super) const DECODED_CLIP_LRU_MAX_BYTES: usize = 16 * 1024 * 1024;
pub(super) const SOUNDBOARD_FETCH_CONCURRENCY: usize = 4;
pub(super) const MAX_PENDING_SOUNDBOARD_CLIPS: usize = 8;

pub(super) struct DecodedPlayJob {
    pub(super) url: String,
    pub(super) shortcode: String,
    pub(super) sender_participant_id: String,
    pub(super) sender_user_id: String,
    pub(super) is_local: bool,
    pub(super) clip: Arc<DecodedSoundClip>,
}

struct DecodedClipEntry {
    clip: Arc<DecodedSoundClip>,
    approx_bytes: usize,
}

/// Bounded in-memory LRU cache for already-decoded 48 kHz stereo PCM soundboard clips.
pub(super) struct DecodedClipLru {
    entries: HashMap<String, DecodedClipEntry>,
    order: VecDeque<String>,
    total_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl DecodedClipLru {
    pub(super) fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    pub(super) fn get(&mut self, url: &str) -> Option<Arc<DecodedSoundClip>> {
        let clip = self.entries.get(url)?.clip.clone();
        self.touch(url);
        Some(clip)
    }

    pub(super) fn insert(&mut self, url: String, clip: Arc<DecodedSoundClip>) {
        let approx_bytes = clip
            .samples_48k_stereo
            .len()
            .saturating_mul(std::mem::size_of::<f32>());
        if approx_bytes > self.max_bytes {
            return;
        }
        if let Some(old) = self.entries.remove(&url) {
            self.total_bytes = self.total_bytes.saturating_sub(old.approx_bytes);
            self.order.retain(|k| k != &url);
        }
        self.entries
            .insert(url.clone(), DecodedClipEntry { clip, approx_bytes });
        self.order.push_back(url);
        self.total_bytes = self.total_bytes.saturating_add(approx_bytes);

        while self.entries.len() > self.max_entries || self.total_bytes > self.max_bytes {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.approx_bytes);
            }
        }
    }

    fn touch(&mut self, url: &str) {
        self.order.retain(|k| k != url);
        self.order.push_back(url.to_owned());
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.order.clear();
        self.order.shrink_to_fit();
        self.total_bytes = 0;
    }
}

pub(super) trait SoundboardOutputBackend: Send + 'static {
    fn play_clip(&self, clip: Arc<DecodedSoundClip>, sender_key: u64);
    fn play_cue(&self, _clip: Arc<DecodedSoundClip>, _gain: f32, _bypass_deafen: bool) {}
    fn mute_sender_now(&self, sender_key: u64);
    fn stop_all(&self);
    fn set_master_volume(&self, volume: f32);
    fn set_deafened(&self, deafened: bool);
    fn is_alive(&self) -> bool {
        true
    }
    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

impl SoundboardOutputBackend for SoundboardPlaybackHandle {
    fn play_clip(&self, clip: Arc<DecodedSoundClip>, sender_key: u64) {
        SoundboardPlaybackHandle::play_clip(self, clip, sender_key);
    }

    fn play_cue(&self, clip: Arc<DecodedSoundClip>, gain: f32, bypass_deafen: bool) {
        SoundboardPlaybackHandle::play_cue(self, clip, gain, bypass_deafen);
    }

    fn mute_sender_now(&self, sender_key: u64) {
        SoundboardPlaybackHandle::mute_sender_now(self, sender_key);
    }

    fn stop_all(&self) {
        SoundboardPlaybackHandle::stop_all(self);
    }

    fn set_master_volume(&self, volume: f32) {
        SoundboardPlaybackHandle::set_master_volume(self, volume);
    }

    fn set_deafened(&self, deafened: bool) {
        SoundboardPlaybackHandle::set_deafened(self, deafened);
    }

    fn is_alive(&self) -> bool {
        SoundboardPlaybackHandle::is_alive(self)
    }

    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(SoundboardPlaybackHandle::stop_async(self))
    }
}

enum PendingSoundboardItem {
    Clip(DecodedPlayJob),
    Cue {
        clip: Arc<DecodedSoundClip>,
        gain: f32,
        bypass_deafen: bool,
    },
}

enum LazySoundboardState<H> {
    Unopened,
    Opening {
        generation: u64,
        pending: VecDeque<PendingSoundboardItem>,
    },
    Ready(H),
}

pub(super) struct LazySoundboardSlot<H> {
    state: LazySoundboardState<H>,
    generation: u64,
    master_volume: f32,
    deafened: bool,
    output_device: Option<String>,
    reverse_tap: Option<SoundboardReverseTap>,
}

impl<H: SoundboardOutputBackend> LazySoundboardSlot<H> {
    pub(super) fn new(master_volume: f32, deafened: bool, output_device: Option<String>) -> Self {
        Self {
            state: LazySoundboardState::Unopened,
            generation: 0,
            master_volume,
            deafened,
            output_device,
            reverse_tap: None,
        }
    }

    pub(super) fn with_reverse_tap(mut self, tap: SoundboardReverseTap) -> Self {
        self.reverse_tap = Some(tap);
        self
    }

    #[inline]
    pub(super) fn needs_open(&self) -> bool {
        matches!(self.state, LazySoundboardState::Unopened)
    }

    pub(super) fn begin_open(&mut self) -> Option<(u64, f32, bool, Option<String>)> {
        if !matches!(self.state, LazySoundboardState::Unopened) {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        let gen = self.generation;
        self.state = LazySoundboardState::Opening {
            generation: gen,
            pending: VecDeque::new(),
        };
        Some((
            gen,
            self.master_volume,
            self.deafened,
            self.output_device.clone(),
        ))
    }

    pub(super) fn set_deafened(&mut self, deafened: bool) {
        self.deafened = deafened;
        if let LazySoundboardState::Ready(sb) = &self.state {
            sb.set_deafened(deafened);
        }
    }

    pub(super) fn set_master_volume(&mut self, volume: f32) {
        self.master_volume = volume;
        if let LazySoundboardState::Ready(sb) = &self.state {
            sb.set_master_volume(volume);
        }
    }

    /// Updates the preferred output device. Returns `true` if an already-active or opening
    /// soundboard output was reset and should immediately reopen on the new device.
    pub(super) async fn update_output_device(&mut self, device: Option<String>) -> bool {
        if self.output_device == device {
            return false;
        }
        self.output_device = device;
        let was_active = !matches!(self.state, LazySoundboardState::Unopened);
        if was_active {
            self.reset().await;
        }
        was_active
    }

    pub(super) fn enqueue_or_play(
        &mut self,
        job: DecodedPlayJob,
        evt_tx: &flume::Sender<RtcViewEvent>,
    ) {
        match &mut self.state {
            LazySoundboardState::Ready(sb) => {
                trigger_soundboard_clip(
                    sb,
                    job.clip,
                    &job.sender_user_id,
                    &job.sender_participant_id,
                    &job.shortcode,
                    job.is_local,
                    evt_tx,
                );
            }
            LazySoundboardState::Opening { pending, .. } => {
                while pending.len() >= MAX_PENDING_SOUNDBOARD_CLIPS {
                    pending.pop_front();
                }
                pending.push_back(PendingSoundboardItem::Clip(job));
            }
            LazySoundboardState::Unopened => {}
        }
    }

    pub(super) fn enqueue_or_play_cue(
        &mut self,
        clip: Arc<DecodedSoundClip>,
        gain: f32,
        bypass_deafen: bool,
    ) {
        match &mut self.state {
            LazySoundboardState::Ready(sb) => {
                sb.play_cue(clip, gain, bypass_deafen);
            }
            LazySoundboardState::Opening { pending, .. } => {
                while pending.len() >= MAX_PENDING_SOUNDBOARD_CLIPS {
                    pending.pop_front();
                }
                pending.push_back(PendingSoundboardItem::Cue {
                    clip,
                    gain,
                    bypass_deafen,
                });
            }
            LazySoundboardState::Unopened => {}
        }
    }

    pub(super) fn mute_sender(&mut self, user_id: &str, sender_keys: &[u64]) {
        match &mut self.state {
            LazySoundboardState::Ready(sb) => {
                for &key in sender_keys {
                    sb.mute_sender_now(key);
                }
            }
            LazySoundboardState::Opening { pending, .. } => {
                pending.retain(|item| match item {
                    PendingSoundboardItem::Clip(job) => {
                        job.is_local || job.sender_user_id != user_id
                    }
                    PendingSoundboardItem::Cue { .. } => true,
                });
            }
            LazySoundboardState::Unopened => {}
        }
    }

    pub(super) fn stop_all(&mut self) {
        match &mut self.state {
            LazySoundboardState::Ready(sb) => sb.stop_all(),
            LazySoundboardState::Opening { pending, .. } => pending.clear(),
            LazySoundboardState::Unopened => {}
        }
    }

    /// Completes an off-reactor device open. Returns `Some(handle)` if the opened handle was
    /// superseded (e.g. `LeaveCall` or device switch raced with open) and must be stopped off-reactor.
    #[must_use]
    pub(super) fn on_open_completed(
        &mut self,
        open_gen: u64,
        result: Result<H, RtcError>,
        call_connected: bool,
        muted_users: &std::collections::BTreeSet<String>,
        evt_tx: &flume::Sender<RtcViewEvent>,
    ) -> Option<H> {
        let is_current = matches!(
            &self.state,
            LazySoundboardState::Opening { generation, .. } if *generation == open_gen
        );
        if !is_current || !call_connected {
            return result.ok();
        }

        let pending = match std::mem::replace(&mut self.state, LazySoundboardState::Unopened) {
            LazySoundboardState::Opening { pending, .. } => pending,
            _ => VecDeque::new(),
        };

        match result {
            Ok(handle) => {
                handle.set_deafened(self.deafened);
                handle.set_master_volume(self.master_volume);
                for item in pending {
                    match item {
                        PendingSoundboardItem::Clip(job) => {
                            if job.is_local || !muted_users.contains(&job.sender_user_id) {
                                trigger_soundboard_clip(
                                    &handle,
                                    job.clip,
                                    &job.sender_user_id,
                                    &job.sender_participant_id,
                                    &job.shortcode,
                                    job.is_local,
                                    evt_tx,
                                );
                            }
                        }
                        PendingSoundboardItem::Cue {
                            clip,
                            gain,
                            bypass_deafen,
                        } => {
                            handle.play_cue(clip, gain, bypass_deafen);
                        }
                    }
                }
                self.state = LazySoundboardState::Ready(handle);
            }
            Err(err) => {
                tracing::warn!(
                    %err,
                    "Failed starting lazy soundboard audio stream; continuing without local SFX playback"
                );
                let _ = evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                    scope: "soundboard_audio".to_owned(),
                    message: format!("Soundboard audio output unavailable: {err}"),
                });
            }
        }
        None
    }

    pub(super) fn reset_if_dead(&mut self) -> Option<H> {
        let is_dead = matches!(&self.state, LazySoundboardState::Ready(h) if !h.is_alive());
        if !is_dead {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        match std::mem::replace(&mut self.state, LazySoundboardState::Unopened) {
            LazySoundboardState::Ready(h) => Some(h),
            other => {
                self.state = other;
                None
            }
        }
    }

    pub(super) async fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        match std::mem::replace(&mut self.state, LazySoundboardState::Unopened) {
            LazySoundboardState::Unopened => {}
            LazySoundboardState::Opening { mut pending, .. } => {
                pending.clear();
            }
            LazySoundboardState::Ready(mut handle) => {
                handle.stop_async().await;
            }
        }
    }
}

pub(super) fn spawn_soundboard_open(
    slot: &mut LazySoundboardSlot<SoundboardPlaybackHandle>,
    open_tx: &mpsc::Sender<(u64, Result<SoundboardPlaybackHandle, RtcError>)>,
) {
    let Some((gen, volume, deafened, device)) = slot.begin_open() else {
        return;
    };
    let tx = open_tx.clone();
    let reverse_tap = slot.reverse_tap.clone();
    tokio::spawn(async move {
        let res = match tokio::task::spawn_blocking(move || {
            SoundboardPlaybackHandle::start_with_device_and_tap(
                volume,
                deafened,
                device,
                reverse_tap,
            )
        })
        .await
        {
            Ok(inner) => inner,
            Err(err) => Err(RtcError::AudioDevice(format!(
                "soundboard open task panicked: {err}"
            ))),
        };
        let _ = tx.send((gen, res)).await;
    });
}

pub(super) fn trigger_soundboard_clip<H: SoundboardOutputBackend>(
    sb: &H,
    clip: Arc<DecodedSoundClip>,
    sender_user_id: &str,
    sender_participant_id: &str,
    shortcode: &str,
    is_local: bool,
    evt_tx: &flume::Sender<RtcViewEvent>,
) {
    let duration_ms = clip.duration_ms;
    let sender_key = sender_audio_key(sender_user_id, sender_participant_id);
    sb.play_clip(clip, sender_key);
    let _ = evt_tx.try_send(RtcViewEvent::SoundboardPlaybackStarted {
        shortcode: shortcode.to_owned(),
        sender_user_id: sender_user_id.to_owned(),
        duration_ms,
        is_local,
    });
}
