//! Pure state machine for auto-hiding floating Call Stage chrome in fullscreen mode.

use std::time::{Duration, Instant};

/// Duration of pointer inactivity before fullscreen Call Stage chrome auto-hides.
pub const FULLSCREEN_CHROME_IDLE_TIMEOUT: Duration = Duration::from_millis(2_750);

/// Minimum spacing between deadline refresh bookkeeping updates during high-refresh pointer motion.
pub const FULLSCREEN_CHROME_REARM_THROTTLE: Duration = Duration::from_millis(250);

/// Active UI states that pin fullscreen chrome visible regardless of pointer inactivity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FullscreenChromePinContext {
    pub has_video: bool,
    pub mixer_popover_open: bool,
    pub preview_context_menu_open: bool,
    pub encoder_rack_open: bool,
    pub modal_open: bool,
    pub telemetry_hud_expanded: bool,
}

impl FullscreenChromePinContext {
    #[inline]
    pub const fn pins_visible(self) -> bool {
        !self.has_video
            || self.mixer_popover_open
            || self.preview_context_menu_open
            || self.encoder_rack_open
            || self.modal_open
            || self.telemetry_hud_expanded
    }
}

/// Action required by the GPUI shell after a pointer move or hover edge.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FullscreenChromeAction {
    pub needs_notify: bool,
    pub start_timer: bool,
}

/// Outcome of a single deadline-driven idle timer wake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FullscreenChromeTimerOutcome {
    Stale,
    SleepUntil(Instant),
    Hide,
    StopPinned,
}

/// Distinct floating fullscreen Call Stage chrome regions tracked via a zero-allocation bitmask.
///
/// Using per-region bits prevents moving from region A into adjacent region B from racing
/// `false` (leave A) after `true` (enter B) and accidentally unpinning chrome while still hovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FullscreenChromeRegion {
    CanvasOverlay = 0,
    TopBar = 1,
    TelemetryStrip = 2,
    AudioWarn = 3,
    MicWarn = 4,
    RtcError = 5,
    MultiStreamBar = 6,
    BottomBar = 7,
}

impl FullscreenChromeRegion {
    #[inline]
    pub const fn bit(self) -> u16 {
        1u16 << (self as u8)
    }
}

/// Pure, deadline-driven visibility controller for fullscreen Call Stage chrome.
///
/// A single timer task sleeps until `idle_deadline`, avoiding task spawning and redundant
/// `cx.notify()` repaints during continuous 144 Hz pointer movement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullscreenChromeState {
    chrome_visible: bool,
    hovered_regions: u16,
    idle_deadline: Option<Instant>,
    last_rearm_at: Option<Instant>,
    idle_timer_gen: u64,
    timer_loop_running: bool,
}

impl Default for FullscreenChromeState {
    fn default() -> Self {
        Self {
            chrome_visible: true,
            hovered_regions: 0,
            idle_deadline: None,
            last_rearm_at: None,
            idle_timer_gen: 0,
            timer_loop_running: false,
        }
    }
}

impl FullscreenChromeState {
    #[inline]
    pub const fn idle_timer_gen(&self) -> u64 {
        self.idle_timer_gen
    }

    #[inline]
    pub const fn hovered_regions_mask(&self) -> u16 {
        self.hovered_regions
    }

    #[inline]
    pub const fn is_hovering_chrome(&self) -> bool {
        self.hovered_regions != 0
    }

    #[inline]
    pub const fn is_pinned(&self, pin: FullscreenChromePinContext) -> bool {
        self.hovered_regions != 0 || pin.pins_visible()
    }

    #[inline]
    pub const fn is_visible(&self, pin: FullscreenChromePinContext) -> bool {
        self.chrome_visible || self.is_pinned(pin)
    }

    /// Resets chrome visible when entering fullscreen and returns whether to arm the idle timer.
    pub fn on_enter_fullscreen(
        &mut self,
        now: Instant,
        pin: FullscreenChromePinContext,
    ) -> FullscreenChromeAction {
        self.chrome_visible = true;
        self.hovered_regions = 0;
        self.idle_timer_gen = self.idle_timer_gen.wrapping_add(1);
        if self.is_pinned(pin) {
            self.idle_deadline = None;
            self.last_rearm_at = None;
            self.timer_loop_running = false;
            FullscreenChromeAction {
                needs_notify: true,
                start_timer: false,
            }
        } else {
            self.idle_deadline = Some(now + FULLSCREEN_CHROME_IDLE_TIMEOUT);
            self.last_rearm_at = Some(now);
            self.timer_loop_running = true;
            FullscreenChromeAction {
                needs_notify: true,
                start_timer: true,
            }
        }
    }

