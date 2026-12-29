#![forbid(unsafe_code)]

//! Cross-platform background global hotkeys model, chord translation, and session lifecycle
//! (`v0.5.0` M3 Slice 3B).
//!
//! All chord translators (Wayland XDG GlobalShortcuts trigger descriptions, X11 keysym + modmask,
//! and Win32 virtual key + `MOD_*` flags) are pure, safe, and compiled unconditionally on both
//! Linux and Windows so every translation round-trip is unit-tested on every host.

use std::{collections::BTreeMap, future::Future, pin::Pin, time::Duration};

use serde::{Deserialize, Serialize};

use crate::error::MediaError;

/// Bounded capacity for OS global hotkey events delivered to `rtc_host`.
pub const GLOBAL_HOTKEY_EVENT_CHANNEL_CAPACITY: usize = 64;

/// Maximum wait budget when shutting down a background global hotkey thread or portal session.
pub const GLOBAL_HOTKEY_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(200);

/// Platform-neutral modifier flags for OS global hotkey registration.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct GlobalHotkeyModifiers {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    pub platform: bool,
}

impl GlobalHotkeyModifiers {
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
}

/// Platform-neutral normalized key chord for global hotkey translation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct GlobalHotkeyChord {
    pub modifiers: GlobalHotkeyModifiers,
    pub key: String,
}

impl GlobalHotkeyChord {
    pub fn new(modifiers: GlobalHotkeyModifiers, key: impl AsRef<str>) -> Option<Self> {
        let normalized = normalize_hotkey_key_name(key.as_ref())?;
        Some(Self {
            modifiers,
            key: normalized,
        })
    }
}

/// Registration descriptor for a single global hotkey action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobalHotkeySpec {
    /// Stable ID (e.g. `"ratrix-toggle-mute"`, `"ratrix-ptt"`).
    pub id: String,
    /// Human-readable description shown in Wayland desktop portals (e.g. KDE Plasma 6).
    pub description: String,
    /// Optional preferred chord (required for X11/Windows grabs; optional hint on Wayland portal).
    pub chord: Option<GlobalHotkeyChord>,
    /// `true` for hold actions (`ratrix-ptt`) that care about both press and release transitions.
    pub is_hold: bool,
}

/// Live OS global hotkey backend status reported to `rtc_host` and projected into Settings UI.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GlobalHotkeyBackendStatus {
    /// Zero global hotkeys enabled; zero OS threads, X11 connections, or D-Bus sessions spawned.
    #[default]
    Inactive,
    /// Active via direct OS grab (`X11 XGrabKey` or `Windows RegisterHotKey`).
    Active {
        backend: String,
        registered_ids: Vec<String>,
    },
    /// Active via Wayland `org.freedesktop.portal.GlobalShortcuts`.
    PortalConfigured {
        registered_ids: Vec<String>,
        can_configure_in_portal: bool,
        bound_triggers: BTreeMap<String, String>,
    },
    /// OS session or Wayland compositor does not support global hotkeys.
    Unsupported { reason: String },
    /// One or more shortcuts conflicted (e.g. X11 `BadAccess` or Win32 `RegisterHotKey` conflict).
    Conflict {
        backend: String,
        conflict_ids: Vec<String>,
        registered_ids: Vec<String>,
        detail: String,
    },
}

/// Event emitted over the bounded `flume` channel by an active [`GlobalHotkeysSession`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GlobalHotkeyEvent {
    Activated {
        shortcut_id: String,
        timestamp_us: u64,
    },
    Deactivated {
        shortcut_id: String,
        timestamp_us: u64,
    },
    BindingsChanged {
        bound_triggers: BTreeMap<String, String>,
    },
    StatusChanged(GlobalHotkeyBackendStatus),
}

/// Internal lifecycle controller owned by [`GlobalHotkeysSession`].
pub(crate) trait GlobalHotkeysController: Send + Sync {
    /// Non-blocking stop signal safe to call from `Drop`.
    fn signal_stop(&self);

