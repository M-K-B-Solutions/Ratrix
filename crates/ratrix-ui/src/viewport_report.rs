//! Pure-logic remote video viewport visibility & dimension aggregator (`v0.4.11`).
//!
//! Aggregates per-stream `(participant_id, track_id)` visibility and rendered dimensions
//! independently across the main `VideoViewport` and `StreamPopoutView`, quantizes dimensions
//! to `64 px` increments, and debounces outgoing SFU updates by `300 ms` so window resizing
//! never spams control messages.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use crate::rtc_bridge::is_local_preview_stream_key;

/// Pixel step used to quantize reported viewport dimensions before sending to the SFU.
pub const VIEWPORT_DIM_QUANTUM_PX: u32 = 64;

/// Debounce interval for viewport dimension & visibility updates.
pub const VIEWPORT_REPORT_DEBOUNCE: Duration = Duration::from_millis(300);

/// Rounds a non-zero pixel dimension up to the nearest `64 px` increment (`0` stays `0`) so
/// standard 16:9 heights (`720 -> 768`, `1080 -> 1088`) never drop below SFU layer thresholds.
#[inline]
pub const fn quantize_viewport_dim(px: u32) -> u32 {
    if px == 0 {
        return 0;
    }
    px.div_ceil(VIEWPORT_DIM_QUANTUM_PX)
        .saturating_mul(VIEWPORT_DIM_QUANTUM_PX)
}

/// Per-surface (main window or pop-out window) tracked remote video state.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SurfaceViewportState {
    pub stream_key: Option<(String, String)>,
    pub visible: bool,
    pub width: u32,
    pub height: u32,
}

/// Aggregated, quantized effective viewport state for a single remote `(participant_id, track_id)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveViewportState {
    pub visible: bool,
    pub width: u32,
    pub height: u32,
}

/// Debounced viewport update ready to dispatch over `RtcViewCommand::UpdateRemoteVideoViewport`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteViewportUpdate {
    pub participant_id: String,
    pub track_id: String,
    pub visible: bool,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingViewportReport {
    desired: EffectiveViewportState,
    due_at: Instant,
}

/// Deterministic aggregator owned by `ForegroundCoordinator` combining main + pop-out viewports.
#[derive(Debug)]
pub struct RemoteViewportAggregator {
    debounce: Duration,
    tracked_streams: BTreeSet<(String, String)>,
    main: SurfaceViewportState,
    popout: SurfaceViewportState,
    last_sent: BTreeMap<(String, String), EffectiveViewportState>,
    pending: BTreeMap<(String, String), PendingViewportReport>,
}

impl Default for RemoteViewportAggregator {
    fn default() -> Self {
        Self::new(VIEWPORT_REPORT_DEBOUNCE)
    }
}

impl RemoteViewportAggregator {
    pub fn new(debounce: Duration) -> Self {
        Self {
            debounce,
            tracked_streams: BTreeSet::new(),
            main: SurfaceViewportState::default(),
            popout: SurfaceViewportState::default(),
            last_sent: BTreeMap::new(),
            pending: BTreeMap::new(),
        }
    }

    /// Registers an attached remote video stream (ignores synthetic local preview keys).
    pub fn track_stream(&mut self, key: (String, String), now: Instant) {
        if is_local_preview_stream_key(&key) {
            return;
        }
        if self.tracked_streams.insert(key.clone()) {
            self.reconcile_key(&key, now);
        }
    }

    /// Removes a detached remote video stream and drops any pending update for it.
    pub fn untrack_stream(&mut self, key: &(String, String)) {
        self.tracked_streams.remove(key);
        self.last_sent.remove(key);
        self.pending.remove(key);
        if self.main.stream_key.as_ref() == Some(key) {
            self.main.stream_key = None;
            self.main.visible = false;
        }
        if self.popout.stream_key.as_ref() == Some(key) {
            self.popout.stream_key = None;
            self.popout.visible = false;
        }
    }

    /// Clears all tracked remote stream state (call ended / logged out).
    pub fn clear(&mut self) {
        self.tracked_streams.clear();
        self.main = SurfaceViewportState::default();
        self.popout = SurfaceViewportState::default();
        self.last_sent.clear();
        self.pending.clear();
    }

