//! Settings Modal (`SPEC.md` §4.3, §4.4, §4.7 & §5.4).
//!
//! Fixed-geometry `780px × 560px` two-column layout:
//! `180px` left navigation rail (`General`, `Graphics & Encoding`, `Audio`, `Privacy & Cache`,
//! `Account`) + `flex_1` independently scrollable right content pane.

mod account_security_tab;
mod audio_tab;
mod general_tab;
mod graphics_tab;
mod keybindings_tab;
mod privacy_cache_tab;
#[cfg(test)]
mod tests;

use account_security_tab::{render_account_tab, render_security_tab};
use audio_tab::render_audio_tab;
#[allow(unused_imports)]
pub(crate) use audio_tab::vad_mode_for_toggle;
use general_tab::render_general_tab;
pub use general_tab::{compute_update_progress_ratio, format_update_bytes, format_update_eta};
use graphics_tab::render_graphics_encoding_tab;
use keybindings_tab::render_keybindings_tab;
use privacy_cache_tab::render_privacy_cache_section;

use std::path::{Path, PathBuf};

use gpui::{
    div, prelude::*, px, AnyElement, App, Context, Entity, FontWeight, MouseButton, SharedString,
    Window,
};
use ratrix_core::{CoreCommand, RecoveryStateKind, RecoveryStatusSnapshot};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    components::text_input::MonoTextInput,
    rtc_bridge::{RtcViewCommand, UiVoiceInputMode},
    shell::RatrixShell,
    style::{modal_scrim_bg, mono_modal_header, mono_rgb, mono_toggle_button},
};

const SETTINGS_MODAL_WIDTH: f32 = 780.0;
const SETTINGS_MODAL_HEIGHT: f32 = 560.0;
const SETTINGS_NAV_RAIL_WIDTH: f32 = 180.0;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    #[default]
    General,
    GraphicsEncoding,
    Audio,
    Keybindings,
    PrivacyCache,
    Account,
    Security,
}

impl SettingsTab {
    pub const ALL: [Self; 7] = [
        Self::General,
        Self::GraphicsEncoding,
        Self::Audio,
        Self::Keybindings,
        Self::PrivacyCache,
        Self::Account,
        Self::Security,
    ];

    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::GraphicsEncoding => "Graphics & Encoding",
            Self::Audio => "Audio",
            Self::Keybindings => "Keybindings",
            Self::PrivacyCache => "Privacy & Cache",
            Self::Account => "Account",
            Self::Security => "Security",
        }
    }

    /// Whether entering this tab lists encoder capabilities that need the host's deferred
    /// `libwebrtc` runtime encoder probe ([`crate::RtcViewCommand::ProbeRuntimeEncoders`]).
    #[inline]
    pub const fn needs_runtime_encoders(self) -> bool {
        matches!(self, Self::GraphicsEncoding)
    }
}

/// Monochrome status badge specification for 4S recovery & E2EE state cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryBadgeSpec {
    pub label: &'static str,
    pub emphasized: bool,
}

/// Maps [`RecoveryStateKind`] to a crisp monochrome badge label and emphasis flag.
#[inline]
pub const fn recovery_state_badge(kind: RecoveryStateKind) -> RecoveryBadgeSpec {
    match kind {
        RecoveryStateKind::Enabled => RecoveryBadgeSpec {
            label: "ENABLED",
            emphasized: true,
        },
        RecoveryStateKind::Incomplete => RecoveryBadgeSpec {
            label: "INCOMPLETE",
            emphasized: false,
        },
        RecoveryStateKind::Disabled => RecoveryBadgeSpec {
            label: "DISABLED",
            emphasized: false,
        },
        RecoveryStateKind::Unknown => RecoveryBadgeSpec {
            label: "UNKNOWN",
            emphasized: false,
        },
    }
}

/// Returns `true` when the recovery key input is non-empty and no recovery operation is in flight.
#[inline]
pub fn can_submit_recovery_key(input_text: &str, busy: bool) -> bool {
    !busy && !input_text.trim().is_empty()
}

/// Pure two-step confirmation state for resetting or enabling 4S secret storage recovery.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryResetConfirmState {
    pub armed: bool,
}

impl RecoveryResetConfirmState {
    pub fn arm(&mut self, busy: bool) -> bool {
        if busy {
            return false;
        }
        self.armed = true;
        true
    }

    pub fn cancel(&mut self) {
        self.armed = false;
    }

