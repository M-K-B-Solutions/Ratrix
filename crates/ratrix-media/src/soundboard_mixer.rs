#![forbid(unsafe_code)]

//! Real-time-safe, zero-allocation MSC4577 soundboard mixer, `-1.0 dBFS` brickwall peak
//! limiter, and lock-free stereo output resampler.

use std::sync::Arc;

use crate::{audio::CANONICAL_AUDIO_SAMPLE_RATE_HZ, soundboard_decode::DecodedSoundClip};

/// Maximum concurrent overlapping soundboard clips before oldest-voice eviction.
pub const MAX_SOUNDBOARD_POLYPHONY: usize = 6;

/// Brickwall peak ceiling in dBFS (`<= -1.0 dBFS` anti-earrape guarantee).
pub const SOUNDBOARD_LIMITER_CEILING_DBFS: f32 = -1.0;

/// Linear amplitude ceiling strictly `<= 10^(-1.0 / 20.0)` (`-1.0000004 dBFS`).
pub const SOUNDBOARD_LIMITER_CEILING_LINEAR: f32 = 0.891_250_9;

/// Smooth gain-recovery release constant (`80 ms`).
pub const SOUNDBOARD_LIMITER_RELEASE_MS: f32 = 80.0;

/// Default master soundboard playback volume (`80%`).
pub const DEFAULT_SOUNDBOARD_MASTER_VOLUME: f32 = 0.8;

/// Stereo-linked, instantaneous-attack, exponential-release brickwall peak limiter.
///
/// Guarantees `|out| <= SOUNDBOARD_LIMITER_CEILING_LINEAR` (`<= -1.0 dBFS`) on every sample
/// with zero transient overshoot, while remaining 100% transparent below `-1.0 dBFS`.
#[derive(Debug, Clone)]
pub struct SoundboardPeakLimiter {
    ceiling: f32,
    release_coeff: f64,
    gain: f64,
}

impl SoundboardPeakLimiter {
    pub fn new(sample_rate_hz: u32) -> Self {
        let sr = f64::from(sample_rate_hz.max(1));
        let tau_secs = f64::from(SOUNDBOARD_LIMITER_RELEASE_MS) / 1_000.0;
        let release_coeff = (-1.0 / (tau_secs * sr)).exp();
        Self {
            ceiling: SOUNDBOARD_LIMITER_CEILING_LINEAR,
            release_coeff,
            gain: 1.0,
        }
    }

    #[inline]
    pub fn reset(&mut self) {
        self.gain = 1.0;
    }

    #[inline]
    pub fn current_gain(&self) -> f32 {
        self.gain as f32
    }

    /// Processes a single stereo frame `(left, right)` in place with zero overshoot.
    #[inline]
    pub fn process_stereo_frame(&mut self, left: f32, right: f32) -> (f32, f32) {
        let l = if left.is_finite() { left } else { 0.0 };
        let r = if right.is_finite() { right } else { 0.0 };
        let peak = l.abs().max(r.abs());

        let target_gain = if peak > self.ceiling {
            f64::from(self.ceiling) / f64::from(peak)
        } else {
            1.0
        };

        if target_gain < self.gain {
            // 0-sample instantaneous attack prevents any transient from exceeding -1.0 dBFS.
            self.gain = target_gain;
        } else {
            self.gain += (1.0 - self.release_coeff) * (target_gain - self.gain);
            if self.gain > 1.0 - 1.0e-9 {
                self.gain = 1.0;
            }
        }

        let g = self.gain as f32;
        let out_l = (l * g).clamp(-self.ceiling, self.ceiling);
        let out_r = (r * g).clamp(-self.ceiling, self.ceiling);
        (out_l, out_r)
    }

    /// Processes an interleaved stereo `f32` buffer in place.
    pub fn process_stereo_interleaved_in_place(&mut self, stereo_samples: &mut [f32]) {
        let (pairs, _) = stereo_samples.as_chunks_mut::<2>();
        for pair in pairs {
            let (l, r) = self.process_stereo_frame(pair[0], pair[1]);
            pair[0] = l;
            pair[1] = r;
        }
    }
}

