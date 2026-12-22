//! Platform-neutral capture-side frame-rate gate shared by PipeWire (Linux) and WGC (Windows).
//!
//! Compositors and Windows Graphics Capture can deliver frames far above the negotiated share
//! FPS (144-240 Hz on high-refresh displays). Gating *before* any buffer copy or GPU staging
//! allocation keeps the capture thread cheap on dropped frames.

use std::time::{Duration, Instant};

/// Deadline-based FPS gate that tolerates compositor jitter (1/8 interval) and never bursts to
/// "catch up" after an idle stall.
#[derive(Debug, Clone)]
pub(crate) struct CaptureFpsGate {
    min_interval: Duration,
    jitter_tolerance: Duration,
    next_deadline: Option<Instant>,
}

impl CaptureFpsGate {
    pub(crate) fn new(target_fps: u32) -> Self {
        let clamped_fps = target_fps.clamp(1, 240);
        let min_interval = Duration::from_nanos(1_000_000_000 / u64::from(clamped_fps));
        let jitter_tolerance = min_interval / 8;
        Self {
            min_interval,
            jitter_tolerance,
            next_deadline: None,
        }
    }

    /// Returns `true` when a frame arriving at `now` should be kept.
    pub(crate) fn should_accept(&mut self, now: Instant) -> bool {
        let Some(deadline) = self.next_deadline else {
            self.next_deadline = Some(now + self.min_interval);
            return true;
        };

        let earliest = deadline
            .checked_sub(self.jitter_tolerance)
            .unwrap_or(deadline);
        if now < earliest {
            return false;
        }

        let next = deadline + self.min_interval;
        self.next_deadline = Some(if now > next {
            now + self.min_interval
        } else {
            next
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_fps_gate_drops_excess_240hz_frames_to_target_and_first_frame_always_passes() {
        let base = Instant::now();
        let mut gate = CaptureFpsGate::new(60);
        let step_240hz = Duration::from_nanos(1_000_000_000 / 240);
        assert!(gate.should_accept(base), "first frame must always pass");
        let mut accepted = 1u32;
        for i in 1..240 {
            if gate.should_accept(base + step_240hz * i) {
                accepted += 1;
            }
        }
        assert!(
            (59..=61).contains(&accepted),
            "expected ~60 accepted frames from 240 Hz feed, got {accepted}"
        );
    }

    #[test]
    fn capture_fps_gate_clamps_out_of_range_targets() {
        let base = Instant::now();
        // 0 FPS clamps to 1 FPS: one frame per second.
        let mut gate = CaptureFpsGate::new(0);
        assert!(gate.should_accept(base));
        assert!(!gate.should_accept(base + Duration::from_millis(500)));
        assert!(gate.should_accept(base + Duration::from_millis(1_000)));
    }
}