    /// Resets all transient fullscreen chrome state when exiting fullscreen.
    pub fn on_exit_fullscreen(&mut self) {
        self.chrome_visible = true;
        self.hovered_regions = 0;
        self.idle_deadline = None;
        self.last_rearm_at = None;
        self.idle_timer_gen = self.idle_timer_gen.wrapping_add(1);
        self.timer_loop_running = false;
    }

    /// Handles pointer motion inside fullscreen Call Stage without spawning or notifying redundantly.
    pub fn on_pointer_move(
        &mut self,
        now: Instant,
        pin: FullscreenChromePinContext,
    ) -> FullscreenChromeAction {
        let was_hidden = !self.chrome_visible;
        if was_hidden {
            self.chrome_visible = true;
            self.last_rearm_at = Some(now);
            if self.is_pinned(pin) {
                self.idle_deadline = None;
                return FullscreenChromeAction {
                    needs_notify: true,
                    start_timer: false,
                };
            }
            self.idle_deadline = Some(now + FULLSCREEN_CHROME_IDLE_TIMEOUT);
            let start_timer = !self.timer_loop_running;
            if start_timer {
                self.idle_timer_gen = self.idle_timer_gen.wrapping_add(1);
                self.timer_loop_running = true;
            }
            return FullscreenChromeAction {
                needs_notify: true,
                start_timer,
            };
        }

        if self.is_pinned(pin) {
            self.idle_deadline = None;
            return FullscreenChromeAction::default();
        }

        let should_rearm = self.last_rearm_at.is_none_or(|prev| {
            now.saturating_duration_since(prev) >= FULLSCREEN_CHROME_REARM_THROTTLE
        });
        if should_rearm || self.idle_deadline.is_none() {
            self.last_rearm_at = Some(now);
            self.idle_deadline = Some(now + FULLSCREEN_CHROME_IDLE_TIMEOUT);
        }

        let start_timer = !self.timer_loop_running;
        if start_timer {
            self.idle_timer_gen = self.idle_timer_gen.wrapping_add(1);
            self.timer_loop_running = true;
        }
        FullscreenChromeAction {
            needs_notify: false,
            start_timer,
        }
    }

    /// Tracks hover over a specific interactive floating fullscreen chrome region.
    pub fn on_hover_region(
        &mut self,
        region: FullscreenChromeRegion,
        hovered: bool,
        now: Instant,
        pin: FullscreenChromePinContext,
    ) -> FullscreenChromeAction {
        let was_hovering = self.hovered_regions != 0;
        if hovered {
            self.hovered_regions |= region.bit();
        } else {
            self.hovered_regions &= !region.bit();
        }
        let now_hovering = self.hovered_regions != 0;
        if was_hovering == now_hovering {
            return FullscreenChromeAction::default();
        }
        let was_visible = self.chrome_visible;
        if now_hovering {
            self.chrome_visible = true;
            self.idle_deadline = None;
            return FullscreenChromeAction {
                needs_notify: !was_visible,
                start_timer: false,
            };
        }

        if self.is_pinned(pin) {
            self.idle_deadline = None;
            return FullscreenChromeAction::default();
        }
        self.idle_deadline = Some(now + FULLSCREEN_CHROME_IDLE_TIMEOUT);
        self.last_rearm_at = Some(now);
        let start_timer = !self.timer_loop_running;
        if start_timer {
            self.idle_timer_gen = self.idle_timer_gen.wrapping_add(1);
            self.timer_loop_running = true;
        }
        FullscreenChromeAction {
            needs_notify: false,
            start_timer,
        }
    }

    /// Gates fullscreen hover state against `window.is_window_hovered()`.
    ///
    /// When the pointer leaves the window (e.g. onto another monitor where GPUI may not deliver
    /// `MouseExited`), clears all hovered region bits immediately and arms the idle timer so
    /// chrome cannot stay stuck visible.
    pub fn on_window_hover_changed(
        &mut self,
        window_hovered: bool,
        now: Instant,
        pin: FullscreenChromePinContext,
    ) -> FullscreenChromeAction {
        if window_hovered {
            return FullscreenChromeAction::default();
        }
        let had_hover = self.hovered_regions != 0;
        self.hovered_regions = 0;
        if self.is_pinned(pin) {
            self.idle_deadline = None;
            return FullscreenChromeAction::default();
        }
        if !self.chrome_visible {
            return FullscreenChromeAction::default();
        }
        if had_hover || self.idle_deadline.is_none() {
            self.idle_deadline = Some(now + FULLSCREEN_CHROME_IDLE_TIMEOUT);
            self.last_rearm_at = Some(now);
        }
        let start_timer = !self.timer_loop_running;
        if start_timer {
            self.idle_timer_gen = self.idle_timer_gen.wrapping_add(1);
            self.timer_loop_running = true;
        }
        FullscreenChromeAction {
            needs_notify: false,
            start_timer,
        }
    }