impl Default for SoundboardPeakLimiter {
    fn default() -> Self {
        Self::new(CANONICAL_AUDIO_SAMPLE_RATE_HZ)
    }
}

#[derive(Clone, Copy)]
enum ActiveVoiceKind {
    Soundboard { sender_key: u64 },
    LocalCue { gain: f32, bypass_deafen: bool },
}

#[derive(Clone)]
struct ActiveSoundVoice {
    clip: Arc<DecodedSoundClip>,
    cursor_sample: usize,
    kind: ActiveVoiceKind,
    seq: u64,
}

/// Pre-allocated polyphonic soundboard mixer running at `48 kHz` stereo with zero heap
/// allocations or drops during `render_stereo_48k`.
pub struct SoundboardMixerEngine {
    voices: [Option<ActiveSoundVoice>; MAX_SOUNDBOARD_POLYPHONY],
    limiter: SoundboardPeakLimiter,
    next_seq: u64,
}

impl Default for SoundboardMixerEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl SoundboardMixerEngine {
    pub fn new() -> Self {
        Self {
            voices: std::array::from_fn(|_| None),
            limiter: SoundboardPeakLimiter::new(CANONICAL_AUDIO_SAMPLE_RATE_HZ),
            next_seq: 1,
        }
    }

    /// Triggers `clip` for `sender_key`.
    ///
    /// If all `MAX_SOUNDBOARD_POLYPHONY` slots are occupied, evicts the oldest voice and returns
    /// its `Arc<DecodedSoundClip>` so the caller can defer deallocation off the RT thread.
    pub fn trigger_voice(
        &mut self,
        clip: Arc<DecodedSoundClip>,
        sender_key: u64,
    ) -> Option<Arc<DecodedSoundClip>> {
        if clip.samples_48k_stereo.len() < 2 {
            return Some(clip);
        }

        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        let new_voice = ActiveSoundVoice {
            clip,
            cursor_sample: 0,
            kind: ActiveVoiceKind::Soundboard { sender_key },
            seq,
        };
        self.insert_voice(new_voice)
    }

