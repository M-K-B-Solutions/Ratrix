//! Configurable in-app keybindings registry, chord normalization, conflict detection,
//! live recorder state machine, and text-input-safe action dispatch (`v0.5.0` M3 Slice 3A).
//!
//! Designed as a pure, serde-serializable core in `ratrix-ui` so Slice 3B can layer OS
//! global hotkeys on top of the exact same [`KeybindAction`], [`KeyChord`], and
//! [`KeybindingsConfig`] model without changing persisted schemas.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use ratrix_core::RoomItem;
use serde::{Deserialize, Serialize};

/// Logical action groups displayed in `Settings → Keybindings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KeybindGroup {
    VoiceAndCall,
    VideoAndStream,
    Navigation,
}

impl KeybindGroup {
    pub const ALL: [Self; 3] = [Self::VoiceAndCall, Self::VideoAndStream, Self::Navigation];

    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::VoiceAndCall => "VOICE & CALL",
            Self::VideoAndStream => "VIDEO & STREAM",
            Self::Navigation => "NAVIGATION",
        }
    }
}

/// Configurable in-app actions (12 initial bindings for M3 Slice 3A).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeybindAction {
    ToggleMute,
    ToggleDeafen,
    DisconnectCall,
    ToggleScreenshare,
    ResetStreamZoom,
    ToggleStreamFullscreen,
    PushToTalk,
    ToggleMembersPanel,
    QuickSwitcher,
    FocusComposer,
    NextUnreadRoom,
    PrevUnreadRoom,
}

impl KeybindAction {
    pub const ALL: [Self; 12] = [
        Self::ToggleMute,
        Self::ToggleDeafen,
        Self::PushToTalk,
        Self::DisconnectCall,
        Self::ToggleScreenshare,
        Self::ResetStreamZoom,
        Self::ToggleStreamFullscreen,
        Self::QuickSwitcher,
        Self::FocusComposer,
        Self::ToggleMembersPanel,
        Self::NextUnreadRoom,
        Self::PrevUnreadRoom,
    ];

    #[inline]
    pub const fn group(self) -> KeybindGroup {
        match self {
            Self::ToggleMute | Self::ToggleDeafen | Self::PushToTalk | Self::DisconnectCall => {
                KeybindGroup::VoiceAndCall
            }
            Self::ToggleScreenshare | Self::ResetStreamZoom | Self::ToggleStreamFullscreen => {
                KeybindGroup::VideoAndStream
            }
            Self::QuickSwitcher
            | Self::FocusComposer
            | Self::ToggleMembersPanel
            | Self::NextUnreadRoom
            | Self::PrevUnreadRoom => KeybindGroup::Navigation,
        }
    }

    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ToggleMute => "Toggle Mute",
            Self::ToggleDeafen => "Toggle Deafen",
            Self::DisconnectCall => "Disconnect Call",
            Self::ToggleScreenshare => "Toggle Screenshare",
            Self::ResetStreamZoom => "Reset Stream Zoom",
            Self::ToggleStreamFullscreen => "Toggle Stream Fullscreen",
            Self::PushToTalk => "Push-to-Talk",
            Self::ToggleMembersPanel => "Toggle Members Panel",
            Self::QuickSwitcher => "Quick Switcher",
            Self::FocusComposer => "Focus Message Composer",
            Self::NextUnreadRoom => "Next Unread Room",
            Self::PrevUnreadRoom => "Previous Unread Room",
        }
    }

    #[inline]
    pub const fn description(self) -> &'static str {
        match self {
            Self::ToggleMute => "Mute or unmute your microphone during an active call.",
            Self::ToggleDeafen => "Deafen or undeafen call audio output and microphone.",
            Self::DisconnectCall => "Leave the active voice/video call immediately.",
            Self::ToggleScreenshare => {
                "Start or stop entire-screen share directly using Quick-Share defaults."
            }
            Self::ResetStreamZoom => "Reset Call Stage or Popout stream zoom back to 100%.",
            Self::ToggleStreamFullscreen => "Toggle Call Stage or Popout fullscreen mode.",
            Self::PushToTalk => "Synced with Audio Push-to-Talk trigger shortcut.",
            Self::ToggleMembersPanel => "Show or hide the active room's members list.",
            Self::QuickSwitcher => "Open or close the Quick Switcher jump palette.",
            Self::FocusComposer => "Move keyboard focus to the active room's composer.",
            Self::NextUnreadRoom => "Jump to the next room or DM with unread messages.",
            Self::PrevUnreadRoom => "Jump to the previous room or DM with unread messages.",
        }
    }

    /// Actions that are meaningful when dispatched inside a standalone `StreamPopout` window.
    #[inline]
    pub const fn applies_to_stream_popout(self) -> bool {
        matches!(
            self,
            Self::ResetStreamZoom
                | Self::ToggleStreamFullscreen
                | Self::ToggleMute
                | Self::ToggleDeafen
                | Self::DisconnectCall
        )
    }

    /// Actions eligible to be registered as OS-level background global hotkeys (M3 Slice 3B).
    pub const GLOBAL_ELIGIBLE: [Self; 5] = [
        Self::ToggleMute,
        Self::ToggleDeafen,
        Self::DisconnectCall,
        Self::ToggleScreenshare,
        Self::PushToTalk,
    ];

    /// Returns `true` when this action supports background OS-level global hotkeys.
    #[inline]
    pub const fn is_global_eligible(self) -> bool {
        matches!(
            self,
            Self::ToggleMute
                | Self::ToggleDeafen
                | Self::DisconnectCall
                | Self::ToggleScreenshare
                | Self::PushToTalk
        )
    }

    /// Stable OS shortcut identifier used by Wayland `GlobalShortcuts`, X11, and Windows backends.
    #[inline]
    pub const fn global_shortcut_id(self) -> Option<&'static str> {
        match self {
            Self::ToggleMute => Some("ratrix-toggle-mute"),
            Self::ToggleDeafen => Some("ratrix-toggle-deafen"),
            Self::DisconnectCall => Some("ratrix-disconnect-call"),
            Self::ToggleScreenshare => Some("ratrix-toggle-screenshare"),
            Self::PushToTalk => Some("ratrix-ptt"),
            _ => None,
        }
    }

    /// Reverse lookup from OS global shortcut identifier to [`KeybindAction`].
    #[inline]
    pub fn from_global_shortcut_id(id: &str) -> Option<Self> {
        match id {
            "ratrix-toggle-mute" => Some(Self::ToggleMute),
            "ratrix-toggle-deafen" => Some(Self::ToggleDeafen),
            "ratrix-disconnect-call" => Some(Self::DisconnectCall),
            "ratrix-toggle-screenshare" => Some(Self::ToggleScreenshare),
            "ratrix-ptt" => Some(Self::PushToTalk),
            _ => None,
        }
    }

    /// Human-readable description displayed in compositor shortcut portals (e.g. KDE Plasma 6).
    #[inline]
    pub const fn global_shortcut_description(self) -> &'static str {
        match self {
            Self::ToggleMute => "Ratrix: Toggle Microphone Mute",
            Self::ToggleDeafen => "Ratrix: Toggle Call Deafen",
            Self::DisconnectCall => "Ratrix: Disconnect Call",
            Self::ToggleScreenshare => "Ratrix: Toggle Screenshare",
            Self::PushToTalk => "Ratrix Push-to-Talk",
            _ => self.label(),
        }
    }

    /// Returns the actions belonging to `group` in display order.
    pub fn for_group(group: KeybindGroup) -> Vec<Self> {
        Self::ALL
            .into_iter()
            .filter(|a| a.group() == group)
            .collect()
    }
}