    pub fn confirm(&mut self, busy: bool) -> Option<CoreCommand> {
        if !self.armed || busy {
            return None;
        }
        self.armed = false;
        Some(CoreCommand::ResetRecoveryKey)
    }

    #[inline]
    pub const fn trigger_label(state: RecoveryStateKind) -> &'static str {
        match state {
            RecoveryStateKind::Disabled => "[ENABLE RECOVERY]",
            _ => "[RESET RECOVERY KEY]",
        }
    }

    #[inline]
    pub const fn confirm_label(state: RecoveryStateKind) -> &'static str {
        match state {
            RecoveryStateKind::Disabled => "[CONFIRM ENABLE]",
            _ => "[CONFIRM RESET]",
        }
    }
}

/// Validates the Settings → Security manual room key export form before dispatching.
pub fn validate_export_key_form(
    path: Option<&Path>,
    passphrase: &str,
    confirm: &str,
) -> Result<(), String> {
    let Some(p) = path else {
        return Err("Choose a destination file before exporting room keys.".to_owned());
    };
    if p.as_os_str().is_empty() {
        return Err("Choose a destination file before exporting room keys.".to_owned());
    }
    if passphrase.trim().is_empty() {
        return Err("Enter a non-empty passphrase to encrypt exported room keys.".to_owned());
    }
    if passphrase != confirm {
        return Err("Passphrase and confirmation passphrase do not match.".to_owned());
    }
    Ok(())
}

/// Validates the Settings → Security manual room key import form before dispatching.
pub fn validate_import_key_form(path: Option<&Path>, passphrase: &str) -> Result<(), String> {
    let Some(p) = path else {
        return Err("Choose a room key backup file to import.".to_owned());
    };
    if p.as_os_str().is_empty() {
        return Err("Choose a room key backup file to import.".to_owned());
    }
    if passphrase.trim().is_empty() {
        return Err("Enter the backup passphrase to decrypt room keys.".to_owned());
    }
    Ok(())
}

/// Interactive form state for Manual E2EE Room Key Export & Import in Settings → Security.
pub struct RoomKeyBackupFormState {
    pub export_path: Option<PathBuf>,
    pub export_passphrase_input: Entity<MonoTextInput>,
    pub export_confirm_input: Entity<MonoTextInput>,
    pub export_revealed: bool,
    pub import_path: Option<PathBuf>,
    pub import_passphrase_input: Entity<MonoTextInput>,
    pub import_revealed: bool,
    pub local_validation_error: Option<String>,
}

impl RoomKeyBackupFormState {
    pub fn new(cx: &mut Context<RatrixShell>) -> Self {
        Self {
            export_path: None,
            export_passphrase_input: cx
                .new(|cx| MonoTextInput::new("Export passphrase", true, true, cx)),
            export_confirm_input: cx
                .new(|cx| MonoTextInput::new("Confirm export passphrase", true, true, cx)),
            export_revealed: false,
            import_path: None,
            import_passphrase_input: cx
                .new(|cx| MonoTextInput::new("Backup file passphrase", true, true, cx)),
            import_revealed: false,
            local_validation_error: None,
        }
    }

    pub fn reset(&mut self, cx: &mut Context<RatrixShell>) {
        self.export_path = None;
        self.import_path = None;
        self.export_revealed = false;
        self.import_revealed = false;
        self.local_validation_error = None;
        self.export_passphrase_input.update(cx, |inp, cx| {
            inp.set_masked(true, cx);
            inp.clear(cx);
        });
        self.export_confirm_input.update(cx, |inp, cx| {
            inp.set_masked(true, cx);
            inp.clear(cx);
        });
        self.import_passphrase_input.update(cx, |inp, cx| {
            inp.set_masked(true, cx);
            inp.clear(cx);
        });
    }
}

/// Pure UI specification for the guided SAS emoji verification fallback in Settings → Security.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecuritySasFallbackSpec {
    pub prominent: bool,
    pub show_in_error_banner: bool,
    pub button_label: &'static str,
    pub description: &'static str,
    pub command: Option<CoreCommand>,
}