    /// Updates registered shortcuts in place when supported by the backend.
    /// Returns `Ok(Some(status))` when updated live, or `Ok(None)` if caller should restart session.
    fn reconfigure_async(
        &self,
        specs: Vec<GlobalHotkeySpec>,
    ) -> Pin<
        Box<dyn Future<Output = Result<Option<GlobalHotkeyBackendStatus>, MediaError>> + Send + '_>,
    >;

    /// Opens the compositor shortcut configuration dialog (Wayland GlobalShortcuts v2 only).
    fn open_portal_configuration_async(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<(), MediaError>> + Send + '_>> {
        Box::pin(async {
            Err(MediaError::Unsupported(
                "System portal shortcut configuration is only available on Wayland GlobalShortcuts v2."
                    .to_owned(),
            ))
        })
    }

    /// Bounded async teardown (`<= 200 ms`).
    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = Result<(), MediaError>> + Send + '_>>;
}

/// Active OS background global hotkey session handle.
pub struct GlobalHotkeysSession {
    events: flume::Receiver<GlobalHotkeyEvent>,
    status: GlobalHotkeyBackendStatus,
    controller: Option<Box<dyn GlobalHotkeysController>>,
}

impl GlobalHotkeysSession {
    pub(crate) fn new(
        events: flume::Receiver<GlobalHotkeyEvent>,
        status: GlobalHotkeyBackendStatus,
        controller: Box<dyn GlobalHotkeysController>,
    ) -> Self {
        Self {
            events,
            status,
            controller: Some(controller),
        }
    }

    #[inline]
    pub fn events(&self) -> &flume::Receiver<GlobalHotkeyEvent> {
        &self.events
    }

    #[inline]
    pub fn status(&self) -> &GlobalHotkeyBackendStatus {
        &self.status
    }

    /// Attempts live re-registration without tearing down the OS thread/connection.
    /// Returns `Ok(Some(status))` on in-place update or `Ok(None)` when a full restart is needed.
    pub async fn reconfigure(
        &mut self,
        specs: Vec<GlobalHotkeySpec>,
    ) -> Result<Option<GlobalHotkeyBackendStatus>, MediaError> {
        let Some(ctrl) = self.controller.as_ref() else {
            return Ok(None);
        };
        let next = ctrl.reconfigure_async(specs).await?;
        if let Some(ref st) = next {
            self.status = st.clone();
        }
        Ok(next)
    }

    /// Requests the desktop portal shortcut configuration UI (Wayland GlobalShortcuts v2).
    pub async fn open_portal_configuration(&self) -> Result<(), MediaError> {
        let Some(ctrl) = self.controller.as_ref() else {
            return Err(MediaError::Unsupported(
                "Global hotkeys session is not active.".to_owned(),
            ));
        };
        ctrl.open_portal_configuration_async().await
    }

    /// Deterministically unregisters all shortcuts and exits any background listener thread/task.
    pub async fn stop(&mut self) -> Result<(), MediaError> {
        if let Some(mut ctrl) = self.controller.take() {
            ctrl.stop_async().await
        } else {
            Ok(())
        }
    }
}

impl Drop for GlobalHotkeysSession {
    fn drop(&mut self) {
        if let Some(ctrl) = self.controller.take() {
            ctrl.signal_stop();
        }
    }
}

/// Outcome of starting a platform global hotkeys backend for a set of specs.
pub enum GlobalHotkeysStartOutcome {
    /// Zero enabled specs -> no thread, X11 connection, or D-Bus session was spawned.
    Inactive,
    /// Session started (check `session.status()` for `Active`, `PortalConfigured`, or `Conflict`).
    Started(GlobalHotkeysSession),
    /// Backend is unsupported or denied on this desktop session (no listener left running).
    Unsupported { reason: String },
}

/// OS-agnostic global hotkeys backend trait.
pub trait GlobalHotkeysBackend: Send + Sync + 'static {
    fn start(
        &self,
        specs: Vec<GlobalHotkeySpec>,
    ) -> impl Future<Output = GlobalHotkeysStartOutcome> + Send;
}

// ---------------------------------------------------------------------------
// Canonical key normalization & cross-platform chord translation
// ---------------------------------------------------------------------------