/// Platform-neutral, serde-serializable modifier key flags.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct Modifiers {
    #[serde(default)]
    pub control: bool,
    #[serde(default)]
    pub alt: bool,
    #[serde(default)]
    pub shift: bool,
    #[serde(default)]
    pub platform: bool,
}

impl Modifiers {
    pub const NONE: Self = Self {
        control: false,
        alt: false,
        shift: false,
        platform: false,
    };

    pub const CTRL: Self = Self {
        control: true,
        alt: false,
        shift: false,
        platform: false,
    };

    pub const CTRL_SHIFT: Self = Self {
        control: true,
        alt: false,
        shift: true,
        platform: false,
    };

    pub const ALT_SHIFT: Self = Self {
        control: false,
        alt: true,
        shift: true,
        platform: false,
    };

    #[inline]
    pub const fn from_gpui(mods: gpui::Modifiers) -> Self {
        Self {
            control: mods.control,
            alt: mods.alt,
            shift: mods.shift,
            platform: mods.platform,
        }
    }

    #[inline]
    pub fn to_gpui(self) -> gpui::Modifiers {
        gpui::Modifiers {
            control: self.control,
            alt: self.alt,
            shift: self.shift,
            platform: self.platform,
            function: false,
        }
    }

    /// Returns `true` when at least one non-Shift command modifier (`Ctrl`, `Alt`, or `Super`) is held.
    /// Used by the text-input safety guard so single keys and `Shift+<char>` never steal typing.
    #[inline]
    pub const fn has_command_modifier(self) -> bool {
        self.control || self.alt || self.platform
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        !self.control && !self.alt && !self.shift && !self.platform
    }
}

/// Normalizes a raw key name to canonical lowercase form, rejecting empty or modifier-only keys.
pub fn normalize_key_name(raw: &str) -> Option<String> {
    if raw == " " {
        return Some("space".to_owned());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let canonical = match lower.as_str() {
        // Reject bare modifier keys so pressing Ctrl/Shift/Alt alone never commits a chord.
        "control" | "ctrl" | "lcontrol" | "rcontrol" | "control_l" | "control_r" | "shift"
        | "lshift" | "rshift" | "shift_l" | "shift_r" | "alt" | "lalt" | "ralt" | "alt_l"
        | "alt_r" | "option" | "meta" | "super" | "super_l" | "super_r" | "platform" | "cmd"
        | "command" | "win" | "lwin" | "rwin" | "fn" | "function" => return None,
        " " | "spacebar" | "space" => "space",
        "esc" | "escape" => "escape",
        "return" | "enter" => "enter",
        "del" | "delete" => "delete",
        "bs" | "backspace" => "backspace",
        "pgup" | "page_up" | "pageup" => "pageup",
        "pgdn" | "pgdown" | "page_down" | "pagedown" => "pagedown",
        "arrowup" | "up" => "up",
        "arrowdown" | "down" => "down",
        "arrowleft" | "left" => "left",
        "arrowright" | "right" => "right",
        "capslock" | "caps_lock" => "capslock",
        other => other,
    };
    Some(canonical.to_owned())
}

/// A normalized, serde-serializable keyboard shortcut chord.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct KeyChord {
    #[serde(default)]
    pub modifiers: Modifiers,
    pub key: String,
}

impl KeyChord {
    /// Constructs a normalized [`KeyChord`], returning `None` if `key` is empty or modifier-only.
    pub fn new(modifiers: Modifiers, key: impl AsRef<str>) -> Option<Self> {
        let normalized = normalize_key_name(key.as_ref())?;
        Some(Self {
            modifiers,
            key: normalized,
        })
    }

    /// Converts a GPUI [`gpui::Keystroke`] into a normalized [`KeyChord`].
    pub fn from_gpui_keystroke(ks: &gpui::Keystroke) -> Option<Self> {
        Self::new(Modifiers::from_gpui(ks.modifiers), &ks.key)
    }

    /// Returns a normalized copy of `self`, or `None` if `self.key` is invalid.
    pub fn normalized(&self) -> Option<Self> {
        Self::new(self.modifiers, &self.key)
    }

    /// Returns `true` when `ks` matches this chord's modifiers and normalized key.
    pub fn matches_keystroke(&self, ks: &gpui::Keystroke) -> bool {
        let Some(self_key) = normalize_key_name(&self.key) else {
            return false;
        };
        let Some(ks_key) = normalize_key_name(&ks.key) else {
            return false;
        };
        self.modifiers == Modifiers::from_gpui(ks.modifiers) && self_key == ks_key
    }

    /// Returns `true` when the chord includes `Ctrl`, `Alt`, or `Super/Platform`.
    #[inline]
    pub const fn has_command_modifier(&self) -> bool {
        self.modifiers.has_command_modifier()
    }

    /// Human-readable display label (e.g. `"Ctrl+Shift+M"`, `"Ctrl+K"`, `"F11"`, `"Alt+Shift+Down"`).
    pub fn display_label(&self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(5);
        if self.modifiers.control {
            parts.push("Ctrl".to_owned());
        }
        if self.modifiers.alt {
            parts.push("Alt".to_owned());
        }
        if self.modifiers.shift {
            parts.push("Shift".to_owned());
        }
        if self.modifiers.platform {
            parts.push("Super".to_owned());
        }
        parts.push(format_key_display(&self.key));
        parts.join("+")
    }

    /// Uppercase bracketed monochrome badge label (e.g. `"[CTRL+K]"`).
    pub fn badge_label(&self) -> String {
        format!("[{}]", self.display_label().to_ascii_uppercase())
    }

    /// Parses a trigger string such as `"Control+Alt+v"`, `"Ctrl+Shift+M"`, or `"F13"`.
    pub fn parse_trigger_string(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let mut mods = Modifiers::NONE;
        let mut key_part: Option<&str> = None;
        let tokens: Vec<&str> = trimmed.split('+').map(str::trim).collect();
        for (idx, token) in tokens.iter().enumerate() {
            if token.is_empty() {
                continue;
            }
            let is_last = idx + 1 == tokens.len();
            if !is_last {
                match token.to_ascii_lowercase().as_str() {
                    "ctrl" | "control" => mods.control = true,
                    "alt" | "option" => mods.alt = true,
                    "shift" => mods.shift = true,
                    "super" | "meta" | "win" | "cmd" | "command" | "platform" => {
                        mods.platform = true;
                    }
                    _ => return None,
                }
            } else {
                key_part = Some(*token);
            }
        }
        Self::new(mods, key_part?)
    }

    /// Formats the chord in the trigger syntax used by `ptt_preferred_trigger`
    /// (e.g. `"Control+Alt+v"`, `"F13"`).
    pub fn to_ptt_trigger_string(&self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(5);
        if self.modifiers.control {
            parts.push("Control".to_owned());
        }
        if self.modifiers.alt {
            parts.push("Alt".to_owned());
        }
        if self.modifiers.shift {
            parts.push("Shift".to_owned());
        }
        if self.modifiers.platform {
            parts.push("Super".to_owned());
        }
        let key_tok = if is_function_key(&self.key) {
            self.key.to_ascii_uppercase()
        } else if self.key == "capslock" {
            "CapsLock".to_owned()
        } else {
            self.key.clone()
        };
        parts.push(key_tok);
        parts.join("+")
    }
}

fn is_function_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.len() < 2 || bytes.len() > 3 || !matches!(bytes[0], b'f' | b'F') {
        return false;
    }
    key[1..].parse::<u8>().is_ok_and(|n| (1..=24).contains(&n))
}

