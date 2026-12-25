//! Main-thread system tray contract for platforms whose tray handle is `!Send`.
//!
//! Windows `tray-icon` handles (`Rc<RefCell<..>>` around `Shell_NotifyIconW` state) must be
//! created, updated, and dropped on GPUI's foreground thread. Every tray update producer in the
//! shell already runs there with the [`ForegroundTraySlot`] in hand, so a foreground tray is
//! updated synchronously in place: zero channels, zero foreground tasks, zero timers, and no
//! cross-thread hop that could outlive GPUI's executor on shutdown.
//!
//! Platforms whose tray lives on the background Tokio runtime (Linux `ksni`) install no
//! foreground tray; their updates flow as [`DesktopCommand::UpdateTray`], minus consecutive
//! duplicates.

use crate::desktop_bridge::{DesktopBridge, DesktopCommand};

/// Tooltip a foreground tray must be constructed with (matches [`TrayVisual::initial`]).
pub const INITIAL_TRAY_TOOLTIP: &str = "Ratrix";

/// Tooltip shown while no Matrix session is logged in.
pub const SIGNED_OUT_TRAY_TOOLTIP: &str = "Ratrix (Signed Out)";

/// `NOTIFYICONDATAW::szTip` holds 128 UTF-16 units including the NUL terminator, and
/// `tray-icon` copies at most 128 units, so longer text would lose its terminator.
pub const MAX_TRAY_TOOLTIP_UTF16_UNITS: usize = 127;

/// Main-thread system tray handle owned by GPUI's foreground coordinator.
pub trait ForegroundTray {
    /// Applies only the changed parts of the tray visual. Always called on the GPUI foreground
    /// thread, and never with an empty delta.
    fn apply(&mut self, delta: TrayVisualDelta<'_>);
}

/// Runs once on the GPUI foreground thread at startup to build the platform's main-thread tray.
/// Returns `None` when the tray could not be created.
pub type ForegroundTrayInit = Box<dyn FnOnce() -> Option<Box<dyn ForegroundTray>>>;

/// Action bound to the tray context menu's dynamic primary item (Linux `ksni` & Windows `tray-icon`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayPrimaryAction {
    /// Restore, reopen, or focus the main window (`DesktopEvent::ShowWindow`).
    Show,
    /// Hide the main window to the system tray (`DesktopEvent::HideWindow`).
    HideToTray,
}

impl TrayPrimaryAction {
    /// Resolves the dynamic primary tray menu action from real main-window visibility and whether
    /// hiding to tray is enabled (`minimize_to_tray_on_close && tray_available`).
    #[inline]
    pub const fn from_state(window_visible: bool, can_hide_to_tray: bool) -> Self {
        if window_visible && can_hide_to_tray {
            Self::HideToTray
        } else {
            Self::Show
        }
    }

    /// Canonical label shared across Linux `ksni` and Windows `tray-icon` menus.
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Show => "Show Ratrix",
            Self::HideToTray => "Hide to Tray",
        }
    }
}

/// Tray state the foreground coordinator publishes whenever auth, unread, or window state moves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayUpdate {
    pub tooltip: String,
    pub unread_count: u32,
    pub window_visible: bool,
    pub can_hide_to_tray: bool,
    pub logged_in: bool,
}

impl TrayUpdate {
    /// Converts into the background-host command used by trays living on the Tokio runtime.
    pub fn into_command(self) -> DesktopCommand {
        DesktopCommand::UpdateTray {
            tooltip: self.tooltip,
            unread_count: self.unread_count,
            window_visible: self.window_visible,
            can_hide_to_tray: self.can_hide_to_tray,
            logged_in: self.logged_in,
        }
    }
}

/// Rendered foreground tray state: tooltip text, unread-dot icon variant, and dynamic menu state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayVisual {
    pub tooltip: String,
    pub has_unread: bool,
    pub window_visible: bool,
    pub can_hide_to_tray: bool,
}

impl TrayVisual {
    /// Visual a foreground tray is constructed with, before any update is published.
    pub fn initial() -> Self {
        Self {
            tooltip: INITIAL_TRAY_TOOLTIP.to_owned(),
            has_unread: false,
            window_visible: true,
            can_hide_to_tray: false,
        }
    }

    /// Resolves the dynamic primary menu item action for this tray visual.
    #[inline]
    pub const fn primary_action(&self) -> TrayPrimaryAction {
        TrayPrimaryAction::from_state(self.window_visible, self.can_hide_to_tray)
    }