    /// Triggers a local UI/call cue clip with an explicit `gain` (`0.0..=1.0`) and
    /// `bypass_deafen` flag (for local mute/unmute/deafen feedback).
    pub fn trigger_local_cue(
        &mut self,
        clip: Arc<DecodedSoundClip>,
        gain: f32,
        bypass_deafen: bool,
    ) -> Option<Arc<DecodedSoundClip>> {
        let clamped_gain = if gain.is_finite() {
            gain.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if clip.samples_48k_stereo.len() < 2 || clamped_gain <= 0.0 {
            return Some(clip);
        }

        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        let new_voice = ActiveSoundVoice {
            clip,
            cursor_sample: 0,
            kind: ActiveVoiceKind::LocalCue {
                gain: clamped_gain,
                bypass_deafen,
            },
            seq,
        };
        self.insert_voice(new_voice)
    }

    fn insert_voice(&mut self, new_voice: ActiveSoundVoice) -> Option<Arc<DecodedSoundClip>> {
        if let Some(slot) = self.voices.iter_mut().find(|v| v.is_none()) {
            *slot = Some(new_voice);
            return None;
        }

        // Steal oldest active voice deterministically by sequence number.
        let mut oldest_idx = 0usize;
        let mut oldest_seq = u64::MAX;
        for (idx, voice_opt) in self.voices.iter().enumerate() {
            if let Some(v) = voice_opt {
                if v.seq < oldest_seq {
                    oldest_seq = v.seq;
                    oldest_idx = idx;
                }
            }
        }
        let evicted = self.voices[oldest_idx].take().map(|v| v.clip);
        self.voices[oldest_idx] = Some(new_voice);
        evicted
    }

    /// Immediately stops all active voices triggered by `sender_key`, handing recycled `Arc`s to
    /// `on_finished` so the caller never drops them on a real-time thread.
    pub fn mute_sender(
        &mut self,
        sender_key: u64,
        mut on_finished: impl FnMut(Arc<DecodedSoundClip>),
    ) {
        for slot in &mut self.voices {
            if slot.as_ref().is_some_and(|v| {
                matches!(v.kind, ActiveVoiceKind::Soundboard { sender_key: k } if k == sender_key)
            }) {
                if let Some(removed) = slot.take() {
                    on_finished(removed.clip);
                }
            }
        }
    }

    /// Stops all active voices, passing their `Arc` handles to `on_finished`.
    pub fn stop_all(&mut self, mut on_finished: impl FnMut(Arc<DecodedSoundClip>)) {
        for slot in &mut self.voices {
            if let Some(removed) = slot.take() {
                on_finished(removed.clip);
            }
        }
        self.limiter.reset();
    }

    /// Number of currently playing voices (`0..=MAX_SOUNDBOARD_POLYPHONY`).
    pub fn active_voice_count(&self) -> usize {
        self.voices.iter().filter(|v| v.is_some()).count()
    }

    /// Mixes active clips into `out_interleaved` (`48 kHz` stereo `[L, R, ...]`), applying
    /// `master_volume` (`0.0..=1.0`), local `deafened`, and the `-1.0 dBFS` peak limiter.
    ///
    /// Performs ZERO heap allocations and passes finished `Arc` handles to `on_finished`.
    pub fn render_stereo_48k(
        &mut self,
        out_interleaved: &mut [f32],
        master_volume: f32,
        deafened: bool,
        mut on_finished: impl FnMut(Arc<DecodedSoundClip>),
    ) -> usize {
        let aligned_len = out_interleaved.len() & !1;
        let out = &mut out_interleaved[..aligned_len];
        out.fill(0.0);

        if aligned_len == 0 {
            return 0;
        }

        let sb_gain = if deafened || !master_volume.is_finite() {
            0.0
        } else {
            master_volume.clamp(0.0, 1.0)
        };

        let mut any_audible = false;
        for slot in &mut self.voices {
            let Some(voice) = slot.as_mut() else {
                continue;
            };

            let voice_gain = match voice.kind {
                ActiveVoiceKind::Soundboard { .. } => sb_gain,
                ActiveVoiceKind::LocalCue {
                    gain,
                    bypass_deafen,
                } => {
                    if deafened && !bypass_deafen {
                        0.0
                    } else {
                        gain
                    }
                }
            };

            let src = &voice.clip.samples_48k_stereo;
            let available = src.len().saturating_sub(voice.cursor_sample) & !1;
            let count = aligned_len.min(available);

            if voice_gain > 0.0 && count > 0 {
                any_audible = true;
                let slice = &src[voice.cursor_sample..voice.cursor_sample + count];
                for (dst, &s) in out[..count].iter_mut().zip(slice.iter()) {
                    *dst += s * voice_gain;
                }
            }
            voice.cursor_sample += count;

            if voice.cursor_sample + 1 >= src.len() {
                if let Some(done) = slot.take() {
                    on_finished(done.clip);
                }
            }
        }

        if any_audible {
            self.limiter.process_stereo_interleaved_in_place(out);
        }

        self.active_voice_count()
    }
}

/// Zero-allocation fixed-memory stereo output resampler + channel expander (`48 kHz` -> device rate/ch).
#[derive(Debug, Clone)]
pub struct FixedStereoOutputResampler {
    from_hz: u32,
    to_hz: u32,
    phase: f64,
    prev_frame: [f32; 2],
    cur_frame: [f32; 2],
    have_cur: bool,
    scratch_48k: [f32; 1024], // 512 stereo frames max per pull
}

impl FixedStereoOutputResampler {
    pub fn new(device_sample_rate_hz: u32) -> Self {
        Self {
            from_hz: CANONICAL_AUDIO_SAMPLE_RATE_HZ,
            to_hz: device_sample_rate_hz.max(1),
            phase: 1.0, // forces initial frame pull when `have_cur == false`
            prev_frame: [0.0; 2],
            cur_frame: [0.0; 2],
            have_cur: false,
            scratch_48k: [0.0; 1024],
        }
    }