fn format_key_display(key: &str) -> String {
    let lower = key.trim().to_ascii_lowercase();
    if is_function_key(&lower) {
        return lower.to_ascii_uppercase();
    }
    match lower.as_str() {
        "space" => "Space".to_owned(),
        "escape" => "Esc".to_owned(),
        "enter" => "Enter".to_owned(),
        "tab" => "Tab".to_owned(),
        "backspace" => "Backspace".to_owned(),
        "delete" => "Delete".to_owned(),
        "home" => "Home".to_owned(),
        "end" => "End".to_owned(),
        "pageup" => "PageUp".to_owned(),
        "pagedown" => "PageDown".to_owned(),
        "up" => "Up".to_owned(),
        "down" => "Down".to_owned(),
        "left" => "Left".to_owned(),
        "right" => "Right".to_owned(),
        "capslock" => "CapsLock".to_owned(),
        other if other.len() == 1 && other.as_bytes()[0].is_ascii_alphabetic() => {
            other.to_ascii_uppercase()
        }
        other => other.to_owned(),
    }
}

/// Persisted in-app keybindings map (`action -> Option<KeyChord>`).
///
/// Storing `Option<KeyChord>` distinguishes between:
/// - **Key absent** in an older `rtc_prefs.json`: newly added action merges its default via
///   [`KeybindingsConfig::merge_missing_defaults`].
/// - **Key present with `null`**: user explicitly cleared/unbound the action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeybindingsConfig {
    #[serde(default)]
    pub bindings: BTreeMap<KeybindAction, Option<KeyChord>>,
    /// Global-eligible actions opted into background OS-level global hotkeys (`v0.5.0` M3 Slice 3B).
    /// Defaults to empty (OFF) so upgrades never unexpectedly grab desktop keys until the user opts in.
    #[serde(default)]
    pub global_enabled: BTreeSet<KeybindAction>,
}

impl Default for KeybindingsConfig {
    fn default() -> Self {
        let mut bindings = BTreeMap::new();
        for action in KeybindAction::ALL {
            bindings.insert(action, Self::default_chord(action));
        }
        Self {
            bindings,
            global_enabled: BTreeSet::new(),
        }
    }
}

impl KeybindingsConfig {
    /// Non-conflicting default chord for each [`KeybindAction`].
    /// Destructive actions (`DisconnectCall`) default to unbound so accidental keypresses never drop calls.
    pub fn default_chord(action: KeybindAction) -> Option<KeyChord> {
        match action {
            KeybindAction::ToggleMute => KeyChord::new(Modifiers::CTRL_SHIFT, "m"),
            KeybindAction::ToggleDeafen => KeyChord::new(Modifiers::CTRL_SHIFT, "d"),
            KeybindAction::DisconnectCall => None,
            KeybindAction::ToggleScreenshare => KeyChord::new(Modifiers::CTRL_SHIFT, "s"),
            KeybindAction::ResetStreamZoom => KeyChord::new(Modifiers::CTRL, "0"),
            KeybindAction::ToggleStreamFullscreen => KeyChord::new(Modifiers::NONE, "f11"),
            KeybindAction::PushToTalk => None,
            KeybindAction::ToggleMembersPanel => KeyChord::new(Modifiers::CTRL_SHIFT, "u"),
            KeybindAction::QuickSwitcher => KeyChord::new(Modifiers::CTRL, "k"),
            KeybindAction::FocusComposer => KeyChord::new(Modifiers::CTRL, "l"),
            KeybindAction::NextUnreadRoom => KeyChord::new(Modifiers::ALT_SHIFT, "down"),
            KeybindAction::PrevUnreadRoom => KeyChord::new(Modifiers::ALT_SHIFT, "up"),
        }
    }

    /// Returns the bound chord for `action`, if any.
    #[inline]
    pub fn get(&self, action: KeybindAction) -> Option<&KeyChord> {
        self.bindings.get(&action).and_then(Option::as_ref)
    }

    /// Returns the badge label for `action` (`"[CTRL+K]"` or `"[UNBOUND]"`).
    pub fn badge_for(&self, action: KeybindAction) -> String {
        self.get(action)
            .map(KeyChord::badge_label)
            .unwrap_or_else(|| "[UNBOUND]".to_owned())
    }

    /// Checks whether `chord` is already assigned to a *different* action.
    pub fn find_conflict(&self, action: KeybindAction, chord: &KeyChord) -> Option<KeybindAction> {
        let normalized = chord.normalized()?;
        for (&other_action, bound) in &self.bindings {
            if other_action == action {
                continue;
            }
            if bound.as_ref().and_then(KeyChord::normalized).as_ref() == Some(&normalized) {
                return Some(other_action);
            }
        }
        None
    }

    /// Assigns `chord` to `action` only if no other action already owns `chord`.
    pub fn set_binding(
        &mut self,
        action: KeybindAction,
        chord: KeyChord,
    ) -> Result<(), KeybindAction> {
        let Some(clean) = chord.normalized() else {
            return Ok(());
        };
        if let Some(conflict) = self.find_conflict(action, &clean) {
            return Err(conflict);
        }
        self.bindings.insert(action, Some(clean));
        Ok(())
    }

    /// Assigns `chord` to `action`, clearing any conflicting action and returning it if displaced.
    pub fn assign_replacing_conflict(
        &mut self,
        action: KeybindAction,
        chord: KeyChord,
    ) -> Option<KeybindAction> {
        let clean = chord.normalized()?;
        let displaced = self.find_conflict(action, &clean);
        if let Some(other) = displaced {
            self.bindings.insert(other, None);
        }
        self.bindings.insert(action, Some(clean));
        displaced
    }

    /// Unbinds a single action. Returns `true` if the action previously had a binding.
    pub fn clear_binding(&mut self, action: KeybindAction) -> bool {
        let had = self.get(action).is_some();
        self.bindings.insert(action, None);
        had
    }

    /// Restores every action to its built-in default chord and resets opt-in global scopes to OFF.
    pub fn reset_defaults(&mut self) {
        *self = Self::default();
    }

    /// Returns `true` when `action` is global-eligible and opted into OS-level global hotkeys.
    #[inline]
    pub fn is_global_enabled(&self, action: KeybindAction) -> bool {
        action.is_global_eligible() && self.global_enabled.contains(&action)
    }

    /// Sets the per-action global hotkey opt-in flag. Non-global-eligible actions are ignored.
    /// Returns `true` if the stored state changed.
    pub fn set_global_enabled(&mut self, action: KeybindAction, enabled: bool) -> bool {
        if !action.is_global_eligible() {
            return false;
        }
        if enabled {
            self.global_enabled.insert(action)
        } else {
            self.global_enabled.remove(&action)
        }
    }

    /// Flips the per-action global hotkey opt-in flag for a global-eligible action.
    /// Returns `Some(new_state)` if eligible, or `None` if ineligible.
    pub fn toggle_global_enabled(&mut self, action: KeybindAction) -> Option<bool> {
        if !action.is_global_eligible() {
            return None;
        }
        let next = !self.global_enabled.contains(&action);
        self.set_global_enabled(action, next);
        Some(next)
    }

    /// Returns `true` when at least one global-eligible action is opted into global hotkeys.
    #[inline]
    pub fn has_any_global_enabled(&self) -> bool {
        self.global_enabled
            .iter()
            .any(|action| action.is_global_eligible())
    }

    /// Normalizes loaded chords, drops any accidental duplicates (keeping the earlier action in
    /// `KeybindAction::ALL` order), and fills any missing actions from defaults without overriding
    /// explicitly unbound (`None`) entries or introducing conflicts.
    pub fn merge_missing_defaults(&mut self) {
        self.global_enabled
            .retain(|action| action.is_global_eligible());
        let mut seen: Vec<KeyChord> = Vec::new();
        for action in KeybindAction::ALL {
            if let Some(slot) = self.bindings.get_mut(&action) {
                let cleaned = slot.as_ref().and_then(KeyChord::normalized);
                match cleaned {
                    Some(ch) if !seen.contains(&ch) => {
                        seen.push(ch.clone());
                        *slot = Some(ch);
                    }
                    _ => {
                        *slot = None;
                    }
                }
            }
        }
        for action in KeybindAction::ALL {
            self.bindings.entry(action).or_insert_with(|| {
                let candidate = Self::default_chord(action).filter(|ch| !seen.contains(ch));
                if let Some(ref ch) = candidate {
                    seen.push(ch.clone());
                }
                candidate
            });
        }
    }