/// Normalizes raw key tokens into Ratrix canonical lowercase names, rejecting bare modifiers.
pub fn normalize_hotkey_key_name(raw: &str) -> Option<String> {
    if raw == " " {
        return Some("space".to_owned());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let canonical = match lower.as_str() {
        "control" | "ctrl" | "lcontrol" | "rcontrol" | "control_l" | "control_r" | "shift"
        | "lshift" | "rshift" | "shift_l" | "shift_r" | "alt" | "lalt" | "ralt" | "alt_l"
        | "alt_r" | "option" | "meta" | "super" | "super_l" | "super_r" | "logo" | "platform"
        | "cmd" | "command" | "win" | "lwin" | "rwin" | "fn" | "function" => return None,
        " " | "spacebar" | "space" => "space",
        "esc" | "escape" => "escape",
        "return" | "enter" => "enter",
        "del" | "delete" => "delete",
        "bs" | "backspace" => "backspace",
        "pgup" | "page_up" | "pageup" | "prior" => "pageup",
        "pgdn" | "pgdown" | "page_down" | "pagedown" | "next" => "pagedown",
        "arrowup" | "up" => "up",
        "arrowdown" | "down" => "down",
        "arrowleft" | "left" => "left",
        "arrowright" | "right" => "right",
        "capslock" | "caps_lock" | "caps" => "capslock",
        "scrolllock" | "scroll_lock" => "scrolllock",
        "ins" | "insert" => "insert",
        "minus" | "-" => "-",
        "equal" | "=" => "=",
        "bracketleft" | "[" => "[",
        "bracketright" | "]" => "]",
        "backslash" | "\\" => "\\",
        "semicolon" | ";" => ";",
        "apostrophe" | "'" => "'",
        "grave" | "`" => "`",
        "comma" | "," => ",",
        "period" | "." => ".",
        "slash" | "/" => "/",
        other => other,
    };
    Some(canonical.to_owned())
}

fn parse_function_key_number(key: &str) -> Option<u8> {
    let bytes = key.as_bytes();
    if bytes.len() < 2 || bytes.len() > 3 || !matches!(bytes[0], b'f' | b'F') {
        return None;
    }
    let n = key[1..].parse::<u8>().ok()?;
    (1..=24).contains(&n).then_some(n)
}

// --- 1. Wayland XDG GlobalShortcuts trigger syntax (`CTRL+SHIFT+m`) ---

/// Formats a [`GlobalHotkeyChord`] into XDG Desktop Portal `GlobalShortcuts` trigger syntax
/// (e.g. `"CTRL+SHIFT+m"`, `"ALT+SHIFT+Down"`, `"LOGO+k"`, `"F13"`).
pub fn chord_to_xdg_trigger(chord: &GlobalHotkeyChord) -> Option<String> {
    let key = normalize_hotkey_key_name(&chord.key)?;
    let xdg_key = if let Some(n) = parse_function_key_number(&key) {
        format!("F{n}")
    } else if key.len() == 1 && key.as_bytes()[0].is_ascii_alphanumeric() {
        key.to_ascii_lowercase()
    } else {
        match key.as_str() {
            "space" => "space".to_owned(),
            "enter" => "Return".to_owned(),
            "tab" => "Tab".to_owned(),
            "backspace" => "BackSpace".to_owned(),
            "delete" => "Delete".to_owned(),
            "escape" => "Escape".to_owned(),
            "home" => "Home".to_owned(),
            "end" => "End".to_owned(),
            "pageup" => "Prior".to_owned(),
            "pagedown" => "Next".to_owned(),
            "up" => "Up".to_owned(),
            "down" => "Down".to_owned(),
            "left" => "Left".to_owned(),
            "right" => "Right".to_owned(),
            "insert" => "Insert".to_owned(),
            "pause" => "Pause".to_owned(),
            "capslock" => "Caps_Lock".to_owned(),
            "scrolllock" => "Scroll_Lock".to_owned(),
            "-" => "minus".to_owned(),
            "=" => "equal".to_owned(),
            "[" => "bracketleft".to_owned(),
            "]" => "bracketright".to_owned(),
            "\\" => "backslash".to_owned(),
            ";" => "semicolon".to_owned(),
            "'" => "apostrophe".to_owned(),
            "`" => "grave".to_owned(),
            "," => "comma".to_owned(),
            "." => "period".to_owned(),
            "/" => "slash".to_owned(),
            _ => return None,
        }
    };

    let mut parts: Vec<String> = Vec::with_capacity(5);
    if chord.modifiers.control {
        parts.push("CTRL".to_owned());
    }
    if chord.modifiers.alt {
        parts.push("ALT".to_owned());
    }
    if chord.modifiers.shift {
        parts.push("SHIFT".to_owned());
    }
    if chord.modifiers.platform {
        parts.push("LOGO".to_owned());
    }
    parts.push(xdg_key);
    Some(parts.join("+"))
}

/// Parses an XDG GlobalShortcuts trigger description (e.g. `"CTRL+SHIFT+m"`, `"LOGO+F12"`,
/// `"Control+Alt+v"`, `"Super+Shift+Down"`) back into a [`GlobalHotkeyChord`].
pub fn xdg_trigger_to_chord(raw: &str) -> Option<GlobalHotkeyChord> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let tokens: Vec<&str> = trimmed
        .split('+')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if tokens.is_empty() {
        return None;
    }
    let mut mods = GlobalHotkeyModifiers::NONE;
    for tok in &tokens[..tokens.len() - 1] {
        match tok.to_ascii_uppercase().as_str() {
            "CTRL" | "CONTROL" => mods.control = true,
            "ALT" | "OPTION" => mods.alt = true,
            "SHIFT" => mods.shift = true,
            "LOGO" | "SUPER" | "META" | "WIN" | "CMD" | "COMMAND" => mods.platform = true,
            _ => return None,
        }
    }
    let key = normalize_hotkey_key_name(tokens[tokens.len() - 1])?;
    Some(GlobalHotkeyChord {
        modifiers: mods,
        key,
    })
}

