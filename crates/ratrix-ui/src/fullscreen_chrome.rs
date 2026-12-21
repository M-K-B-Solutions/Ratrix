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

/// Pure, deadline-driven visibility controller for fullscreen Call Stage chrome.
///
/// A single timer task sleeps until `idle_deadline`, avoiding task spawning and redundant
/// `cx.notify()` repaints during continuous 144 Hz pointer movement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullscreenChromeState {
    chrome_visible: bool,
    hovering_chrome: bool,
    idle_deadline: Option<Instant>,
    last_rearm_at: Option<Instant>,
    idle_timer_gen: u64,
    timer_loop_running: bool,
}

impl Default for FullscreenChromeState {
    fn default() -> Self {
        Self {
            chrome_visible: true,
            hovering_chrome: false,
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
    pub const fn is_hovering_chrome(&self) -> bool {
        self.hovering_chrome
    }

    #[inline]
    pub const fn is_pinned(&self, pin: FullscreenChromePinContext) -> bool {
        self.hovering_chrome || pin.pins_visible()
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
        self.hovering_chrome = false;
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
        self.hovering_chrome = false;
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

    /// Tracks hover over interactive floating fullscreen chrome containers.
    pub fn on_hover_chrome(
        &mut self,
        hovered: bool,
        now: Instant,
        pin: FullscreenChromePinContext,
    ) -> FullscreenChromeAction {
        if self.hovering_chrome == hovered {
            return FullscreenChromeAction::default();
        }
        let was_visible = self.chrome_visible;
        self.hovering_chrome = hovered;
        if hovered {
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
}