    /// Syncs `KeybindAction::PushToTalk` from an Audio PTT trigger string (`ptt_preferred_trigger`).
    /// Returns `true` if the stored binding changed.
    pub fn sync_ptt_trigger(&mut self, trigger: Option<&str>) -> bool {
        let parsed = trigger.and_then(KeyChord::parse_trigger_string);
        let next = match parsed {
            Some(ch) if self.find_conflict(KeybindAction::PushToTalk, &ch).is_none() => Some(ch),
            _ => None,
        };
        let prev = self
            .bindings
            .get(&KeybindAction::PushToTalk)
            .cloned()
            .flatten();
        if prev == next {
            return false;
        }
        self.bindings.insert(KeybindAction::PushToTalk, next);
        true
    }

    /// Matches a GPUI [`gpui::Keystroke`] against configured bindings in deterministic action order.
    pub fn match_keystroke(&self, ks: &gpui::Keystroke) -> Option<KeybindAction> {
        for action in KeybindAction::ALL {
            if let Some(chord) = self.get(action) {
                if chord.matches_keystroke(ks) {
                    return Some(action);
                }
            }
        }
        None
    }
}

/// Conflict details surfaced inline in `Settings → Keybindings` when a recorded chord collides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeybindConflict {
    pub target: KeybindAction,
    pub existing: KeybindAction,
    pub chord: KeyChord,
}

/// Outcome of feeding a keystroke into [`KeybindRecorderState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeybindRecordOutcome {
    NotRecording,
    Cancelled,
    IgnoredModifierOnly,
    Bound {
        action: KeybindAction,
        chord: KeyChord,
    },
    Conflict(KeybindConflict),
}

/// Passive, zero-timer live key-capture recorder state for `Settings → Keybindings`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct KeybindRecorderState {
    pub recording_action: Option<KeybindAction>,
    pub pending_conflict: Option<KeybindConflict>,
    pub status_notice: Option<String>,
}

impl KeybindRecorderState {
    #[inline]
    pub const fn is_recording(&self) -> bool {
        self.recording_action.is_some()
    }

    pub fn start_recording(&mut self, action: KeybindAction) {
        self.recording_action = Some(action);
        self.pending_conflict = None;
        self.status_notice = None;
    }

    /// Cancels active recording and clears any inline conflict prompt.
    /// Returns `true` if any active recorder state was cleared.
    pub fn cancel(&mut self) -> bool {
        let changed = self.recording_action.is_some() || self.pending_conflict.is_some();
        self.recording_action = None;
        self.pending_conflict = None;
        changed
    }

    pub fn clear_all(&mut self) {
        self.recording_action = None;
        self.pending_conflict = None;
        self.status_notice = None;
    }

    /// Processes a captured keystroke while recording.
    /// - `Esc` cancels capture without closing Settings.
    /// - Bare modifier keys are ignored while waiting for the primary key.
    /// - Duplicate chords surface an inline conflict rather than silently overwriting.
    pub fn handle_keystroke(
        &mut self,
        config: &mut KeybindingsConfig,
        ks: &gpui::Keystroke,
    ) -> KeybindRecordOutcome {
        let Some(action) = self.recording_action else {
            return KeybindRecordOutcome::NotRecording;
        };

        if normalize_key_name(&ks.key).as_deref() == Some("escape")
            && Modifiers::from_gpui(ks.modifiers).is_empty()
        {
            self.recording_action = None;
            self.pending_conflict = None;
            return KeybindRecordOutcome::Cancelled;
        }

        let Some(chord) = KeyChord::from_gpui_keystroke(ks) else {
            return KeybindRecordOutcome::IgnoredModifierOnly;
        };

        self.recording_action = None;
        match config.set_binding(action, chord.clone()) {
            Ok(()) => {
                self.pending_conflict = None;
                self.status_notice = Some(format!(
                    "Bound {} to {}",
                    action.label(),
                    chord.display_label()
                ));
                KeybindRecordOutcome::Bound { action, chord }
            }
            Err(existing) => {
                let conflict = KeybindConflict {
                    target: action,
                    existing,
                    chord,
                };
                self.pending_conflict = Some(conflict.clone());
                self.status_notice = None;
                KeybindRecordOutcome::Conflict(conflict)
            }
        }
    }

    /// Confirms reassigning the conflicting chord to `target` (clearing `existing`).
    pub fn confirm_reassign(
        &mut self,
        config: &mut KeybindingsConfig,
    ) -> Option<(KeybindAction, KeybindAction, KeyChord)> {
        let conflict = self.pending_conflict.take()?;
        let _ = config.assign_replacing_conflict(conflict.target, conflict.chord.clone());
        self.status_notice = Some(format!(
            "Reassigned {} to {} (cleared {})",
            conflict.chord.display_label(),
            conflict.target.label(),
            conflict.existing.label()
        ));
        Some((conflict.target, conflict.existing, conflict.chord))
    }
}

/// Pure UI context evaluated before dispatching any configurable in-app keybinding.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct KeyDispatchContext {
    pub text_input_focused: bool,
    pub recorder_active: bool,
    pub modal_open: bool,
    pub quick_switcher_open: bool,
    pub logged_in: bool,
    pub in_call: bool,
    pub in_popout: bool,
}

/// Resolves whether a GPUI [`gpui::Keystroke`] should dispatch a configured [`KeybindAction`].
///
/// Enforces:
/// 1. Active keybind recorder suppresses all normal action dispatch.
/// 2. Unauthenticated login screen suppresses workspace/call bindings.
/// 3. `StreamPopout` only dispatches stream-applicable actions.
/// 4. **Text-input safety guard:** single-key / non-modifier chords (no `Ctrl`/`Alt`/`Super`)
///    never steal keystrokes when any text input is focused.
/// 5. Modal priority: while a modal is open, navigation/stream actions are suppressed except
///    `QuickSwitcher` (to close itself) and active-call `ToggleMute`/`ToggleDeafen`.
pub fn resolve_keybind_dispatch(
    config: &KeybindingsConfig,
    ks: &gpui::Keystroke,
    ctx: KeyDispatchContext,
) -> Option<KeybindAction> {
    if ctx.recorder_active || !ctx.logged_in {
        return None;
    }
    let action = config.match_keystroke(ks)?;
    let chord = config.get(action)?;

    if ctx.in_popout && !action.applies_to_stream_popout() {
        return None;
    }

    if ctx.text_input_focused && !chord.has_command_modifier() {
        return None;
    }

    if ctx.modal_open {
        let allowed_in_modal = (action == KeybindAction::QuickSwitcher && ctx.quick_switcher_open)
            || (ctx.in_call
                && matches!(
                    action,
                    KeybindAction::ToggleMute | KeybindAction::ToggleDeafen
                ));
        if !allowed_in_modal {
            return None;
        }
    }

    Some(action)
}