    /// Derives the rendered visual, mirroring the Linux tray's status label wording.
    pub fn from_update(update: &TrayUpdate) -> Self {
        let tooltip = if !update.logged_in {
            SIGNED_OUT_TRAY_TOOLTIP.to_owned()
        } else if update.unread_count > 0 {
            format!("{} ({} unread)", update.tooltip, update.unread_count)
        } else {
            update.tooltip.clone()
        };
        Self {
            tooltip: clamp_utf16_units(&tooltip, MAX_TRAY_TOOLTIP_UTF16_UNITS).to_owned(),
            has_unread: update.unread_count > 0,
            window_visible: update.window_visible,
            can_hide_to_tray: update.can_hide_to_tray,
        }
    }

    /// Returns the fields of `next` that differ from `self`.
    pub fn delta_to<'a>(&self, next: &'a TrayVisual) -> TrayVisualDelta<'a> {
        TrayVisualDelta {
            tooltip: (self.tooltip != next.tooltip).then_some(next.tooltip.as_str()),
            has_unread: (self.has_unread != next.has_unread).then_some(next.has_unread),
            window_visible: (self.window_visible != next.window_visible)
                .then_some(next.window_visible),
            can_hide_to_tray: (self.can_hide_to_tray != next.can_hide_to_tray)
                .then_some(next.can_hide_to_tray),
        }
    }
}

/// Changed tray fields; `None` means "leave as is" (no tooltip call, no icon regeneration).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TrayVisualDelta<'a> {
    pub tooltip: Option<&'a str>,
    pub has_unread: Option<bool>,
    pub window_visible: Option<bool>,
    pub can_hide_to_tray: Option<bool>,
}

impl TrayVisualDelta<'_> {
    pub fn is_empty(&self) -> bool {
        self.tooltip.is_none()
            && self.has_unread.is_none()
            && self.window_visible.is_none()
            && self.can_hide_to_tray.is_none()
    }
}

/// What [`ForegroundTraySlot::publish`] did with an update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayPublishOutcome {
    /// No foreground tray on this platform: sent to the background host as `UpdateTray`.
    Forwarded,
    /// Applied to the foreground tray.
    Applied,
    /// Identical to the last applied visual or last forwarded update: nothing touched.
    Unchanged,
    /// The foreground tray failed to start or is already shut down, or the background host's
    /// channel rejected the update: dropped.
    Discarded,
}

enum SlotState {
    Background {
        /// Last update the host's channel accepted.
        forwarded: Option<TrayUpdate>,
    },
    Active {
        tray: Box<dyn ForegroundTray>,
        applied: TrayVisual,
    },
    Failed,
    Closed,
}

/// Owns the optional main-thread tray and routes every tray update published by the coordinator.
pub struct ForegroundTraySlot {
    state: SlotState,
}

impl ForegroundTraySlot {
    /// Runs `init` (on the calling, i.e. GPUI foreground, thread) and stores the resulting tray.
    pub fn install(init: Option<ForegroundTrayInit>) -> Self {
        let state = match init {
            None => SlotState::Background { forwarded: None },
            Some(init) => match init() {
                Some(tray) => SlotState::Active {
                    tray,
                    applied: TrayVisual::initial(),
                },
                None => SlotState::Failed,
            },
        };
        Self { state }
    }

    /// Resolves the effective tray availability: a foreground tray that failed to start can never
    /// restore a hidden window, so it must not keep the process alive on window close.
    pub fn resolve_tray_available(&self, host_reports_tray: bool) -> bool {
        match self.state {
            SlotState::Failed => false,
            SlotState::Background { .. } | SlotState::Active { .. } | SlotState::Closed => {
                host_reports_tray
            }
        }
    }

    /// Routes one tray update: forwards it to the background host, or applies only the changed
    /// fields to the foreground tray.
    pub fn publish(&mut self, update: TrayUpdate, bridge: &DesktopBridge) -> TrayPublishOutcome {
        match &mut self.state {
            SlotState::Background { forwarded } => {
                if forwarded.as_ref() == Some(&update) {
                    return TrayPublishOutcome::Unchanged;
                }
                if !bridge.try_send(update.clone().into_command()) {
                    return TrayPublishOutcome::Discarded;
                }
                *forwarded = Some(update);
                TrayPublishOutcome::Forwarded
            }
            SlotState::Failed | SlotState::Closed => TrayPublishOutcome::Discarded,
            SlotState::Active { tray, applied } => {
                let next = TrayVisual::from_update(&update);
                let delta = applied.delta_to(&next);
                if delta.is_empty() {
                    return TrayPublishOutcome::Unchanged;
                }
                tray.apply(delta);
                *applied = next;
                TrayPublishOutcome::Applied
            }
        }
    }