/// Computes the SAS emoji verification action and prominence from current account + recovery state.
pub fn security_sas_fallback_spec(
    own_user_id: Option<&str>,
    status: &RecoveryStatusSnapshot,
) -> SecuritySasFallbackSpec {
    let has_error = status
        .last_error
        .as_deref()
        .is_some_and(|err| !err.trim().is_empty());
    let unverified = !status.is_current_device_verified || !status.is_cross_signing_ready;
    let prominent = unverified || has_error;
    let command = own_user_id
        .map(str::trim)
        .filter(|uid| !uid.is_empty())
        .map(|uid| CoreCommand::RequestDeviceVerification {
            user_id: uid.to_owned(),
            device_id: String::new(),
        });
    let show_in_error_banner = has_error && command.is_some();
    let description = if has_error {
        "If your recovery key is out of date or mismatched, verify this session using matching emojis from Element Web or another already-verified device instead of resetting your key."
    } else if unverified {
        "Have Element Web or another verified session open? Compare 7 emojis to verify this device and sync cross-signing without needing your 4S recovery key."
    } else {
        "This device is verified. You can still start an interactive emoji check to verify another session on your account."
    };

    SecuritySasFallbackSpec {
        prominent,
        show_in_error_banner,
        button_label: "Verify with Another Device (Emoji)",
        description,
        command,
    }
}

pub fn render_settings_modal(shell: &mut RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let active_tab = shell.settings_tab;
    let is_logged_in = shell.state().auth.session().is_some();
    let cache_settings = shell.state().cache;
    let cache_stats = shell.state().cache_stats;

    let tab_buttons: Vec<AnyElement> = SettingsTab::ALL
        .into_iter()
        .filter(|tab| !matches!(tab, SettingsTab::Account | SettingsTab::Security) || is_logged_in)
        .map(|tab| {
            let active = tab == active_tab;
            render_settings_tab_item(
                SharedString::from(format!("settings-tab-{:?}", tab)),
                tab.label(),
                active,
                cx.listener(move |this, _, window, cx| {
                    if this.settings_tab == SettingsTab::Audio
                        && tab != SettingsTab::Audio
                        && (this.mic_meter().testing_idle_mic || this.rtc_state().local_testing_mic)
                    {
                        this.dispatch_rtc(RtcViewCommand::SetIdleMicTest(false));
                    }
                    if this.settings_tab == SettingsTab::Account && tab != SettingsTab::Account {
                        this.account_settings_form.cancel_device_revoke(cx);
                    }
                    if this.settings_tab == SettingsTab::Security && tab != SettingsTab::Security {
                        this.recovery_reset_confirm.cancel();
                        this.room_key_backup_form.reset(cx);
                        this.dispatch(CoreCommand::ClearRoomKeyBackupStatus);
                    }
                    if this.settings_tab == SettingsTab::Keybindings
                        && tab != SettingsTab::Keybindings
                    {
                        this.cancel_keybind_recording(cx);
                    }
                    this.settings_tab = tab;
                    this.sync_mic_meter_streaming();
                    if tab == SettingsTab::Account {
                        this.on_enter_account_settings_tab(cx);
                    } else if tab == SettingsTab::Security {
                        this.on_enter_security_settings_tab(cx);
                    } else if tab == SettingsTab::GraphicsEncoding {
                        this.refresh_active_renderer(window);
                    }
                    this.on_enter_settings_tab_runtime_encoders(tab);
                    if tab == SettingsTab::Audio {
                        this.dispatch_rtc(RtcViewCommand::RefreshAudioDevices);
                        if matches!(
                            this.rtc_state().voice_input_mode,
                            UiVoiceInputMode::PushToTalk { .. }
                        ) {
                            this.ptt_shortcut_input
                                .update(cx, |input, cx| input.focus(window, cx));
                        }
                    }
                    cx.notify();
                }),
            )
        })
        .collect();

    let tab_body = match active_tab {
        SettingsTab::General => render_general_tab(shell, cx),
        SettingsTab::GraphicsEncoding => render_graphics_encoding_tab(shell, cx),
        SettingsTab::Audio => render_audio_tab(shell, cx),
        SettingsTab::Keybindings => render_keybindings_tab(shell, cx),
        SettingsTab::PrivacyCache => render_privacy_cache_section(cache_settings, cache_stats, cx),
        SettingsTab::Account => render_account_tab(shell, cx),
        SettingsTab::Security => render_security_tab(shell, cx),
    };

    div()
        .id("settings-modal-backdrop")
        .occlude()
        .absolute()
        .inset_0()
        .bg(modal_scrim_bg())
        .flex()
        .items_center()
        .justify_center()
        .p(px(spacing::SPACE_6))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                this.close_modal(window, cx);
            }),
        )
        .child(
            div()
                .id("settings-modal-panel")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        if this.keybind_recorder.is_recording() {
                            this.cancel_keybind_recording(cx);
                        }
                    }),
                )
                .w(px(SETTINGS_MODAL_WIDTH))
                .h(px(SETTINGS_MODAL_HEIGHT))
                .max_w_full()
                .max_h_full()
                .overflow_hidden()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .flex_col()
                // Fixed Modal Header
                .child(div().flex_shrink_0().child(mono_modal_header(
                    "Settings",
                    "settings-close-btn",
                    cx.listener(|this, _, window, cx| {
                        this.close_modal(window, cx);
                    }),
                )))
                // Fixed Two-Column Body: 180px Left Navigation Rail + Scrollable Content Pane
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .child(
                            div()
                                .id("settings-nav-rail")
                                .w(px(SETTINGS_NAV_RAIL_WIDTH))
                                .flex_shrink_0()
                                .h_full()
                                .bg(mono_rgb(palette::BG_BASE))
                                .border_r_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .py(px(spacing::SPACE_2))
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_MICRO))
                                .children(tab_buttons),
                        )
                        .child(
                            div()
                                .id("settings-content-scroll")
                                .flex_1()
                                .min_w_0()
                                .min_h_0()
                                .h_full()
                                .overflow_y_scroll()
                                .p(px(spacing::SPACE_4))
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_4))
                                .child(tab_body),
                        ),
                ),
        )
        .into_any_element()
}