    /// Backwards-compatible single-region hover helper (delegates to [`FullscreenChromeRegion::TopBar`]).
    pub fn on_hover_chrome(
        &mut self,
        hovered: bool,
        now: Instant,
        pin: FullscreenChromePinContext,
    ) -> FullscreenChromeAction {
        self.on_hover_region(FullscreenChromeRegion::TopBar, hovered, now, pin)
    }

    /// Ensures the idle timer is armed if chrome is currently unpinned while in fullscreen
    /// (for example right after a popover, modal, or telemetry HUD closes).
    pub fn ensure_timer_armed(
        &mut self,
        now: Instant,
        pin: FullscreenChromePinContext,
    ) -> FullscreenChromeAction {
        if self.is_pinned(pin) {
            self.idle_deadline = None;
            return FullscreenChromeAction::default();
        }
        if !self.chrome_visible || self.timer_loop_running {
            return FullscreenChromeAction::default();
        }
        self.idle_deadline = Some(now + FULLSCREEN_CHROME_IDLE_TIMEOUT);
        self.last_rearm_at = Some(now);
        self.idle_timer_gen = self.idle_timer_gen.wrapping_add(1);
        self.timer_loop_running = true;
        FullscreenChromeAction {
            needs_notify: false,
            start_timer: true,
        }
    }