    /// Renders `out_frames` interleaved frames for `dst_channels` directly into `write_frame`
    /// without any heap allocations.
    pub fn render_frames(
        &mut self,
        out_frames: usize,
        dst_channels: usize,
        mut fill_48k_stereo: impl FnMut(&mut [f32]),
        mut write_sample: impl FnMut(usize, f32),
    ) {
        if out_frames == 0 || dst_channels == 0 {
            return;
        }

        if self.from_hz == self.to_hz {
            let mut done_frames = 0usize;
            while done_frames < out_frames {
                let batch_frames = (out_frames - done_frames).min(512);
                let slice = &mut self.scratch_48k[..batch_frames * 2];
                fill_48k_stereo(slice);
                for f in 0..batch_frames {
                    let l = slice[f * 2];
                    let r = slice[f * 2 + 1];
                    emit_device_frame(
                        (done_frames + f) * dst_channels,
                        dst_channels,
                        l,
                        r,
                        &mut write_sample,
                    );
                }
                done_frames += batch_frames;
            }
            return;
        }

        let step = f64::from(self.from_hz) / f64::from(self.to_hz);
        let mut src_frames_avail = 0usize;
        let mut src_frame_idx = 0usize;

        for out_f in 0..out_frames {
            while !self.have_cur || self.phase >= 1.0 {
                if self.have_cur {
                    self.phase -= 1.0;
                    self.prev_frame = self.cur_frame;
                }
                if src_frame_idx >= src_frames_avail {
                    fill_48k_stereo(&mut self.scratch_48k[..512]);
                    src_frames_avail = 256;
                    src_frame_idx = 0;
                }
                self.cur_frame = [
                    self.scratch_48k[src_frame_idx * 2],
                    self.scratch_48k[src_frame_idx * 2 + 1],
                ];
                src_frame_idx += 1;
                if !self.have_cur {
                    self.prev_frame = self.cur_frame;
                    self.have_cur = true;
                    self.phase = 0.0;
                }
            }

            let frac = self.phase as f32;
            let l = self.prev_frame[0] + (self.cur_frame[0] - self.prev_frame[0]) * frac;
            let r = self.prev_frame[1] + (self.cur_frame[1] - self.prev_frame[1]) * frac;
            emit_device_frame(out_f * dst_channels, dst_channels, l, r, &mut write_sample);
            self.phase += step;
        }
    }
}

#[inline]
fn emit_device_frame(
    base_idx: usize,
    dst_channels: usize,
    l: f32,
    r: f32,
    write_sample: &mut impl FnMut(usize, f32),
) {
    if dst_channels == 1 {
        write_sample(base_idx, 0.5 * (l + r));
    } else {
        write_sample(base_idx, l);
        write_sample(base_idx + 1, r);
        for c in 2..dst_channels {
            write_sample(base_idx + c, 0.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::compute_audio_level;

    fn make_clip(samples: Vec<f32>) -> Arc<DecodedSoundClip> {
        let dur = ((samples.len() / 2) as u64 * 1000) / 48_000;
        Arc::new(DecodedSoundClip {
            samples_48k_stereo: Arc::from(samples),
            duration_ms: dur,
        })
    }

    #[test]
    fn peak_limiter_strictly_enforces_minus_1_dbfs_ceiling() {
        let mut limiter = SoundboardPeakLimiter::new(48_000);

        // Loud clipped +/- 1.0 input and extreme +/- 50.0 earrape spikes + NaN/Inf.
        let mut buf = vec![
            1.0_f32,
            -1.0,
            50.0,
            -50.0,
            f32::NAN,
            f32::INFINITY,
            2.0,
            -2.0,
        ];
        limiter.process_stereo_interleaved_in_place(&mut buf);

        for &s in &buf {
            assert!(s.is_finite());
            assert!(
                s.abs() <= SOUNDBOARD_LIMITER_CEILING_LINEAR,
                "sample {s} exceeded -1.0 dBFS ceiling {}",
                SOUNDBOARD_LIMITER_CEILING_LINEAR
            );
        }
        let level = compute_audio_level(&buf);
        assert!(level.peak_dbfs <= -1.0);

        // Release recovery back toward 1.0 on silence, and transparent passthrough on quiet -12 dBFS audio.
        let mut silence = vec![0.0_f32; 48_000 * 2]; // 1 full second > 80ms release
        limiter.process_stereo_interleaved_in_place(&mut silence);
        assert!((limiter.current_gain() - 1.0).abs() < 1e-4);

        let mut quiet = vec![0.25_f32, -0.25, 0.4, -0.4];
        let quiet_orig = quiet.clone();
        limiter.process_stereo_interleaved_in_place(&mut quiet);
        for (a, b) in quiet.iter().zip(quiet_orig.iter()) {
            assert!((a - b).abs() < 1e-5);
        }
    }

    #[test]
    fn mixer_caps_polyphony_limits_multi_voice_sum_and_mutes_sender() {
        let mut mixer = SoundboardMixerEngine::new();
        let mut recycled = Vec::new();

        // Trigger 8 full-scale clips (> MAX_SOUNDBOARD_POLYPHONY = 6).
        for i in 0..8u64 {
            let clip = make_clip(vec![1.0; 200]);
            if let Some(evicted) = mixer.trigger_voice(clip, i % 2) {
                recycled.push(evicted);
            }
        }
        assert_eq!(mixer.active_voice_count(), MAX_SOUNDBOARD_POLYPHONY);
        assert_eq!(recycled.len(), 2);

        // Summing 6 full-scale clips = 6.0x before limiting -> must still stay <= -1.0 dBFS.
        let mut out = vec![0.0_f32; 120];
        mixer.render_stereo_48k(&mut out, 1.0, false, |c| recycled.push(c));
        let level = compute_audio_level(&out);
        assert!(level.peak > 0.8);
        assert!(level.peak <= SOUNDBOARD_LIMITER_CEILING_LINEAR);
        assert!(level.peak_dbfs <= -1.0);

        // Mute sender 1 mid-playback: only sender 0's voices remain.
        let before = mixer.active_voice_count();
        mixer.mute_sender(1, |c| recycled.push(c));
        assert!(mixer.active_voice_count() < before);
        assert!(!recycled.is_empty());

        // Deafen silences output while advancing cursors to finish remaining voices.
        let mut deaf_out = vec![99.0_f32; 120];
        let rem = mixer.render_stereo_48k(&mut deaf_out, 1.0, true, |c| recycled.push(c));
        assert_eq!(rem, 0);
        assert!(deaf_out.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn fixed_stereo_resampler_adapts_rate_and_channels_without_allocation() {
        let mut resamp = FixedStereoOutputResampler::new(44_100);
        let mut captured = vec![0.0_f32; 441 * 4]; // 4ch surround output
        resamp.render_frames(
            441,
            4,
            |buf| {
                let (pairs, _) = buf.as_chunks_mut::<2>();
                for pair in pairs {
                    pair[0] = 0.5;
                    pair[1] = -0.5;
                }
            },
            |idx, val| captured[idx] = val,
        );
        assert!((captured[0] - 0.5).abs() < 1e-5);
        assert!((captured[1] - (-0.5)).abs() < 1e-5);
        assert_eq!(captured[2], 0.0);
        assert_eq!(captured[3], 0.0);
    }

    #[test]
    fn local_cue_bypass_deafen_plays_while_deafened_and_respects_cue_gain() {
        let mut mixer = SoundboardMixerEngine::new();
        let clip = Arc::new(DecodedSoundClip {
            samples_48k_stereo: Arc::from(vec![0.4_f32; 64]),
            duration_ms: 1,
        });

        // bypass_deafen = true plays even when deafened == true and soundboard master_volume == 0.0.
        assert!(mixer
            .trigger_local_cue(Arc::clone(&clip), 0.5, true)
            .is_none());
        let mut out = vec![0.0_f32; 64];
        let mut recycled = Vec::new();
        mixer.render_stereo_48k(&mut out, 0.0, true, |c| recycled.push(c));
        assert!(out.iter().all(|&s| (s - 0.2).abs() < 1e-5));
        assert_eq!(recycled.len(), 1);

        // bypass_deafen = false is silenced when deafened == true.
        assert!(mixer
            .trigger_local_cue(Arc::clone(&clip), 0.5, false)
            .is_none());
        out.fill(0.0);
        mixer.render_stereo_48k(&mut out, 1.0, true, |c| recycled.push(c));
        assert!(out.iter().all(|&s| s == 0.0));
        assert_eq!(recycled.len(), 2);
    }
}