    /// Drops the foreground tray on the calling thread (GPUI's foreground thread on quit) and
    /// discards every later update. Idempotent; returns `true` if a tray was dropped.
    pub fn shutdown(&mut self) -> bool {
        match self.state {
            SlotState::Active { .. } => {
                self.state = SlotState::Closed;
                true
            }
            SlotState::Background { .. } | SlotState::Failed | SlotState::Closed => false,
        }
    }
}

/// Truncates `text` to at most `max_units` UTF-16 code units without splitting a character.
pub fn clamp_utf16_units(text: &str, max_units: usize) -> &str {
    let mut units = 0;
    for (idx, ch) in text.char_indices() {
        units += ch.len_utf16();
        if units > max_units {
            return &text[..idx];
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc, thread::ThreadId};

    use super::*;
    use crate::desktop_bridge::create_desktop_bridge;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct RecordedDelta {
        tooltip: Option<String>,
        has_unread: Option<bool>,
        window_visible: Option<bool>,
        can_hide_to_tray: Option<bool>,
    }

    type AppliedLog = Rc<RefCell<Vec<RecordedDelta>>>;

    struct RecordingTray {
        applied: AppliedLog,
        dropped_on: Rc<RefCell<Option<ThreadId>>>,
    }

    impl ForegroundTray for RecordingTray {
        fn apply(&mut self, delta: TrayVisualDelta<'_>) {
            assert!(!delta.is_empty(), "slot must never apply an empty delta");
            self.applied.borrow_mut().push(RecordedDelta {
                tooltip: delta.tooltip.map(str::to_owned),
                has_unread: delta.has_unread,
                window_visible: delta.window_visible,
                can_hide_to_tray: delta.can_hide_to_tray,
            });
        }
    }

    impl Drop for RecordingTray {
        fn drop(&mut self) {
            *self.dropped_on.borrow_mut() = Some(std::thread::current().id());
        }
    }

    fn recording_slot() -> (
        ForegroundTraySlot,
        AppliedLog,
        Rc<RefCell<Option<ThreadId>>>,
    ) {
        let applied: AppliedLog = Rc::default();
        let dropped_on = Rc::new(RefCell::new(None));
        let tray = RecordingTray {
            applied: Rc::clone(&applied),
            dropped_on: Rc::clone(&dropped_on),
        };
        let init: ForegroundTrayInit = Box::new(move || Some(Box::new(tray)));
        (ForegroundTraySlot::install(Some(init)), applied, dropped_on)
    }

    fn update(tooltip: &str, unread_count: u32, window_visible: bool) -> TrayUpdate {
        TrayUpdate {
            tooltip: tooltip.to_owned(),
            unread_count,
            window_visible,
            can_hide_to_tray: true,
            logged_in: true,
        }
    }

    #[test]
    fn visual_mirrors_linux_status_label_wording() {
        let signed_out = TrayUpdate {
            logged_in: false,
            ..update("Ratrix (@a:hs) E2EE", 3, true)
        };
        assert_eq!(
            TrayVisual::from_update(&signed_out),
            TrayVisual {
                tooltip: SIGNED_OUT_TRAY_TOOLTIP.to_owned(),
                has_unread: true,
                window_visible: true,
                can_hide_to_tray: true,
            }
        );
        assert_eq!(
            TrayVisual::from_update(&update("Ratrix (@a:hs) E2EE", 0, true)).tooltip,
            "Ratrix (@a:hs) E2EE"
        );
        let unread = TrayVisual::from_update(&update("Ratrix (@a:hs) E2EE", 4, true));
        assert_eq!(unread.tooltip, "Ratrix (@a:hs) E2EE (4 unread)");
        assert!(unread.has_unread);
        assert_eq!(unread.primary_action(), TrayPrimaryAction::HideToTray);
        assert_eq!(unread.primary_action().label(), "Hide to Tray");
    }

    #[test]
    fn primary_action_syncs_with_visibility_and_hide_capability() {
        assert_eq!(
            TrayPrimaryAction::from_state(true, true),
            TrayPrimaryAction::HideToTray
        );
        assert_eq!(
            TrayPrimaryAction::from_state(true, true).label(),
            "Hide to Tray"
        );
        assert_eq!(
            TrayPrimaryAction::from_state(false, true),
            TrayPrimaryAction::Show
        );
        assert_eq!(
            TrayPrimaryAction::from_state(false, true).label(),
            "Show Ratrix"
        );
        assert_eq!(
            TrayPrimaryAction::from_state(true, false),
            TrayPrimaryAction::Show
        );
        assert_eq!(
            TrayPrimaryAction::from_state(false, false),
            TrayPrimaryAction::Show
        );
    }

    #[test]
    fn tooltip_is_clamped_to_shell_notify_icon_limit_on_char_boundary() {
        assert_eq!(clamp_utf16_units("abc", 3), "abc");
        assert_eq!(clamp_utf16_units("abcd", 3), "abc");
        // U+1F400 RAT is a surrogate pair (2 UTF-16 units): never split it.
        assert_eq!(clamp_utf16_units("ab\u{1F400}", 3), "ab");
        assert_eq!(clamp_utf16_units("ab\u{1F400}", 4), "ab\u{1F400}");

        let long_user = format!("Ratrix (@{}:hs) E2EE", "x".repeat(200));
        let visual = TrayVisual::from_update(&update(&long_user, 0, true));
        assert_eq!(
            visual.tooltip.encode_utf16().count(),
            MAX_TRAY_TOOLTIP_UTF16_UNITS
        );
    }

    #[test]
    fn active_slot_applies_only_changed_fields_including_visibility_and_hide_capability() {
        let (bridge, endpoints) = create_desktop_bridge(true);
        let (mut slot, applied, _) = recording_slot();

        // Same visual as the construction-time tray: nothing to apply.
        let initial_equivalent = TrayUpdate {
            can_hide_to_tray: false,
            ..update(INITIAL_TRAY_TOOLTIP, 0, true)
        };
        assert_eq!(
            slot.publish(initial_equivalent, &bridge),
            TrayPublishOutcome::Unchanged
        );

        let steps = [
            update("Ratrix (@a:hs) E2EE", 0, true), // tooltip + can_hide_to_tray -> true
            update("Ratrix (@a:hs) E2EE", 0, false), // window visibility changes -> applied!
            update("Ratrix (@a:hs) E2EE", 0, false), // duplicate -> unchanged
            update("Ratrix (@a:hs) E2EE", 2, false), // unread changes
            update("Ratrix (@a:hs) E2EE", 2, true), // window restored -> applied!
            update("Ratrix (@a:hs) E2EE", 0, true), // unread cleared
        ];
        let outcomes: Vec<_> = steps
            .into_iter()
            .map(|u| slot.publish(u, &bridge))
            .collect();
        assert_eq!(
            outcomes,
            [
                TrayPublishOutcome::Applied,
                TrayPublishOutcome::Applied,
                TrayPublishOutcome::Unchanged,
                TrayPublishOutcome::Applied,
                TrayPublishOutcome::Applied,
                TrayPublishOutcome::Applied,
            ]
        );
        assert_eq!(
            *applied.borrow(),
            [
                RecordedDelta {
                    tooltip: Some("Ratrix (@a:hs) E2EE".to_owned()),
                    has_unread: None,
                    window_visible: None,
                    can_hide_to_tray: Some(true),
                },
                RecordedDelta {
                    tooltip: None,
                    has_unread: None,
                    window_visible: Some(false),
                    can_hide_to_tray: None,
                },
                RecordedDelta {
                    tooltip: Some("Ratrix (@a:hs) E2EE (2 unread)".to_owned()),
                    has_unread: Some(true),
                    window_visible: None,
                    can_hide_to_tray: None,
                },
                RecordedDelta {
                    tooltip: None,
                    has_unread: None,
                    window_visible: Some(true),
                    can_hide_to_tray: None,
                },
                RecordedDelta {
                    tooltip: Some("Ratrix (@a:hs) E2EE".to_owned()),
                    has_unread: Some(false),
                    window_visible: None,
                    can_hide_to_tray: None,
                },
            ]
        );
        // The foreground tray consumed every update: nothing reached the background host.
        assert!(endpoints.cmd_rx.try_recv().is_err());
    }

    #[test]
    fn unread_count_change_with_same_dot_state_updates_tooltip_but_not_icon() {
        let (bridge, _endpoints) = create_desktop_bridge(true);
        let (mut slot, applied, _) = recording_slot();
        slot.publish(update("T", 1, true), &bridge);
        slot.publish(update("T", 5, true), &bridge);
        assert_eq!(
            *applied.borrow(),
            [
                RecordedDelta {
                    tooltip: Some("T (1 unread)".to_owned()),
                    has_unread: Some(true),
                    window_visible: None,
                    can_hide_to_tray: Some(true),
                },
                RecordedDelta {
                    tooltip: Some("T (5 unread)".to_owned()),
                    has_unread: None,
                    window_visible: None,
                    can_hide_to_tray: None,
                },
            ]
        );
    }

    #[test]
    fn background_slot_skips_identical_consecutive_updates() {
        let (bridge, endpoints) = create_desktop_bridge(true);
        let mut slot = ForegroundTraySlot::install(None);
        let first = update("A", 0, true);
        assert_eq!(
            slot.publish(first.clone(), &bridge),
            TrayPublishOutcome::Forwarded
        );
        for _ in 0..5 {
            assert_eq!(
                slot.publish(first.clone(), &bridge),
                TrayPublishOutcome::Unchanged
            );
        }
        let received: Vec<_> = endpoints.cmd_rx.try_iter().collect();
        assert_eq!(received, [first.into_command()]);
        assert!(!slot.shutdown());
        assert!(slot.resolve_tray_available(true));
    }

    #[test]
    fn background_slot_dispatches_a_change_in_any_field() {
        let (bridge, endpoints) = create_desktop_bridge(true);
        let mut slot = ForegroundTraySlot::install(None);
        let steps = [
            update("A", 0, true),
            update("B", 0, true),  // tooltip
            update("B", 7, true),  // unread count
            update("B", 7, false), // window visibility (drives the Show/Hide menu label)
            TrayUpdate {
                logged_in: false,
                ..update("B", 7, false)
            },
            update("A", 0, true), // returning to an earlier state is still a change
        ];
        for u in steps.clone() {
            assert_eq!(slot.publish(u, &bridge), TrayPublishOutcome::Forwarded);
        }
        let received: Vec<_> = endpoints.cmd_rx.try_iter().collect();
        assert_eq!(received, steps.map(TrayUpdate::into_command));
    }

    #[test]
    fn background_slot_retries_an_update_the_full_channel_dropped() {
        let (bridge, endpoints) = create_desktop_bridge(true);
        let mut slot = ForegroundTraySlot::install(None);
        let filler = DesktopCommand::StopRingtone;
        while endpoints.cmd_rx.len() < endpoints.cmd_rx.capacity().unwrap() {
            bridge.send(filler.clone());
        }
        let wanted = update("A", 3, true);
        assert_eq!(
            slot.publish(wanted.clone(), &bridge),
            TrayPublishOutcome::Discarded
        );
        endpoints.cmd_rx.drain();
        assert_eq!(
            slot.publish(wanted.clone(), &bridge),
            TrayPublishOutcome::Forwarded
        );
        assert_eq!(endpoints.cmd_rx.try_recv(), Ok(wanted.into_command()));
    }

    #[test]
    fn failed_init_discards_updates_and_reports_no_tray() {
        let (bridge, endpoints) = create_desktop_bridge(true);
        let init: ForegroundTrayInit = Box::new(|| None);
        let mut slot = ForegroundTraySlot::install(Some(init));
        assert!(!slot.resolve_tray_available(true));
        assert_eq!(
            slot.publish(update("A", 1, true), &bridge),
            TrayPublishOutcome::Discarded
        );
        assert!(endpoints.cmd_rx.try_recv().is_err());
    }

    #[test]
    fn shutdown_drops_tray_on_calling_thread_exactly_once_then_discards() {
        let (bridge, endpoints) = create_desktop_bridge(true);
        let (mut slot, applied, dropped_on) = recording_slot();
        assert!(slot.resolve_tray_available(true));
        assert!(dropped_on.borrow().is_none());

        assert!(slot.shutdown());
        assert_eq!(*dropped_on.borrow(), Some(std::thread::current().id()));
        assert!(!slot.shutdown(), "shutdown must be idempotent");

        assert_eq!(
            slot.publish(update("late", 9, true), &bridge),
            TrayPublishOutcome::Discarded
        );
        assert!(applied.borrow().is_empty());
        assert!(endpoints.cmd_rx.try_recv().is_err());
    }

    #[test]
    fn dropping_active_slot_drops_tray() {
        let (slot, _, dropped_on) = recording_slot();
        drop(slot);
        assert_eq!(*dropped_on.borrow(), Some(std::thread::current().id()));
    }
}
