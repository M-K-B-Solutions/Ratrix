//! Decides which high-frequency RTC updates are allowed to repaint the shell.
//!
//! Every `cx.notify()` re-renders the whole `RatrixShell`, so mic-meter samples (20 Hz) and
//! telemetry samples (1 Hz) only request a frame when something on screen would change.

use std::sync::Arc;

use crate::{
    rtc_bridge::{UiCallTelemetry, UiMicMeter, UiRtcState},
    style::classify_call_quality,
};

/// Minimum dBFS delta required to repaint the Audio Settings level bar (avoids float jitter).
pub(crate) const MIC_METER_DBFS_EPSILON: f32 = 0.25;

/// Call views render only `gate_open`. The Audio settings tab renders a continuous level bar,
/// gated by a small dBFS deadband. Nothing repaints while the main window is hidden or minimized.
pub(crate) fn mic_meter_needs_repaint(
    prev: &UiMicMeter,
    next: &UiMicMeter,
    call_active: bool,
    audio_tab_open: bool,
    window_hidden: bool,
) -> bool {
    if window_hidden {
        return false;
    }
    if audio_tab_open {
        prev.gate_open != next.gate_open
            || prev.testing_idle_mic != next.testing_idle_mic
            || (prev.rms_dbfs - next.rms_dbfs).abs() >= MIC_METER_DBFS_EPSILON
            || (prev.peak_dbfs - next.peak_dbfs).abs() >= MIC_METER_DBFS_EPSILON
    } else {
        call_active && prev.gate_open != next.gate_open
    }
}

/// Whether `next` would draw differently from `shown` on `surface`.
///
/// Compares rendered values rather than structs: `sample_timestamp_ms` changes on every sample
/// and is never drawn. Keep in sync with the telemetry readers in `layouts/shared.rs` and
/// `views/call_stage.rs`.
fn telemetry_differs(
    shown: &UiCallTelemetry,
    next: &UiCallTelemetry,
    surface: TelemetrySurface,
) -> bool {
    let summary_differs = || {
        shown.format_compact_summary() != next.format_compact_summary()
            || shown.rtt_ms != next.rtt_ms
            || classify_call_quality(shown.rtt_ms, shown.packet_loss_pct)
                != classify_call_quality(next.rtt_ms, next.packet_loss_pct)
            || shown.freeze_count_delta != next.freeze_count_delta
            || shown.bandwidth_limited != next.bandwidth_limited
            || shown.e2ee_status != next.e2ee_status
    };
    // The details popover colors loss at `> 0` and `> 2`, independently of the printed digits.
    let loss_band = |pct: f32| (pct > 0.0, pct > 2.0);
    match surface {
        TelemetrySurface::Hidden => false,
        TelemetrySurface::Summary => summary_differs(),
        TelemetrySurface::Detailed => {
            summary_differs()
                || shown.format_hud_line() != next.format_hud_line()
                || loss_band(shown.packet_loss_pct) != loss_band(next.packet_loss_pct)
                || shown.audio_codec != next.audio_codec
                || shown.video_codec != next.video_codec
                || shown.resolution != next.resolution
                || shown.fps.round() != next.fps.round()
        }
    }
}

/// How much call telemetry is currently on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TelemetrySurface {
    /// No call UI is showing telemetry.
    Hidden,
    /// Dock, banner and stage header: resolution, fps, RTT, quality color, E2EE badge.
    Summary,
    /// Stats HUD or connection-details popover: additionally codecs, bitrate, loss, encoder.
    Detailed,
}

impl TelemetrySurface {
    pub(crate) fn resolve(call_ui_visible: bool, details_open: bool) -> Self {
        match (call_ui_visible, details_open) {
            (false, _) => Self::Hidden,
            (true, false) => Self::Summary,
            (true, true) => Self::Detailed,
        }
    }
}

/// Holds the newest telemetry sample until a frame is rendered.
///
/// `UiRtcState::telemetry` stays equal to what was last drawn, which is what new samples are
/// compared against. The `UiRtcState` clone is deferred to [`Self::flush`].
#[derive(Debug, Default)]
pub(crate) struct TelemetrySlot {
    pending: Option<UiCallTelemetry>,
}