fn render_settings_tab_item(
    id: SharedString,
    label: &'static str,
    active: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .cursor_pointer()
        .w_full()
        .py(px(spacing::SPACE_2))
        .pr(px(spacing::SPACE_3))
        .pl(px(if active {
            spacing::SPACE_3 - 2.0
        } else {
            spacing::SPACE_3
        }))
        .bg(mono_rgb(if active {
            palette::BG_HOVER
        } else {
            palette::BG_BASE
        }))
        .when(active, |el| {
            el.border_l_2()
                .border_color(mono_rgb(palette::BORDER_BRIGHT))
        })
        .when(!active, |el| {
            el.hover(|s| {
                s.bg(mono_rgb(palette::BG_HOVER))
                    .text_color(mono_rgb(palette::PURE_WHITE))
            })
        })
        .text_color(mono_rgb(if active {
            palette::PURE_WHITE
        } else {
            palette::TEXT_SECONDARY
        }))
        .on_click(on_click)
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_XS))
                .font_weight(if active {
                    FontWeight::BOLD
                } else {
                    FontWeight::MEDIUM
                })
                .child(label),
        )
        .into_any_element()
}

pub(super) fn render_system_toggle_card(
    id: &'static str,
    title: &'static str,
    enabled: bool,
    on_description: &'static str,
    off_description: &'static str,
    toggle_cmd: CoreCommand,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let toggle_label = if enabled { "On" } else { "Off" };
    let on_text_color = if enabled {
        palette::TEXT_PRIMARY
    } else {
        palette::TEXT_MUTED
    };
    let off_text_color = if !enabled {
        palette::TEXT_PRIMARY
    } else {
        palette::TEXT_MUTED
    };

    div()
        .py(px(spacing::SPACE_3))
        .border_b_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_2))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_SM))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(title),
                )
                .child(
                    mono_toggle_button(id, toggle_label, enabled).on_click(cx.listener(
                        move |this, _, _, _| {
                            this.dispatch(toggle_cmd.clone());
                        },
                    )),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(render_on_off_description_row(
                    "On",
                    on_description,
                    on_text_color,
                ))
                .child(render_on_off_description_row(
                    "Off",
                    off_description,
                    off_text_color,
                )),
        )
        .into_any_element()
}

pub(super) fn render_on_off_description_row(
    label: &'static str,
    description: &'static str,
    text_color: ratrix_theme::MonoColor,
) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(spacing::SPACE_2))
        .child(
            div()
                .w(px(28.0))
                .flex_shrink_0()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_XS))
                .font_weight(FontWeight::BOLD)
                .text_color(mono_rgb(text_color))
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .font_family(typography::FONT_UI_SANS)
                .text_size(px(typography::TEXT_SM))
                .text_color(mono_rgb(text_color))
                .child(description),
        )
        .into_any_element()
}