    /// Advances the single deadline-driven idle loop when a sleep expires.
    pub fn on_timer_tick(
        &mut self,
        expected_gen: u64,
        now: Instant,
        pin: FullscreenChromePinContext,
    ) -> FullscreenChromeTimerOutcome {
        if expected_gen != self.idle_timer_gen {
            return FullscreenChromeTimerOutcome::Stale;
        }
        if self.is_pinned(pin) {
            self.chrome_visible = true;
            self.idle_deadline = None;
            self.timer_loop_running = false;
            return FullscreenChromeTimerOutcome::StopPinned;
        }
        let deadline = self.idle_deadline.unwrap_or(now);
        if now < deadline {
            return FullscreenChromeTimerOutcome::SleepUntil(deadline);
        }
        self.chrome_visible = false;
        self.idle_deadline = None;
        self.timer_loop_running = false;
        FullscreenChromeTimerOutcome::Hide
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unpinned_video() -> FullscreenChromePinContext {
        FullscreenChromePinContext {
            has_video: true,
            ..Default::default()
        }
    }

    #[test]
    fn enters_visible_hides_after_idle_timeout_and_reveals_on_move() {
        let t0 = Instant::now();
        let pin = unpinned_video();
        let mut st = FullscreenChromeState::default();

        let enter = st.on_enter_fullscreen(t0, pin);
        assert!(enter.needs_notify && enter.start_timer);
        assert!(st.is_visible(pin));
        let gen = st.idle_timer_gen();

        // High-refresh pointer motion within throttle window does not notify or respawn.
        let move_fast = st.on_pointer_move(t0 + Duration::from_millis(16), pin);
        assert!(!move_fast.needs_notify && !move_fast.start_timer);

        // Motion after throttle window extends deadline without respawning or notifying.
        let move_later = st.on_pointer_move(t0 + Duration::from_secs(1), pin);
        assert!(!move_later.needs_notify && !move_later.start_timer);

        // Original deadline wakes early and sleeps until extended deadline.
        assert_eq!(
            st.on_timer_tick(gen, t0 + FULLSCREEN_CHROME_IDLE_TIMEOUT, pin),
            FullscreenChromeTimerOutcome::SleepUntil(
                t0 + Duration::from_secs(1) + FULLSCREEN_CHROME_IDLE_TIMEOUT
            )
        );
        assert!(st.is_visible(pin));

        // At extended deadline chrome hides cleanly.
        let hide_at = t0 + Duration::from_secs(1) + FULLSCREEN_CHROME_IDLE_TIMEOUT;
        assert_eq!(
            st.on_timer_tick(gen, hide_at, pin),
            FullscreenChromeTimerOutcome::Hide
        );
        assert!(!st.is_visible(pin));

        // Next pointer move reveals immediately and arms a fresh timer.
        let reveal = st.on_pointer_move(hide_at + Duration::from_millis(500), pin);
        assert!(reveal.needs_notify && reveal.start_timer);
        assert!(st.is_visible(pin));
    }

    #[test]
    fn hover_and_pin_contexts_keep_chrome_visible_and_exit_resets_cleanly() {
        let t0 = Instant::now();
        let pin = unpinned_video();
        let mut st = FullscreenChromeState::default();
        let _ = st.on_enter_fullscreen(t0, pin);
        let gen = st.idle_timer_gen();

        // Hover pins chrome visible and stops the timer on tick.
        let hover_on = st.on_hover_chrome(true, t0 + Duration::from_millis(200), pin);
        assert!(!hover_on.start_timer);
        assert_eq!(
            st.on_timer_tick(gen, t0 + Duration::from_secs(10), pin),
            FullscreenChromeTimerOutcome::StopPinned
        );
        assert!(st.is_visible(pin));

        // Leaving hover re-arms the idle timer.
        let hover_off = st.on_hover_chrome(false, t0 + Duration::from_secs(11), pin);
        assert!(hover_off.start_timer);
        let gen2 = st.idle_timer_gen();
        assert_eq!(
            st.on_timer_tick(gen, t0 + Duration::from_secs(15), pin),
            FullscreenChromeTimerOutcome::Stale
        );

        // Every pin flag keeps chrome visible and stops the timer cleanly.
        for active_pin in [
            FullscreenChromePinContext {
                has_video: false,
                ..Default::default()
            },
            FullscreenChromePinContext {
                has_video: true,
                mixer_popover_open: true,
                ..Default::default()
            },
            FullscreenChromePinContext {
                has_video: true,
                preview_context_menu_open: true,
                ..Default::default()
            },
            FullscreenChromePinContext {
                has_video: true,
                encoder_rack_open: true,
                ..Default::default()
            },
            FullscreenChromePinContext {
                has_video: true,
                modal_open: true,
                ..Default::default()
            },
            FullscreenChromePinContext {
                has_video: true,
                telemetry_hud_expanded: true,
                ..Default::default()
            },
        ] {
            assert!(st.is_pinned(active_pin));
            assert!(st.is_visible(active_pin));
        }

        // Unpinning while visible re-arms; hiding then exiting resets chrome visible.
        assert_eq!(
            st.on_timer_tick(gen2, t0 + Duration::from_secs(15), pin),
            FullscreenChromeTimerOutcome::Hide
        );
        assert!(!st.is_visible(pin));

        st.on_exit_fullscreen();
        assert!(st.is_visible(pin));
        assert!(!st.is_hovering_chrome());
        assert_eq!(
            st.on_timer_tick(gen2, t0 + Duration::from_secs(20), pin),
            FullscreenChromeTimerOutcome::Stale
        );
    }

    #[test]
    fn bitmask_hover_prevents_adjacent_bar_race_and_window_leave_clears_all_bits() {
        let t0 = Instant::now();
        let pin = unpinned_video();
        let mut st = FullscreenChromeState::default();
        let _ = st.on_enter_fullscreen(t0, pin);

        // Hover region A (TopBar), then enter adjacent region B (MultiStreamBar) before leaving A.
        let _ = st.on_hover_region(
            FullscreenChromeRegion::TopBar,
            true,
            t0 + Duration::from_millis(100),
            pin,
        );
        assert!(st.is_hovering_chrome());
        assert_eq!(
            st.hovered_regions_mask(),
            FullscreenChromeRegion::TopBar.bit()
        );

        let _ = st.on_hover_region(
            FullscreenChromeRegion::MultiStreamBar,
            true,
            t0 + Duration::from_millis(120),
            pin,
        );
        assert_eq!(
            st.hovered_regions_mask(),
            FullscreenChromeRegion::TopBar.bit() | FullscreenChromeRegion::MultiStreamBar.bit()
        );

        // Leaving region A while still inside region B MUST keep chrome hovered & pinned.
        let leave_a = st.on_hover_region(
            FullscreenChromeRegion::TopBar,
            false,
            t0 + Duration::from_millis(130),
            pin,
        );
        assert!(!leave_a.start_timer);
        assert!(st.is_hovering_chrome());
        assert_eq!(
            st.hovered_regions_mask(),
            FullscreenChromeRegion::MultiStreamBar.bit()
        );

        // Pointer leaves window to another monitor (`!window.is_window_hovered()`):
        // clears all hovered region bits immediately and arms/refreshes the idle timer.
        let leave_win = st.on_window_hover_changed(false, t0 + Duration::from_secs(2), pin);
        assert!(!st.is_hovering_chrome());
        assert_eq!(st.hovered_regions_mask(), 0);
        assert!(!leave_win.needs_notify);

        // After idle timeout elapses, chrome hides cleanly.
        let gen = st.idle_timer_gen();
        assert_eq!(
            st.on_timer_tick(
                gen,
                t0 + Duration::from_secs(2) + FULLSCREEN_CHROME_IDLE_TIMEOUT,
                pin
            ),
            FullscreenChromeTimerOutcome::Hide
        );
        assert!(!st.is_visible(pin));
    }
}