impl TelemetrySlot {
    /// Records `next` and returns whether the shell must repaint.
    pub(crate) fn offer(
        &mut self,
        rtc: &mut Arc<UiRtcState>,
        next: UiCallTelemetry,
        surface: TelemetrySurface,
    ) -> bool {
        let repaint = telemetry_differs(&rtc.telemetry, &next, surface);
        self.pending = Some(next);
        repaint
    }

    /// Called at the top of `render`: merges the newest sample if any rendered value differs.
    pub(crate) fn flush(&mut self, rtc: &mut Arc<UiRtcState>) {
        let Some(next) = self.pending.take() else {
            return;
        };
        if telemetry_differs(&rtc.telemetry, &next, TelemetrySurface::Detailed) {
            Arc::make_mut(rtc).telemetry = next;
        }
    }

    /// Called when a full `UiRtcState` snapshot (which carries newer telemetry) replaces state.
    pub(crate) fn clear(&mut self) {
        self.pending = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc_bridge::UiCallE2eeStatus;

    fn meter(rms: f32, gate_open: bool) -> UiMicMeter {
        UiMicMeter {
            rms_dbfs: rms,
            peak_dbfs: rms + 3.0,
            gate_open,
            testing_idle_mic: false,
        }
    }

    #[test]
    fn mic_level_changes_with_unchanged_gate_do_not_repaint_call_views() {
        for gate in [false, true] {
            assert!(!mic_meter_needs_repaint(
                &meter(-40.0, gate),
                &meter(-12.0, gate),
                true,
                false,
                false,
            ));
        }
    }

    #[test]
    fn mic_gate_transitions_repaint_call_views() {
        let (closed, open) = (meter(-60.0, false), meter(-20.0, true));
        assert!(mic_meter_needs_repaint(&closed, &open, true, false, false));
        assert!(mic_meter_needs_repaint(&open, &closed, true, false, false));
    }

    #[test]
    fn mic_updates_never_repaint_without_a_call_or_the_audio_tab() {
        assert!(!mic_meter_needs_repaint(
            &meter(-60.0, false),
            &meter(-20.0, true),
            false,
            false,
            false,
        ));
    }

    #[test]
    fn visible_audio_tab_follows_the_continuous_level() {
        for call_active in [false, true] {
            assert!(mic_meter_needs_repaint(
                &meter(-40.0, true),
                &meter(-39.0, true),
                call_active,
                true,
                false,
            ));
        }
        // Sub-epsilon dBFS jitter does not churn repaints.
        assert!(!mic_meter_needs_repaint(
            &meter(-40.0, true),
            &meter(-40.1, true),
            true,
            true,
            false,
        ));
    }

    #[test]
    fn visible_audio_tab_ignores_identical_samples() {
        let same = meter(-40.0, true);
        assert!(!mic_meter_needs_repaint(&same, &same, true, true, false));
    }

    #[test]
    fn hidden_window_suppresses_all_mic_meter_repaints() {
        let (closed, open) = (meter(-60.0, false), meter(-10.0, true));
        assert!(!mic_meter_needs_repaint(&closed, &open, true, false, true));
        assert!(!mic_meter_needs_repaint(&closed, &open, true, true, true));
    }

    #[test]
    fn visible_audio_tab_repaints_when_mic_test_toggles() {
        let off = meter(-120.0, false);
        let on = UiMicMeter {
            testing_idle_mic: true,
            ..off
        };
        assert!(mic_meter_needs_repaint(&off, &on, false, true, false));
    }

    fn sample() -> UiCallTelemetry {
        UiCallTelemetry {
            resolution: Some((1920, 1080)),
            fps: 60.0,
            video_bitrate_kbps: 4000,
            audio_bitrate_kbps: 64,
            rtt_ms: Some(42),
            packet_loss_pct: 0.0,
            sample_timestamp_ms: 1_000,
            ..UiCallTelemetry::default()
        }
    }

    fn rtc() -> Arc<UiRtcState> {
        Arc::new(UiRtcState {
            telemetry: sample(),
            ..UiRtcState::default()
        })
    }

    /// Offers `next` while another owner holds the state (as the coordinator does), so any
    /// copy-on-write shows up as a new allocation.
    fn offer(next: UiCallTelemetry, surface: TelemetrySurface) -> (bool, bool) {
        let mut state = rtc();
        let shared = Arc::clone(&state);
        let notify = TelemetrySlot::default().offer(&mut state, next, surface);
        (notify, !Arc::ptr_eq(&state, &shared))
    }

    #[test]
    fn hidden_telemetry_neither_repaints_nor_clones() {
        let next = UiCallTelemetry {
            rtt_ms: Some(300),
            ..sample()
        };
        assert_eq!(offer(next, TelemetrySurface::Hidden), (false, false));
    }

    #[test]
    fn visible_unchanged_telemetry_neither_repaints_nor_clones() {
        // Only the sample timestamp moves, which is never rendered.
        let next = UiCallTelemetry {
            sample_timestamp_ms: 2_000,
            ..sample()
        };
        for surface in [TelemetrySurface::Summary, TelemetrySurface::Detailed] {
            assert_eq!(offer(next.clone(), surface), (false, false));
        }
    }

    #[test]
    fn visible_changed_telemetry_repaints() {
        let changes = [
            UiCallTelemetry {
                rtt_ms: Some(43),
                ..sample()
            },
            UiCallTelemetry {
                fps: 30.0,
                ..sample()
            },
            UiCallTelemetry {
                resolution: Some((1280, 720)),
                ..sample()
            },
            // Crosses the "poor" loss threshold, so the quality color changes.
            UiCallTelemetry {
                packet_loss_pct: 5.0,
                ..sample()
            },
            UiCallTelemetry {
                e2ee_status: UiCallE2eeStatus::Error {
                    reason: "key".to_owned(),
                },
                ..sample()
            },
        ];
        for next in changes {
            for surface in [TelemetrySurface::Summary, TelemetrySurface::Detailed] {
                assert!(offer(next.clone(), surface).0, "{surface:?}: {next:?}");
            }
        }
    }

    #[test]
    fn detail_only_fields_repaint_only_while_details_are_open() {
        let changes = [
            UiCallTelemetry {
                video_bitrate_kbps: 4100,
                ..sample()
            },
            UiCallTelemetry {
                audio_codec: "red".to_owned(),
                ..sample()
            },
            UiCallTelemetry {
                packet_loss_pct: 0.7,
                ..sample()
            },
        ];
        for next in changes {
            assert!(
                !offer(next.clone(), TelemetrySurface::Summary).0,
                "{next:?}"
            );
            assert!(
                offer(next.clone(), TelemetrySurface::Detailed).0,
                "{next:?}"
            );
        }
    }

    #[test]
    fn sub_display_precision_jitter_does_not_repaint() {
        let next = UiCallTelemetry {
            fps: 60.3,
            ..sample()
        };
        assert!(!offer(next, TelemetrySurface::Detailed).0);
    }

    #[test]
    fn next_render_shows_the_newest_sample_received_while_hidden() {
        let mut state = rtc();
        let mut slot = TelemetrySlot::default();
        for rtt in [100, 200, 300] {
            let next = UiCallTelemetry {
                rtt_ms: Some(rtt),
                ..sample()
            };
            slot.offer(&mut state, next, TelemetrySurface::Hidden);
        }
        assert_eq!(state.telemetry.rtt_ms, Some(42));
        slot.flush(&mut state);
        assert_eq!(state.telemetry.rtt_ms, Some(300));
    }

    #[test]
    fn flush_does_not_clone_when_no_rendered_value_differs() {
        let mut state = rtc();
        let shared = Arc::clone(&state);
        let mut slot = TelemetrySlot::default();
        let next = UiCallTelemetry {
            sample_timestamp_ms: 2_000,
            ..sample()
        };
        slot.offer(&mut state, next, TelemetrySurface::Detailed);
        slot.flush(&mut state);
        assert!(Arc::ptr_eq(&state, &shared));
    }

    #[test]
    fn a_newer_snapshot_is_not_overwritten_by_an_older_pending_sample() {
        let mut state = rtc();
        let mut slot = TelemetrySlot::default();
        let older = UiCallTelemetry {
            rtt_ms: Some(100),
            ..sample()
        };
        slot.offer(&mut state, older, TelemetrySurface::Hidden);
        state = Arc::new(UiRtcState {
            telemetry: UiCallTelemetry {
                rtt_ms: Some(999),
                ..sample()
            },
            ..UiRtcState::default()
        });
        slot.clear();
        slot.flush(&mut state);
        assert_eq!(state.telemetry.rtt_ms, Some(999));
    }
}