/// Live status of the OS background global hotkeys backend (`v0.5.0` M3 Slice 3B).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GlobalHotkeysStatus {
    /// No global hotkeys (and no active Push-to-Talk) are enabled; zero OS listeners spawned.
    #[default]
    Inactive,
    /// Active via direct OS hotkey registration (Linux X11 `XGrabKey` or Windows `RegisterHotKey`).
    Active {
        backend: String,
        registered_count: usize,
    },
    /// Active via Wayland `org.freedesktop.portal.GlobalShortcuts` (compositor-managed).
    PortalConfigured {
        registered_count: usize,
        can_configure_in_portal: bool,
        bound_triggers: BTreeMap<KeybindAction, String>,
    },
    /// Current OS session / compositor does not expose global hotkey support.
    Unsupported { reason: String },
    /// One or more configured global chords could not be registered (e.g. X11 `BadAccess` or
    /// Win32 `RegisterHotKey` conflict because another application already owns the shortcut).
    Conflict {
        actions: Vec<KeybindAction>,
        #[serde(default)]
        backend: String,
        #[serde(default)]
        registered_count: usize,
        #[serde(default)]
        detail: Option<String>,
    },
}

/// Visual tone for the monochrome `Settings → Keybindings` global hotkey status row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalHotkeysStatusTone {
    Neutral,
    Ok,
    Warn,
}

/// Pure UI projection of [`GlobalHotkeysStatus`] rendered in `Settings → Keybindings`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalHotkeysStatusView {
    pub badge: String,
    pub summary: String,
    pub tone: GlobalHotkeysStatusTone,
    pub show_configure_portal_button: bool,
}

impl GlobalHotkeysStatus {
    /// Returns `true` when `action` failed to register due to a desktop shortcut conflict.
    pub fn is_action_conflicted(&self, action: KeybindAction) -> bool {
        match self {
            Self::Conflict { actions, .. } => actions.contains(&action),
            _ => false,
        }
    }

    /// Returns the compositor-reported trigger label when running under Wayland GlobalShortcuts.
    pub fn portal_trigger_for(&self, action: KeybindAction) -> Option<&str> {
        match self {
            Self::PortalConfigured { bound_triggers, .. } => {
                bound_triggers.get(&action).map(String::as_str)
            }
            _ => None,
        }
    }

    /// Returns `true` when an active non-portal OS grab (`XGrabKey` / `RegisterHotKey`) currently
    /// owns `action`'s chord so focused GPUI keydown can suppress duplicate local dispatch.
    pub fn owns_action_via_os_grab(
        &self,
        config: &KeybindingsConfig,
        action: KeybindAction,
    ) -> bool {
        if !config.is_global_enabled(action) || config.get(action).is_none() {
            return false;
        }
        match self {
            Self::Active {
                registered_count, ..
            } => *registered_count > 0,
            Self::Conflict {
                actions,
                registered_count,
                ..
            } => *registered_count > 0 && !actions.contains(&action),
            Self::Inactive | Self::PortalConfigured { .. } | Self::Unsupported { .. } => false,
        }
    }

    /// Projects this status into crisp monochrome copy and button visibility for `Settings → Keybindings`.
    pub fn project(&self) -> GlobalHotkeysStatusView {
        match self {
            Self::Inactive => GlobalHotkeysStatusView {
                badge: "[GLOBAL: OFF]".to_owned(),
                summary: "Global hotkeys are inactive (zero background listeners). Toggle [GLOBAL] on call actions below to use shortcuts while unfocused or minimized to tray.".to_owned(),
                tone: GlobalHotkeysStatusTone::Neutral,
                show_configure_portal_button: false,
            },
            Self::Active {
                backend,
                registered_count,
            } => {
                let noun = if *registered_count == 1 {
                    "shortcut"
                } else {
                    "shortcuts"
                };
                GlobalHotkeysStatusView {
                    badge: "[GLOBAL: ACTIVE]".to_owned(),
                    summary: format!(
                        "Active via {backend} ({registered_count} {noun}). Enabled call shortcuts work unfocused and while minimized to tray."
                    ),
                    tone: GlobalHotkeysStatusTone::Ok,
                    show_configure_portal_button: false,
                }
            }
            Self::PortalConfigured {
                registered_count,
                can_configure_in_portal,
                ..
            } => {
                let noun = if *registered_count == 1 {
                    "shortcut"
                } else {
                    "shortcuts"
                };
                let hint = if *can_configure_in_portal {
                    " Use [CONFIGURE IN SYSTEM PORTAL] to customize triggers in your compositor."
                } else {
                    " Triggers are managed by your Wayland compositor portal."
                };
                GlobalHotkeysStatusView {
                    badge: "[GLOBAL: PORTAL]".to_owned(),
                    summary: format!(
                        "Wayland GlobalShortcuts portal active ({registered_count} {noun}).{hint}"
                    ),
                    tone: GlobalHotkeysStatusTone::Ok,
                    show_configure_portal_button: *can_configure_in_portal,
                }
            }
            Self::Unsupported { reason } => GlobalHotkeysStatusView {
                badge: "[GLOBAL: UNSUPPORTED]".to_owned(),
                summary: reason.clone(),
                tone: GlobalHotkeysStatusTone::Warn,
                show_configure_portal_button: false,
            },
            Self::Conflict {
                actions,
                backend,
                registered_count,
                detail,
            } => {
                let names = if actions.is_empty() {
                    "one or more shortcuts".to_owned()
                } else {
                    actions
                        .iter()
                        .map(|a| a.label())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let backend_suffix = if backend.trim().is_empty() {
                    String::new()
                } else {
                    format!(" ({backend})")
                };
                let extra = detail
                    .as_deref()
                    .filter(|d| !d.trim().is_empty())
                    .map(|d| format!(" {d}"))
                    .unwrap_or_default();
                let active_note = if *registered_count > 0 {
                    format!(" {registered_count} other global shortcut(s) remain active.")
                } else {
                    String::new()
                };
                GlobalHotkeysStatusView {
                    badge: "[GLOBAL: CONFLICT]".to_owned(),
                    summary: format!(
                        "Global shortcut conflict{backend_suffix}: {names} already claimed by another application.{active_note}{extra}"
                    ),
                    tone: GlobalHotkeysStatusTone::Warn,
                    show_configure_portal_button: false,
                }
            }
        }
    }
}

/// Origin of a keybinding activation for cross-source focus deduplication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyTriggerSource {
    InApp,
    Global,
}

/// Deduplication window preventing focused double-firing between OS global hotkeys and GPUI keydown.
pub const GLOBAL_HOTKEY_DEDUP_WINDOW: Duration = Duration::from_millis(150);

/// Per-action cross-source deduplicator ensuring a single keypress when Ratrix is focused never
/// toggles Mute, Deafen, Disconnect, or Screenshare twice (even when Wayland/X11/Win32 delivers
/// both the OS global hotkey signal and GPUI's in-app keydown within 150 ms).
#[derive(Debug, Clone)]
pub struct GlobalHotkeyDeduplicator {
    window: Duration,
    last_trigger: BTreeMap<KeybindAction, (HotkeyTriggerSource, Instant)>,
}

impl Default for GlobalHotkeyDeduplicator {
    fn default() -> Self {
        Self::new(GLOBAL_HOTKEY_DEDUP_WINDOW)
    }
}

impl GlobalHotkeyDeduplicator {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            last_trigger: BTreeMap::new(),
        }
    }

    /// Returns `true` if `action` from `source` should be executed, or `false` if the opposite
    /// source already triggered the exact same `action` within `self.window`.
    pub fn should_accept_at(
        &mut self,
        action: KeybindAction,
        source: HotkeyTriggerSource,
        now: Instant,
    ) -> bool {
        if let Some(&(prev_source, prev_at)) = self.last_trigger.get(&action) {
            if prev_source != source && now.saturating_duration_since(prev_at) <= self.window {
                return false;
            }
        }
        self.last_trigger.insert(action, (source, now));
        true
    }

    #[inline]
    pub fn should_accept(&mut self, action: KeybindAction, source: HotkeyTriggerSource) -> bool {
        self.should_accept_at(action, source, Instant::now())
    }

    /// Records a trigger from `source` without suppressing (e.g. when syncing remote Global events).
    pub fn record_at(&mut self, action: KeybindAction, source: HotkeyTriggerSource, now: Instant) {
        self.last_trigger.insert(action, (source, now));
    }

    #[inline]
    pub fn record(&mut self, action: KeybindAction, source: HotkeyTriggerSource) {
        self.record_at(action, source, Instant::now());
    }

    pub fn clear(&mut self) {
        self.last_trigger.clear();
    }
}