    /// Updates which remote stream (if any) is currently visible in the main `VideoViewport`.
    ///
    /// Preserves `self.main.width` / `self.main.height` while the same stream is temporarily
    /// hidden and restored; clears dims when `stream_key` becomes `None`.
    pub fn set_main_visibility(
        &mut self,
        stream_key: Option<(String, String)>,
        visible: bool,
        now: Instant,
    ) {
        let filtered = stream_key.filter(|k| !is_local_preview_stream_key(k));
        let effective_visible = visible && filtered.is_some();
        if filtered.is_none() {
            self.main.width = 0;
            self.main.height = 0;
        }
        if self.main.stream_key == filtered && self.main.visible == effective_visible {
            return;
        }
        self.main.stream_key = filtered;
        self.main.visible = effective_visible;
        self.reconcile_all(now);
    }

    /// Updates the rendered pixel dimensions of the main `VideoViewport` for `key`.
    ///
    /// Ignores stale callbacks for streams that are no longer the main viewport's active key.
    pub fn set_main_bounds(
        &mut self,
        key: &(String, String),
        width: u32,
        height: u32,
        now: Instant,
    ) {
        if is_local_preview_stream_key(key) || self.main.stream_key.as_ref() != Some(key) {
            return;
        }
        if self.main.width == width && self.main.height == height {
            return;
        }
        self.main.width = width;
        self.main.height = height;
        self.reconcile_key(key, now);
    }

    /// Updates which remote stream (if any) is currently visible in `StreamPopoutView`.
    pub fn set_popout_visibility(
        &mut self,
        stream_key: Option<(String, String)>,
        visible: bool,
        now: Instant,
    ) {
        let filtered = stream_key.filter(|k| !is_local_preview_stream_key(k));
        let effective_visible = visible && filtered.is_some();
        if filtered.is_none() {
            self.popout.width = 0;
            self.popout.height = 0;
        }
        if self.popout.stream_key == filtered && self.popout.visible == effective_visible {
            return;
        }
        self.popout.stream_key = filtered;
        self.popout.visible = effective_visible;
        self.reconcile_all(now);
    }

    /// Updates the rendered pixel dimensions of `StreamPopoutView` for `key`.
    ///
    /// Ignores stale callbacks for streams that are no longer the pop-out's active key.
    pub fn set_popout_bounds(
        &mut self,
        key: &(String, String),
        width: u32,
        height: u32,
        now: Instant,
    ) {
        if is_local_preview_stream_key(key) || self.popout.stream_key.as_ref() != Some(key) {
            return;
        }
        if self.popout.width == width && self.popout.height == height {
            return;
        }
        self.popout.width = width;
        self.popout.height = height;
        self.reconcile_key(key, now);
    }

    /// Computes the aggregated effective visibility and quantized `(width, height)` for `key`:
    /// - `effective_visible = main_visible_for_key || popout_visible_for_key`
    /// - `effective_dims = (quantize(max(main_w, popout_w)), quantize(max(main_h, popout_h)))`
    pub fn effective_state(&self, key: &(String, String)) -> EffectiveViewportState {
        let main_visible_for_key = self.main.visible && self.main.stream_key.as_ref() == Some(key);
        let popout_visible_for_key =
            self.popout.visible && self.popout.stream_key.as_ref() == Some(key);

        let (main_w, main_h) = if main_visible_for_key {
            (self.main.width, self.main.height)
        } else {
            (0, 0)
        };
        let (popout_w, popout_h) = if popout_visible_for_key {
            (self.popout.width, self.popout.height)
        } else {
            (0, 0)
        };

        let visible = main_visible_for_key || popout_visible_for_key;
        if !visible {
            return EffectiveViewportState {
                visible: false,
                width: 0,
                height: 0,
            };
        }
        EffectiveViewportState {
            visible: true,
            width: quantize_viewport_dim(main_w.max(popout_w)),
            height: quantize_viewport_dim(main_h.max(popout_h)),
        }
    }

