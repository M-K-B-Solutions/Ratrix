//! Deadline tracking for the local "stopped typing" timeout.
//!
//! One timer task serves a whole typing burst: keystrokes move the deadline, and the task
//! re-checks it when it wakes. All methods take `now` so the logic is testable without sleeping.

use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TypingIdleStep {
    /// Keep the task alive and check again after this long.
    Sleep(Duration),
    /// The user has been idle for the full timeout: clear typing state and end the task.
    Expired,
    /// Typing was cancelled (send, room switch, logout): end the task.
    Idle,
}

#[derive(Debug)]
pub(crate) struct TypingIdleTimer {
    timeout: Duration,
    deadline: Option<Instant>,
    task_running: bool,
}

impl TypingIdleTimer {
    pub(crate) fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            deadline: None,
            task_running: false,
        }
    }

    /// Re-arms the deadline. Returns `true` if the caller must spawn the timer task.
    #[must_use]
    pub(crate) fn keystroke(&mut self, now: Instant) -> bool {
        self.deadline = Some(now + self.timeout);
        !std::mem::replace(&mut self.task_running, true)
    }

    pub(crate) fn cancel(&mut self) {
        self.deadline = None;
    }

    /// Called by the timer task on start and after every sleep.
    pub(crate) fn poll(&mut self, now: Instant) -> TypingIdleStep {
        match self.deadline {
            Some(deadline) if now < deadline => TypingIdleStep::Sleep(deadline - now),
            Some(_) => {
                self.deadline = None;
                self.task_running = false;
                TypingIdleStep::Expired
            }
            None => {
                self.task_running = false;
                TypingIdleStep::Idle
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(4);

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn rapid_keystrokes_spawn_one_task() {
        let t0 = Instant::now();
        let mut timer = TypingIdleTimer::new(TIMEOUT);
        let spawns = (0..50).filter(|i| timer.keystroke(t0 + ms(i * 50))).count();
        assert_eq!(spawns, 1);
    }

    #[test]
    fn burst_coalesces_to_one_expiry_exactly_timeout_after_the_last_key() {
        let t0 = Instant::now();
        let mut timer = TypingIdleTimer::new(TIMEOUT);
        assert!(timer.keystroke(t0));
        assert_eq!(timer.poll(t0), TypingIdleStep::Sleep(TIMEOUT));
        for i in 1..=30 {
            assert!(!timer.keystroke(t0 + ms(i * 100)));
        }
        // First wake: the last key was at +3s, so there are 3s left.
        assert_eq!(timer.poll(t0 + TIMEOUT), TypingIdleStep::Sleep(ms(3000)));
        assert_eq!(timer.poll(t0 + ms(6999)), TypingIdleStep::Sleep(ms(1)));
        assert_eq!(timer.poll(t0 + ms(7000)), TypingIdleStep::Expired);
    }

    #[test]
    fn typing_again_after_expiry_spawns_a_new_task() {
        let t0 = Instant::now();
        let mut timer = TypingIdleTimer::new(TIMEOUT);
        assert!(timer.keystroke(t0));
        assert_eq!(timer.poll(t0 + TIMEOUT), TypingIdleStep::Expired);
        assert!(timer.keystroke(t0 + ms(9000)));
    }

    #[test]
    fn cancel_ends_the_task_without_expiring() {
        let t0 = Instant::now();
        let mut timer = TypingIdleTimer::new(TIMEOUT);
        assert!(timer.keystroke(t0));
        timer.cancel();
        assert_eq!(timer.poll(t0 + TIMEOUT), TypingIdleStep::Idle);
        assert!(timer.keystroke(t0 + ms(5000)));
    }

    #[test]
    fn keystroke_after_cancel_reuses_the_still_sleeping_task() {
        let t0 = Instant::now();
        let mut timer = TypingIdleTimer::new(TIMEOUT);
        assert!(timer.keystroke(t0));
        timer.cancel();
        assert!(!timer.keystroke(t0 + ms(1000)));
        assert_eq!(timer.poll(t0 + TIMEOUT), TypingIdleStep::Sleep(ms(1000)));
        assert_eq!(timer.poll(t0 + ms(5000)), TypingIdleStep::Expired);
    }
}