/// Computes the next or previous joined room/DM with `unread_count > 0`, wrapping cleanly.
/// Returns `None` when no unread rooms exist (or when the only unread room is already active).
pub fn resolve_next_unread_room_id(
    rooms: &[RoomItem],
    active_room_id: &str,
    forward: bool,
) -> Option<String> {
    let unread: Vec<&str> = rooms
        .iter()
        .filter(|r| !r.is_invited && r.unread_count > 0)
        .map(|r| r.id.as_str())
        .collect();
    if unread.is_empty() {
        return None;
    }
    if let Some(pos) = unread.iter().position(|id| *id == active_room_id) {
        if unread.len() == 1 {
            return None;
        }
        let next_idx = if forward {
            (pos + 1) % unread.len()
        } else {
            (pos + unread.len() - 1) % unread.len()
        };
        Some(unread[next_idx].to_owned())
    } else if forward {
        Some(unread[0].to_owned())
    } else {
        Some(unread[unread.len() - 1].to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratrix_core::{RoomKind, SYNTHETIC_DM_SPACE_ID};

    fn make_keystroke(
        key: &str,
        control: bool,
        alt: bool,
        shift: bool,
        platform: bool,
    ) -> gpui::Keystroke {
        gpui::Keystroke {
            modifiers: gpui::Modifiers {
                control,
                alt,
                shift,
                platform,
                function: false,
            },
            key: key.to_owned(),
            key_char: None,
        }
    }

    fn make_room(id: &str, unread_count: u32, is_invited: bool) -> RoomItem {
        RoomItem {
            id: id.to_owned(),
            space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
            name: id.to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_direct: false,
            dm_peer_mxid: None,
            is_encrypted: false,
            is_invited,
            unread_count,
            active_participants: 0,
            last_activity_ts: None,
        }
    }

    #[test]
    fn key_chord_normalization_matching_and_display_formatting() {
        let chord = KeyChord::new(Modifiers::CTRL_SHIFT, "  M  ").expect("valid chord");
        assert_eq!(chord.key, "m");
        assert_eq!(chord.display_label(), "Ctrl+Shift+M");
        assert_eq!(chord.badge_label(), "[CTRL+SHIFT+M]");
        assert!(chord.matches_keystroke(&make_keystroke("m", true, false, true, false)));
        assert!(chord.matches_keystroke(&make_keystroke("M", true, false, true, false)));
        assert!(!chord.matches_keystroke(&make_keystroke("m", true, false, false, false)));
        assert!(!chord.matches_keystroke(&make_keystroke("m", false, false, true, false)));

        let space = KeyChord::new(Modifiers::NONE, "SpaceBar").expect("space alias");
        assert_eq!(space.key, "space");
        assert_eq!(space.display_label(), "Space");
        assert!(space.matches_keystroke(&make_keystroke(" ", false, false, false, false)));

        let down = KeyChord::new(Modifiers::ALT_SHIFT, "ArrowDown").expect("arrow alias");
        assert_eq!(down.key, "down");
        assert_eq!(down.display_label(), "Alt+Shift+Down");

        let f11 = KeyChord::new(Modifiers::NONE, "F11").expect("f11");
        assert_eq!(f11.key, "f11");
        assert_eq!(f11.display_label(), "F11");
        assert_eq!(f11.to_ptt_trigger_string(), "F11");

        // Bare modifiers and empty keys are rejected.
        assert!(KeyChord::new(Modifiers::CTRL, "Control").is_none());
        assert!(KeyChord::new(Modifiers::NONE, "shift").is_none());
        assert!(KeyChord::new(Modifiers::NONE, "   ").is_none());

        // PTT trigger string round-trip.
        let ptt = KeyChord::parse_trigger_string("Control+Alt+v").expect("parse ptt");
        assert_eq!(ptt.display_label(), "Ctrl+Alt+V");
        assert_eq!(ptt.to_ptt_trigger_string(), "Control+Alt+v");
    }

    #[test]
    fn defaults_have_zero_conflicts_and_destructive_disconnect_is_unbound() {
        let cfg = KeybindingsConfig::default();
        assert_eq!(
            cfg.get(KeybindAction::QuickSwitcher),
            KeyChord::new(Modifiers::CTRL, "k").as_ref()
        );
        assert_eq!(cfg.get(KeybindAction::DisconnectCall), None);
        assert_eq!(cfg.get(KeybindAction::PushToTalk), None);

        for action in KeybindAction::ALL {
            if let Some(chord) = cfg.get(action) {
                assert_eq!(
                    cfg.find_conflict(action, chord),
                    None,
                    "default conflict on {action:?}"
                );
            }
        }
    }

    #[test]
    fn conflict_detection_single_clear_and_reset_defaults() {
        let mut cfg = KeybindingsConfig::default();
        let ctrl_k = KeyChord::new(Modifiers::CTRL, "k").unwrap();

        // Trying to bind ToggleMute to QuickSwitcher's Ctrl+K detects conflict without mutating.
        assert_eq!(
            cfg.find_conflict(KeybindAction::ToggleMute, &ctrl_k),
            Some(KeybindAction::QuickSwitcher)
        );
        assert_eq!(
            cfg.set_binding(KeybindAction::ToggleMute, ctrl_k.clone()),
            Err(KeybindAction::QuickSwitcher)
        );
        assert_eq!(cfg.get(KeybindAction::QuickSwitcher), Some(&ctrl_k));

        // Explicit reassign clears the displaced action and binds the target.
        let displaced = cfg.assign_replacing_conflict(KeybindAction::ToggleMute, ctrl_k.clone());
        assert_eq!(displaced, Some(KeybindAction::QuickSwitcher));
        assert_eq!(cfg.get(KeybindAction::ToggleMute), Some(&ctrl_k));
        assert_eq!(cfg.get(KeybindAction::QuickSwitcher), None);

        // Single-action clear unbinds only that action.
        assert!(cfg.clear_binding(KeybindAction::ToggleMute));
        assert_eq!(cfg.get(KeybindAction::ToggleMute), None);
        assert!(!cfg.clear_binding(KeybindAction::ToggleMute));

        // Reset defaults restores everything cleanly.
        cfg.reset_defaults();
        assert_eq!(cfg, KeybindingsConfig::default());
    }

    #[test]
    fn merge_missing_defaults_preserves_explicit_unbinds_and_fills_new_actions() {
        let mut partial = KeybindingsConfig {
            bindings: BTreeMap::from([
                // User explicitly unbound QuickSwitcher
                (KeybindAction::QuickSwitcher, None),
                // User customized ToggleMute to Ctrl+0 (which is ResetStreamZoom's default)
                (
                    KeybindAction::ToggleMute,
                    Some(KeyChord::new(Modifiers::CTRL, "0").unwrap()),
                ),
            ]),
            global_enabled: BTreeSet::new(),
        };
        partial.merge_missing_defaults();

        // Explicit None preserved.
        assert_eq!(partial.get(KeybindAction::QuickSwitcher), None);
        // Custom ToggleMute preserved.
        assert_eq!(
            partial.get(KeybindAction::ToggleMute),
            KeyChord::new(Modifiers::CTRL, "0").as_ref()
        );
        // ResetStreamZoom default collided with custom ToggleMute, so it stays unbound instead of duplicating.
        assert_eq!(partial.get(KeybindAction::ResetStreamZoom), None);
        // Other missing actions receive their defaults.
        assert_eq!(
            partial.get(KeybindAction::ToggleDeafen),
            KeyChord::new(Modifiers::CTRL_SHIFT, "d").as_ref()
        );
        assert_eq!(
            partial.get(KeybindAction::FocusComposer),
            KeyChord::new(Modifiers::CTRL, "l").as_ref()
        );
    }

    #[test]
    fn text_input_guard_and_recorder_suppression_behave_safely() {
        let mut cfg = KeybindingsConfig::default();
        // Bind ToggleMute to bare 'm' (non-modifier single key) for testing suppression.
        cfg.set_binding(
            KeybindAction::ToggleMute,
            KeyChord::new(Modifiers::NONE, "m").unwrap(),
        )
        .unwrap();

        let bare_m = make_keystroke("m", false, false, false, false);
        let ctrl_k = make_keystroke("k", true, false, false, false);
        let f11 = make_keystroke("f11", false, false, false, false);

        // Outside text inputs, bare 'm', F11, and Ctrl+K all dispatch.
        let normal = KeyDispatchContext {
            logged_in: true,
            in_call: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_keybind_dispatch(&cfg, &bare_m, normal),
            Some(KeybindAction::ToggleMute)
        );
        assert_eq!(
            resolve_keybind_dispatch(&cfg, &f11, normal),
            Some(KeybindAction::ToggleStreamFullscreen)
        );
        assert_eq!(
            resolve_keybind_dispatch(&cfg, &ctrl_k, normal),
            Some(KeybindAction::QuickSwitcher)
        );

        // Inside a focused text input, single-key / non-modifier chords are suppressed,
        // while command-modifier chords like Ctrl+K still work.
        let typing = KeyDispatchContext {
            text_input_focused: true,
            logged_in: true,
            in_call: true,
            ..Default::default()
        };
        assert_eq!(resolve_keybind_dispatch(&cfg, &bare_m, typing), None);
        assert_eq!(resolve_keybind_dispatch(&cfg, &f11, typing), None);
        assert_eq!(
            resolve_keybind_dispatch(&cfg, &ctrl_k, typing),
            Some(KeybindAction::QuickSwitcher)
        );

        // While recorder is active, ALL dispatch is suppressed.
        let recording = KeyDispatchContext {
            recorder_active: true,
            logged_in: true,
            in_call: true,
            ..Default::default()
        };
        assert_eq!(resolve_keybind_dispatch(&cfg, &ctrl_k, recording), None);
        assert_eq!(resolve_keybind_dispatch(&cfg, &bare_m, recording), None);

        // StreamPopout only allows stream-applicable actions.
        let popout = KeyDispatchContext {
            logged_in: true,
            in_call: true,
            in_popout: true,
            ..Default::default()
        };
        assert_eq!(resolve_keybind_dispatch(&cfg, &ctrl_k, popout), None);
        assert_eq!(
            resolve_keybind_dispatch(&cfg, &f11, popout),
            Some(KeybindAction::ToggleStreamFullscreen)
        );
        assert_eq!(
            resolve_keybind_dispatch(
                &cfg,
                &make_keystroke("0", true, false, false, false),
                popout
            ),
            Some(KeybindAction::ResetStreamZoom)
        );
    }

    #[test]
    fn recorder_cancels_on_escape_and_surfaces_conflicts_before_reassign() {
        let mut cfg = KeybindingsConfig::default();
        let mut rec = KeybindRecorderState::default();

        rec.start_recording(KeybindAction::DisconnectCall);
        assert!(rec.is_recording());

        // Bare modifier ignored, stays recording.
        assert_eq!(
            rec.handle_keystroke(
                &mut cfg,
                &make_keystroke("Control", true, false, false, false)
            ),
            KeybindRecordOutcome::IgnoredModifierOnly
        );
        assert!(rec.is_recording());

        // Esc cancels without mutating.
        assert_eq!(
            rec.handle_keystroke(
                &mut cfg,
                &make_keystroke("escape", false, false, false, false)
            ),
            KeybindRecordOutcome::Cancelled
        );
        assert!(!rec.is_recording());
        assert_eq!(cfg.get(KeybindAction::DisconnectCall), None);

        // Recording a conflicting chord (Ctrl+K) reports Conflict without overwriting.
        rec.start_recording(KeybindAction::DisconnectCall);
        let outcome =
            rec.handle_keystroke(&mut cfg, &make_keystroke("k", true, false, false, false));
        assert!(matches!(
            outcome,
            KeybindRecordOutcome::Conflict(KeybindConflict {
                target: KeybindAction::DisconnectCall,
                existing: KeybindAction::QuickSwitcher,
                ..
            })
        ));
        assert!(rec.pending_conflict.is_some());
        assert_eq!(cfg.get(KeybindAction::DisconnectCall), None);

        // Confirming reassign binds DisconnectCall and clears QuickSwitcher.
        let reassigned = rec.confirm_reassign(&mut cfg);
        assert!(reassigned.is_some());
        assert_eq!(
            cfg.get(KeybindAction::DisconnectCall),
            KeyChord::new(Modifiers::CTRL, "k").as_ref()
        );
        assert_eq!(cfg.get(KeybindAction::QuickSwitcher), None);
    }

    #[test]
    fn next_and_prev_unread_room_cycles_and_wraps_cleanly() {
        let rooms = vec![
            make_room("!a:ex", 0, false),
            make_room("!b:ex", 2, false),
            make_room("!inv:ex", 5, true), // invited rooms excluded
            make_room("!c:ex", 1, false),
            make_room("!d:ex", 4, false),
        ];

        // Starting from a read room: forward -> first unread, backward -> last unread.
        assert_eq!(
            resolve_next_unread_room_id(&rooms, "!a:ex", true).as_deref(),
            Some("!b:ex")
        );
        assert_eq!(
            resolve_next_unread_room_id(&rooms, "!a:ex", false).as_deref(),
            Some("!d:ex")
        );

        // Forward cycling wraps !d -> !b.
        assert_eq!(
            resolve_next_unread_room_id(&rooms, "!b:ex", true).as_deref(),
            Some("!c:ex")
        );
        assert_eq!(
            resolve_next_unread_room_id(&rooms, "!d:ex", true).as_deref(),
            Some("!b:ex")
        );

        // Backward cycling wraps !b -> !d.
        assert_eq!(
            resolve_next_unread_room_id(&rooms, "!b:ex", false).as_deref(),
            Some("!d:ex")
        );

        // Zero unreads -> no-op.
        let no_unreads = vec![make_room("!a:ex", 0, false), make_room("!b:ex", 0, false)];
        assert_eq!(
            resolve_next_unread_room_id(&no_unreads, "!a:ex", true),
            None
        );
        assert_eq!(
            resolve_next_unread_room_id(&no_unreads, "!a:ex", false),
            None
        );
    }

    #[test]
    fn default_dispatch_resolves_zoom_reset_members_panel_and_mute() {
        let cfg = KeybindingsConfig::default();
        let ctx = KeyDispatchContext {
            logged_in: true,
            in_call: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_keybind_dispatch(&cfg, &make_keystroke("0", true, false, false, false), ctx),
            Some(KeybindAction::ResetStreamZoom)
        );
        assert_eq!(
            resolve_keybind_dispatch(&cfg, &make_keystroke("u", true, false, true, false), ctx),
            Some(KeybindAction::ToggleMembersPanel)
        );
        assert_eq!(
            resolve_keybind_dispatch(&cfg, &make_keystroke("m", true, false, true, false), ctx),
            Some(KeybindAction::ToggleMute)
        );
        assert_eq!(
            resolve_keybind_dispatch(&cfg, &make_keystroke("d", true, false, true, false), ctx),
            Some(KeybindAction::ToggleDeafen)
        );
        assert_eq!(
            resolve_keybind_dispatch(&cfg, &make_keystroke("l", true, false, false, false), ctx),
            Some(KeybindAction::FocusComposer)
        );
        assert_eq!(
            resolve_keybind_dispatch(&cfg, &make_keystroke("down", false, true, true, false), ctx),
            Some(KeybindAction::NextUnreadRoom)
        );
        assert_eq!(
            resolve_keybind_dispatch(&cfg, &make_keystroke("up", false, true, true, false), ctx),
            Some(KeybindAction::PrevUnreadRoom)
        );
    }

    #[test]
    fn global_vs_in_app_deduplicator_prevents_focused_double_toggle() {
        let mut dedup = GlobalHotkeyDeduplicator::default();
        let t0 = Instant::now();

        // Global hotkey arrives first -> accepted.
        assert!(dedup.should_accept_at(KeybindAction::ToggleMute, HotkeyTriggerSource::Global, t0));
        // Trailing focused GPUI keydown within 150 ms -> suppressed (never double-toggles!).
        assert!(!dedup.should_accept_at(
            KeybindAction::ToggleMute,
            HotkeyTriggerSource::InApp,
            t0 + Duration::from_millis(25),
        ));
        // Different action is NOT blocked by ToggleMute's dedup window.
        assert!(dedup.should_accept_at(
            KeybindAction::ToggleDeafen,
            HotkeyTriggerSource::InApp,
            t0 + Duration::from_millis(30),
        ));
        // Reverse order: InApp arrived first for ToggleDeafen, so Global within 150 ms is suppressed.
        assert!(!dedup.should_accept_at(
            KeybindAction::ToggleDeafen,
            HotkeyTriggerSource::Global,
            t0 + Duration::from_millis(80),
        ));
        // After the 150 ms window expires, the next press is accepted again.
        assert!(dedup.should_accept_at(
            KeybindAction::ToggleMute,
            HotkeyTriggerSource::InApp,
            t0 + GLOBAL_HOTKEY_DEDUP_WINDOW + Duration::from_millis(5),
        ));

        // OS-grab ownership suppresses duplicate in-app keydown only for non-conflicted active actions.
        let mut cfg = KeybindingsConfig::default();
        cfg.set_global_enabled(KeybindAction::ToggleMute, true);
        cfg.set_global_enabled(KeybindAction::ToggleDeafen, true);
        let active = GlobalHotkeysStatus::Active {
            backend: "X11 XGrabKey".to_owned(),
            registered_count: 2,
        };
        assert!(active.owns_action_via_os_grab(&cfg, KeybindAction::ToggleMute));
        assert!(!active.owns_action_via_os_grab(&cfg, KeybindAction::ToggleScreenshare));

        let conflict = GlobalHotkeysStatus::Conflict {
            actions: vec![KeybindAction::ToggleMute],
            backend: "X11 XGrabKey".to_owned(),
            registered_count: 1,
            detail: None,
        };
        assert!(!conflict.owns_action_via_os_grab(&cfg, KeybindAction::ToggleMute));
        assert!(conflict.owns_action_via_os_grab(&cfg, KeybindAction::ToggleDeafen));
    }

    #[test]
    fn global_hotkeys_status_projection_covers_inactive_active_portal_unsupported_and_conflict() {
        let inactive = GlobalHotkeysStatus::Inactive.project();
        assert_eq!(inactive.badge, "[GLOBAL: OFF]");
        assert_eq!(inactive.tone, GlobalHotkeysStatusTone::Neutral);
        assert!(!inactive.show_configure_portal_button);

        let active = GlobalHotkeysStatus::Active {
            backend: "Windows RegisterHotKey".to_owned(),
            registered_count: 2,
        }
        .project();
        assert_eq!(active.badge, "[GLOBAL: ACTIVE]");
        assert_eq!(active.tone, GlobalHotkeysStatusTone::Ok);
        assert!(active.summary.contains("Windows RegisterHotKey"));
        assert!(!active.show_configure_portal_button);

        let portal = GlobalHotkeysStatus::PortalConfigured {
            registered_count: 3,
            can_configure_in_portal: true,
            bound_triggers: BTreeMap::from([(
                KeybindAction::ToggleMute,
                "Ctrl+Shift+M".to_owned(),
            )]),
        };
        assert_eq!(
            portal.portal_trigger_for(KeybindAction::ToggleMute),
            Some("Ctrl+Shift+M")
        );
        let portal_view = portal.project();
        assert_eq!(portal_view.badge, "[GLOBAL: PORTAL]");
        assert_eq!(portal_view.tone, GlobalHotkeysStatusTone::Ok);
        assert!(portal_view.show_configure_portal_button);
        assert!(portal_view.summary.contains("[CONFIGURE IN SYSTEM PORTAL]"));

        let unsupported = GlobalHotkeysStatus::Unsupported {
            reason: "Wayland compositor does not expose org.freedesktop.portal.GlobalShortcuts."
                .to_owned(),
        }
        .project();
        assert_eq!(unsupported.badge, "[GLOBAL: UNSUPPORTED]");
        assert_eq!(unsupported.tone, GlobalHotkeysStatusTone::Warn);
        assert!(unsupported
            .summary
            .contains("org.freedesktop.portal.GlobalShortcuts"));
        assert!(!unsupported.show_configure_portal_button);

        let conflict = GlobalHotkeysStatus::Conflict {
            actions: vec![KeybindAction::ToggleMute, KeybindAction::DisconnectCall],
            backend: "X11 XGrabKey".to_owned(),
            registered_count: 1,
            detail: Some("BadAccess".to_owned()),
        };
        assert!(conflict.is_action_conflicted(KeybindAction::ToggleMute));
        assert!(!conflict.is_action_conflicted(KeybindAction::ToggleDeafen));
        let conflict_view = conflict.project();
        assert_eq!(conflict_view.badge, "[GLOBAL: CONFLICT]");
        assert_eq!(conflict_view.tone, GlobalHotkeysStatusTone::Warn);
        assert!(conflict_view.summary.contains("Toggle Mute"));
        assert!(conflict_view.summary.contains("Disconnect Call"));
        assert!(!conflict_view.show_configure_portal_button);
    }

    #[test]
    fn global_scope_flags_default_off_and_reject_non_global_actions() {
        let mut cfg = KeybindingsConfig::default();
        assert!(!cfg.has_any_global_enabled());
        for action in KeybindAction::GLOBAL_ELIGIBLE {
            assert!(action.is_global_eligible());
            let id = action
                .global_shortcut_id()
                .expect("global-eligible action must have shortcut id");
            assert_eq!(KeybindAction::from_global_shortcut_id(id), Some(action));
            assert!(!cfg.is_global_enabled(action));
        }

        // Ineligible navigation actions cannot be marked global.
        assert!(!KeybindAction::QuickSwitcher.is_global_eligible());
        assert!(!cfg.set_global_enabled(KeybindAction::QuickSwitcher, true));
        assert_eq!(
            cfg.toggle_global_enabled(KeybindAction::FocusComposer),
            None
        );

        // Eligible actions toggle cleanly.
        assert_eq!(
            cfg.toggle_global_enabled(KeybindAction::ToggleMute),
            Some(true)
        );
        assert!(cfg.has_any_global_enabled());
        assert!(cfg.is_global_enabled(KeybindAction::ToggleMute));
        cfg.reset_defaults();
        assert!(!cfg.has_any_global_enabled());
    }
}