// --- 2. X11 Keysym + ModMask translation ---

pub const X11_MOD_SHIFT: u16 = 1 << 0;
pub const X11_MOD_LOCK: u16 = 1 << 1;
pub const X11_MOD_CONTROL: u16 = 1 << 2;
pub const X11_MOD_MOD1_ALT: u16 = 1 << 3;
pub const X11_MOD_MOD2_NUMLOCK: u16 = 1 << 4;
pub const X11_MOD_MOD4_SUPER: u16 = 1 << 6;

/// Mask of active semantic modifiers compared on incoming X11 `KeyPress`/`KeyRelease` events.
pub const X11_SIGNIFICANT_MOD_MASK: u16 =
    X11_MOD_SHIFT | X11_MOD_CONTROL | X11_MOD_MOD1_ALT | X11_MOD_MOD4_SUPER;

/// Ignored lock modifier combinations grabbed on X11 so `CapsLock` and `NumLock` never break hotkeys.
pub const X11_IGNORED_LOCK_MASKS: [u16; 4] = [
    0,
    X11_MOD_MOD2_NUMLOCK,
    X11_MOD_LOCK,
    X11_MOD_MOD2_NUMLOCK | X11_MOD_LOCK,
];

/// X11 keysym + clean modifier bitmask translated from a [`GlobalHotkeyChord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct X11KeyBinding {
    pub keysym: u32,
    pub modifiers: u16,
}

impl X11KeyBinding {
    /// Expands this binding across the 4 `NumLock`/`CapsLock` combinations (`0`, `Mod2`, `Lock`, `Mod2|Lock`).
    #[inline]
    pub const fn lock_expanded_modifiers(self) -> [u16; 4] {
        [
            self.modifiers | X11_IGNORED_LOCK_MASKS[0],
            self.modifiers | X11_IGNORED_LOCK_MASKS[1],
            self.modifiers | X11_IGNORED_LOCK_MASKS[2],
            self.modifiers | X11_IGNORED_LOCK_MASKS[3],
        ]
    }
}