    /// Earliest debounce deadline across all pending remote stream reports.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending.values().map(|p| p.due_at).min()
    }

    /// Flushes every pending report whose debounce deadline has elapsed by `now`.
    pub fn flush_due(&mut self, now: Instant) -> Vec<RemoteViewportUpdate> {
        let due_keys: Vec<(String, String)> = self
            .pending
            .iter()
            .filter(|(_, p)| p.due_at <= now)
            .map(|(k, _)| k.clone())
            .collect();
        let mut out = Vec::with_capacity(due_keys.len());
        for key in due_keys {
            if let Some(report) = self.pending.remove(&key) {
                self.last_sent.insert(key.clone(), report.desired);
                out.push(RemoteViewportUpdate {
                    participant_id: key.0,
                    track_id: key.1,
                    visible: report.desired.visible,
                    width: report.desired.width,
                    height: report.desired.height,
                });
            }
        }
        out
    }

    fn reconcile_all(&mut self, now: Instant) {
        let keys: Vec<(String, String)> = self.tracked_streams.iter().cloned().collect();
        for key in keys {
            self.reconcile_key(&key, now);
        }
    }

    fn reconcile_key(&mut self, key: &(String, String), now: Instant) {
        if !self.tracked_streams.contains(key) {
            return;
        }
        let desired = self.effective_state(key);
        if self.last_sent.get(key) == Some(&desired) {
            self.pending.remove(key);
            return;
        }
        // Before first paint completes on a newly attached visible track, avoid scheduling a
        // redundant `(visible: true, 0, 0)` no-op (LiveKit tracks start enabled by default).
        if !self.last_sent.contains_key(key)
            && desired.visible
            && (desired.width == 0 || desired.height == 0)
        {
            self.pending.remove(key);
            return;
        }
        if let Some(existing) = self.pending.get(key) {
            if existing.desired == desired {
                // Same quantized target already queued; preserve original deadline.
                return;
            }
        }
        self.pending.insert(
            key.clone(),
            PendingViewportReport {
                desired,
                due_at: now + self.debounce,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc_bridge::local_preview_stream_key;

    fn key(pid: &str, tid: &str) -> (String, String) {
        (pid.to_owned(), tid.to_owned())
    }

    #[test]
    fn quantize_viewport_dim_uses_64px_increments() {
        assert_eq!(quantize_viewport_dim(0), 0);
        assert_eq!(quantize_viewport_dim(1), 64);
        assert_eq!(quantize_viewport_dim(64), 64);
        assert_eq!(quantize_viewport_dim(65), 128);
        assert_eq!(quantize_viewport_dim(540), 576);
        assert_eq!(quantize_viewport_dim(720), 768);
        assert_eq!(quantize_viewport_dim(960), 960);
        assert_eq!(quantize_viewport_dim(1080), 1088);
        assert_eq!(quantize_viewport_dim(1280), 1280);
        assert_eq!(quantize_viewport_dim(1920), 1920);
    }

    #[test]
    fn main_hidden_with_popout_visible_keeps_stream_visible_at_popout_dims() {
        let mut agg = RemoteViewportAggregator::default();
        let t0 = Instant::now();
        let k = key("@bob:hs:DEV1", "TR_V1");

        agg.track_stream(k.clone(), t0);
        agg.set_main_visibility(Some(k.clone()), true, t0);
        agg.set_main_bounds(&k, 1280, 720, t0);
        assert_eq!(
            agg.flush_due(t0 + VIEWPORT_REPORT_DEBOUNCE),
            vec![RemoteViewportUpdate {
                participant_id: "@bob:hs:DEV1".to_owned(),
                track_id: "TR_V1".to_owned(),
                visible: true,
                width: 1280,
                height: 768,
            }]
        );

        // Pop stream out (960x540) and hide/minimize main window to tray.
        let t1 = t0 + Duration::from_secs(1);
        agg.set_popout_visibility(Some(k.clone()), true, t1);
        agg.set_popout_bounds(&k, 960, 540, t1);
        agg.set_main_visibility(None, false, t1);

        assert_eq!(
            agg.effective_state(&k),
            EffectiveViewportState {
                visible: true,
                width: 960,
                height: 576,
            }
        );
        // Before 300ms debounce expires: nothing flushed.
        assert!(agg.flush_due(t1 + Duration::from_millis(299)).is_empty());
        // At 300ms: reports pop-out dimensions while keeping `visible == true`.
        assert_eq!(
            agg.flush_due(t1 + VIEWPORT_REPORT_DEBOUNCE),
            vec![RemoteViewportUpdate {
                participant_id: "@bob:hs:DEV1".to_owned(),
                track_id: "TR_V1".to_owned(),
                visible: true,
                width: 960,
                height: 576,
            }]
        );
    }

    #[test]
    fn main_and_popout_both_visible_reports_max_quantized_to_64px() {
        let mut agg = RemoteViewportAggregator::default();
        let t0 = Instant::now();
        let k = key("@bob:hs:DEV1", "TR_V1");

        agg.track_stream(k.clone(), t0);
        agg.set_main_visibility(Some(k.clone()), true, t0);
        agg.set_main_bounds(&k, 800, 600, t0);
        agg.set_popout_visibility(Some(k.clone()), true, t0);
        agg.set_popout_bounds(&k, 1200, 500, t0);

        // max(800, 1200) = 1200 -> 1216; max(600, 500) = 600 -> 640.
        assert_eq!(
            agg.effective_state(&k),
            EffectiveViewportState {
                visible: true,
                width: 1216,
                height: 640,
            }
        );
        assert_eq!(
            agg.flush_due(t0 + VIEWPORT_REPORT_DEBOUNCE),
            vec![RemoteViewportUpdate {
                participant_id: "@bob:hs:DEV1".to_owned(),
                track_id: "TR_V1".to_owned(),
                visible: true,
                width: 1216,
                height: 640,
            }]
        );
    }

    #[test]
    fn both_main_and_popout_hidden_reports_effective_visible_false() {
        let mut agg = RemoteViewportAggregator::default();
        let t0 = Instant::now();
        let k = key("@bob:hs:DEV1", "TR_V1");

        agg.track_stream(k.clone(), t0);
        agg.set_main_visibility(Some(k.clone()), true, t0);
        agg.set_main_bounds(&k, 1280, 720, t0);
        let _ = agg.flush_due(t0 + VIEWPORT_REPORT_DEBOUNCE);

        let t1 = t0 + Duration::from_secs(1);
        agg.set_main_visibility(Some(k.clone()), false, t1);
        agg.set_popout_visibility(Some(k.clone()), false, t1);

        assert_eq!(
            agg.effective_state(&k),
            EffectiveViewportState {
                visible: false,
                width: 0,
                height: 0,
            }
        );
        assert_eq!(
            agg.flush_due(t1 + VIEWPORT_REPORT_DEBOUNCE),
            vec![RemoteViewportUpdate {
                participant_id: "@bob:hs:DEV1".to_owned(),
                track_id: "TR_V1".to_owned(),
                visible: false,
                width: 0,
                height: 0,
            }]
        );
    }

    #[test]
    fn continuous_resize_debounces_to_single_final_update_and_ignores_local_preview() {
        let mut agg = RemoteViewportAggregator::default();
        let t0 = Instant::now();
        let k = key("@bob:hs:DEV1", "TR_V1");

        // Local preview key must never be tracked or reported.
        let local = local_preview_stream_key();
        agg.track_stream(local.clone(), t0);
        agg.set_main_visibility(Some(local.clone()), true, t0);
        agg.set_main_bounds(&local, 1024, 576, t0);
        assert!(agg.next_deadline().is_none());

        agg.track_stream(k.clone(), t0);
        agg.set_main_visibility(Some(k.clone()), true, t0);
        // Simulate rapid drag resize every 50 ms across 5 steps.
        for (i, (w, h)) in [
            (700u32, 400u32),
            (850, 480),
            (1000, 560),
            (1150, 650),
            (1280, 720),
        ]
        .into_iter()
        .enumerate()
        {
            let ti = t0 + Duration::from_millis(50 * i as u64);
            agg.set_main_bounds(&k, w, h, ti);
            assert!(
                agg.flush_due(ti).is_empty(),
                "continuous resize must not spam SFU during drag"
            );
        }

        let last_drag = t0 + Duration::from_millis(200);
        assert!(agg
            .flush_due(last_drag + Duration::from_millis(299))
            .is_empty());
        assert_eq!(
            agg.flush_due(last_drag + VIEWPORT_REPORT_DEBOUNCE),
            vec![RemoteViewportUpdate {
                participant_id: "@bob:hs:DEV1".to_owned(),
                track_id: "TR_V1".to_owned(),
                visible: true,
                width: 1280,
                height: 768,
            }]
        );
        // No duplicate update when another resize lands inside the same 64px bucket.
        let t_same_bucket = last_drag + Duration::from_secs(1);
        agg.set_main_bounds(&k, 1250, 710, t_same_bucket);
        assert!(agg.next_deadline().is_none());
    }
}