/// Translates a [`GlobalHotkeyChord`] into an X11 `(keysym, modmask)` binding.
pub fn chord_to_x11_binding(chord: &GlobalHotkeyChord) -> Option<X11KeyBinding> {
    let key = normalize_hotkey_key_name(&chord.key)?;
    let keysym: u32 = if let Some(n) = parse_function_key_number(&key) {
        0xFFBE + u32::from(n - 1) // XK_F1..=XK_F24
    } else if key.len() == 1 {
        let b = key.as_bytes()[0];
        if b.is_ascii_lowercase() || b.is_ascii_digit() {
            u32::from(b)
        } else {
            match b {
                b'-' => 0x002D,
                b'=' => 0x003D,
                b'[' => 0x005B,
                b']' => 0x005D,
                b'\\' => 0x005C,
                b';' => 0x003B,
                b'\'' => 0x0027,
                b'`' => 0x0060,
                b',' => 0x002C,
                b'.' => 0x002E,
                b'/' => 0x002F,
                _ => return None,
            }
        }
    } else {
        match key.as_str() {
            "space" => 0x0020,
            "backspace" => 0xFF08,
            "tab" => 0xFF09,
            "enter" => 0xFF0D,
            "pause" => 0xFF13,
            "scrolllock" => 0xFF14,
            "escape" => 0xFF1B,
            "home" => 0xFF50,
            "left" => 0xFF51,
            "up" => 0xFF52,
            "right" => 0xFF53,
            "down" => 0xFF54,
            "pageup" => 0xFF55,
            "pagedown" => 0xFF56,
            "end" => 0xFF57,
            "insert" => 0xFF63,
            "capslock" => 0xFFE5,
            "delete" => 0xFFFF,
            _ => return None,
        }
    };

    let mut modifiers = 0u16;
    if chord.modifiers.shift {
        modifiers |= X11_MOD_SHIFT;
    }
    if chord.modifiers.control {
        modifiers |= X11_MOD_CONTROL;
    }
    if chord.modifiers.alt {
        modifiers |= X11_MOD_MOD1_ALT;
    }
    if chord.modifiers.platform {
        modifiers |= X11_MOD_MOD4_SUPER;
    }

    Some(X11KeyBinding { keysym, modifiers })
}

/// Converts an [`X11KeyBinding`] back into a [`GlobalHotkeyChord`] (for round-trip validation).
pub fn x11_binding_to_chord(binding: &X11KeyBinding) -> Option<GlobalHotkeyChord> {
    let key = match binding.keysym {
        0x0061..=0x007A => (binding.keysym as u8 as char).to_string(),
        0x0041..=0x005A => ((binding.keysym as u8).to_ascii_lowercase() as char).to_string(),
        0x0030..=0x0039 => (binding.keysym as u8 as char).to_string(),
        0xFFBE..=0xFFD5 => format!("f{}", (binding.keysym - 0xFFBE) + 1),
        0x0020 => "space".to_owned(),
        0x002D => "-".to_owned(),
        0x003D => "=".to_owned(),
        0x005B => "[".to_owned(),
        0x005D => "]".to_owned(),
        0x005C => "\\".to_owned(),
        0x003B => ";".to_owned(),
        0x0027 => "'".to_owned(),
        0x0060 => "`".to_owned(),
        0x002C => ",".to_owned(),
        0x002E => ".".to_owned(),
        0x002F => "/".to_owned(),
        0xFF08 => "backspace".to_owned(),
        0xFF09 => "tab".to_owned(),
        0xFF0D => "enter".to_owned(),
        0xFF13 => "pause".to_owned(),
        0xFF14 => "scrolllock".to_owned(),
        0xFF1B => "escape".to_owned(),
        0xFF50 => "home".to_owned(),
        0xFF51 => "left".to_owned(),
        0xFF52 => "up".to_owned(),
        0xFF53 => "right".to_owned(),
        0xFF54 => "down".to_owned(),
        0xFF55 => "pageup".to_owned(),
        0xFF56 => "pagedown".to_owned(),
        0xFF57 => "end".to_owned(),
        0xFF63 => "insert".to_owned(),
        0xFFE5 => "capslock".to_owned(),
        0xFFFF => "delete".to_owned(),
        _ => return None,
    };

    let clean = binding.modifiers & X11_SIGNIFICANT_MOD_MASK;
    Some(GlobalHotkeyChord {
        modifiers: GlobalHotkeyModifiers {
            control: (clean & X11_MOD_CONTROL) != 0,
            alt: (clean & X11_MOD_MOD1_ALT) != 0,
            shift: (clean & X11_MOD_SHIFT) != 0,
            platform: (clean & X11_MOD_MOD4_SUPER) != 0,
        },
        key,
    })
}

// --- 3. Windows Virtual Key + MOD_* translation ---

pub const WIN32_MOD_ALT: u32 = 0x0001;
pub const WIN32_MOD_CONTROL: u32 = 0x0002;
pub const WIN32_MOD_SHIFT: u32 = 0x0004;
pub const WIN32_MOD_WIN: u32 = 0x0008;
pub const WIN32_MOD_NOREPEAT: u32 = 0x4000;

/// Win32 `RegisterHotKey` `(fsModifiers, vk)` translation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Win32HotkeyBinding {
    pub modifiers: u32,
    pub vk: u32,
}

/// Translates a [`GlobalHotkeyChord`] into Win32 `RegisterHotKey` `(MOD_* | MOD_NOREPEAT, VK_*)`.
pub fn chord_to_win32_hotkey(chord: &GlobalHotkeyChord) -> Option<Win32HotkeyBinding> {
    let key = normalize_hotkey_key_name(&chord.key)?;
    let vk: u32 = if let Some(n) = parse_function_key_number(&key) {
        0x70 + u32::from(n - 1) // VK_F1..=VK_F24
    } else if key.len() == 1 {
        let b = key.as_bytes()[0];
        if b.is_ascii_lowercase() {
            u32::from(b.to_ascii_uppercase()) // 'A'..='Z' (0x41..=0x5A)
        } else if b.is_ascii_digit() {
            u32::from(b) // '0'..='9' (0x30..=0x39)
        } else {
            match b {
                b';' => 0xBA,  // VK_OEM_1
                b'=' => 0xBB,  // VK_OEM_PLUS
                b',' => 0xBC,  // VK_OEM_COMMA
                b'-' => 0xBD,  // VK_OEM_MINUS
                b'.' => 0xBE,  // VK_OEM_PERIOD
                b'/' => 0xBF,  // VK_OEM_2
                b'`' => 0xC0,  // VK_OEM_3
                b'[' => 0xDB,  // VK_OEM_4
                b'\\' => 0xDC, // VK_OEM_5
                b']' => 0xDD,  // VK_OEM_6
                b'\'' => 0xDE, // VK_OEM_7
                _ => return None,
            }
        }
    } else {
        match key.as_str() {
            "backspace" => 0x08,  // VK_BACK
            "tab" => 0x09,        // VK_TAB
            "enter" => 0x0D,      // VK_RETURN
            "pause" => 0x13,      // VK_PAUSE
            "capslock" => 0x14,   // VK_CAPITAL
            "escape" => 0x1B,     // VK_ESCAPE
            "space" => 0x20,      // VK_SPACE
            "pageup" => 0x21,     // VK_PRIOR
            "pagedown" => 0x22,   // VK_NEXT
            "end" => 0x23,        // VK_END
            "home" => 0x24,       // VK_HOME
            "left" => 0x25,       // VK_LEFT
            "up" => 0x26,         // VK_UP
            "right" => 0x27,      // VK_RIGHT
            "down" => 0x28,       // VK_DOWN
            "insert" => 0x2D,     // VK_INSERT
            "delete" => 0x2E,     // VK_DELETE
            "scrolllock" => 0x91, // VK_SCROLL
            _ => return None,
        }
    };

    let mut modifiers = WIN32_MOD_NOREPEAT;
    if chord.modifiers.alt {
        modifiers |= WIN32_MOD_ALT;
    }
    if chord.modifiers.control {
        modifiers |= WIN32_MOD_CONTROL;
    }
    if chord.modifiers.shift {
        modifiers |= WIN32_MOD_SHIFT;
    }
    if chord.modifiers.platform {
        modifiers |= WIN32_MOD_WIN;
    }

    Some(Win32HotkeyBinding { modifiers, vk })
}

/// Converts a [`Win32HotkeyBinding`] back into a [`GlobalHotkeyChord`] (for round-trip validation).
pub fn win32_hotkey_to_chord(binding: &Win32HotkeyBinding) -> Option<GlobalHotkeyChord> {
    let key = match binding.vk {
        0x41..=0x5A => ((binding.vk as u8).to_ascii_lowercase() as char).to_string(),
        0x30..=0x39 => (binding.vk as u8 as char).to_string(),
        0x70..=0x87 => format!("f{}", (binding.vk - 0x70) + 1),
        0x08 => "backspace".to_owned(),
        0x09 => "tab".to_owned(),
        0x0D => "enter".to_owned(),
        0x13 => "pause".to_owned(),
        0x14 => "capslock".to_owned(),
        0x1B => "escape".to_owned(),
        0x20 => "space".to_owned(),
        0x21 => "pageup".to_owned(),
        0x22 => "pagedown".to_owned(),
        0x23 => "end".to_owned(),
        0x24 => "home".to_owned(),
        0x25 => "left".to_owned(),
        0x26 => "up".to_owned(),
        0x27 => "right".to_owned(),
        0x28 => "down".to_owned(),
        0x2D => "insert".to_owned(),
        0x2E => "delete".to_owned(),
        0x91 => "scrolllock".to_owned(),
        0xBA => ";".to_owned(),
        0xBB => "=".to_owned(),
        0xBC => ",".to_owned(),
        0xBD => "-".to_owned(),
        0xBE => ".".to_owned(),
        0xBF => "/".to_owned(),
        0xC0 => "`".to_owned(),
        0xDB => "[".to_owned(),
        0xDC => "\\".to_owned(),
        0xDD => "]".to_owned(),
        0xDE => "'".to_owned(),
        _ => return None,
    };

    Some(GlobalHotkeyChord {
        modifiers: GlobalHotkeyModifiers {
            control: (binding.modifiers & WIN32_MOD_CONTROL) != 0,
            alt: (binding.modifiers & WIN32_MOD_ALT) != 0,
            shift: (binding.modifiers & WIN32_MOD_SHIFT) != 0,
            platform: (binding.modifiers & WIN32_MOD_WIN) != 0,
        },
        key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chord_to_xdg_trigger_and_round_trip() {
        let ctrl_shift_m = GlobalHotkeyChord::new(GlobalHotkeyModifiers::CTRL_SHIFT, "M").unwrap();
        assert_eq!(
            chord_to_xdg_trigger(&ctrl_shift_m).as_deref(),
            Some("CTRL+SHIFT+m")
        );
        assert_eq!(xdg_trigger_to_chord("CTRL+SHIFT+m"), Some(ctrl_shift_m));

        let super_f13 = GlobalHotkeyChord::new(
            GlobalHotkeyModifiers {
                platform: true,
                ..GlobalHotkeyModifiers::NONE
            },
            "F13",
        )
        .unwrap();
        assert_eq!(
            chord_to_xdg_trigger(&super_f13).as_deref(),
            Some("LOGO+F13")
        );
        assert_eq!(xdg_trigger_to_chord("LOGO+F13"), Some(super_f13));

        let alt_shift_down =
            GlobalHotkeyChord::new(GlobalHotkeyModifiers::ALT_SHIFT, "ArrowDown").unwrap();
        assert_eq!(
            chord_to_xdg_trigger(&alt_shift_down).as_deref(),
            Some("ALT+SHIFT+Down")
        );
        assert_eq!(xdg_trigger_to_chord("ALT+SHIFT+Down"), Some(alt_shift_down));

        let caps = GlobalHotkeyChord::new(GlobalHotkeyModifiers::NONE, "CapsLock").unwrap();
        assert_eq!(chord_to_xdg_trigger(&caps).as_deref(), Some("Caps_Lock"));
        assert_eq!(xdg_trigger_to_chord("Caps_Lock"), Some(caps));
    }

    #[test]
    fn chord_to_x11_binding_lock_masks_and_round_trip() {
        let samples = [
            GlobalHotkeyChord::new(GlobalHotkeyModifiers::CTRL_SHIFT, "m").unwrap(),
            GlobalHotkeyChord::new(GlobalHotkeyModifiers::CTRL_SHIFT, "d").unwrap(),
            GlobalHotkeyChord::new(GlobalHotkeyModifiers::CTRL, "0").unwrap(),
            GlobalHotkeyChord::new(GlobalHotkeyModifiers::NONE, "f11").unwrap(),
            GlobalHotkeyChord::new(GlobalHotkeyModifiers::ALT_SHIFT, "down").unwrap(),
            GlobalHotkeyChord::new(
                GlobalHotkeyModifiers {
                    control: true,
                    alt: true,
                    shift: false,
                    platform: true,
                },
                "space",
            )
            .unwrap(),
            GlobalHotkeyChord::new(GlobalHotkeyModifiers::CTRL, ";").unwrap(),
        ];

        for chord in samples {
            let x11 = chord_to_x11_binding(&chord).expect("valid x11 translation");
            assert_eq!(x11_binding_to_chord(&x11), Some(chord.clone()));
            let expanded = x11.lock_expanded_modifiers();
            assert_eq!(expanded[0], x11.modifiers);
            assert_eq!(expanded[1], x11.modifiers | X11_MOD_MOD2_NUMLOCK);
            assert_eq!(expanded[2], x11.modifiers | X11_MOD_LOCK);
            assert_eq!(
                expanded[3],
                x11.modifiers | X11_MOD_MOD2_NUMLOCK | X11_MOD_LOCK
            );
            // Round-trip ignores CapsLock/NumLock bits when parsing back.
            assert_eq!(
                x11_binding_to_chord(&X11KeyBinding {
                    keysym: x11.keysym,
                    modifiers: expanded[3],
                }),
                Some(chord)
            );
        }

        let ctrl_shift_m = GlobalHotkeyChord::new(GlobalHotkeyModifiers::CTRL_SHIFT, "m").unwrap();
        let x11 = chord_to_x11_binding(&ctrl_shift_m).unwrap();
        assert_eq!(x11.keysym, 0x006D);
        assert_eq!(x11.modifiers, X11_MOD_CONTROL | X11_MOD_SHIFT);
    }

    #[test]
    fn chord_to_win32_hotkey_norepeat_and_round_trip() {
        let samples = [
            GlobalHotkeyChord::new(GlobalHotkeyModifiers::CTRL_SHIFT, "m").unwrap(),
            GlobalHotkeyChord::new(GlobalHotkeyModifiers::CTRL_SHIFT, "d").unwrap(),
            GlobalHotkeyChord::new(GlobalHotkeyModifiers::CTRL_SHIFT, "s").unwrap(),
            GlobalHotkeyChord::new(GlobalHotkeyModifiers::NONE, "f13").unwrap(),
            GlobalHotkeyChord::new(GlobalHotkeyModifiers::ALT_SHIFT, "up").unwrap(),
            GlobalHotkeyChord::new(
                GlobalHotkeyModifiers {
                    control: false,
                    alt: true,
                    shift: false,
                    platform: true,
                },
                "space",
            )
            .unwrap(),
            GlobalHotkeyChord::new(GlobalHotkeyModifiers::CTRL, "[").unwrap(),
        ];

        for chord in samples {
            let win = chord_to_win32_hotkey(&chord).expect("valid win32 translation");
            assert_ne!(
                win.modifiers & WIN32_MOD_NOREPEAT,
                0,
                "MOD_NOREPEAT must always be set"
            );
            assert_eq!(win32_hotkey_to_chord(&win), Some(chord));
        }

        let ctrl_shift_m = GlobalHotkeyChord::new(GlobalHotkeyModifiers::CTRL_SHIFT, "m").unwrap();
        let win = chord_to_win32_hotkey(&ctrl_shift_m).unwrap();
        assert_eq!(win.vk, u32::from(b'M'));
        assert_eq!(
            win.modifiers,
            WIN32_MOD_CONTROL | WIN32_MOD_SHIFT | WIN32_MOD_NOREPEAT
        );
    }
}
