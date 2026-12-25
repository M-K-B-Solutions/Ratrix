//! Settings Modal (`SPEC.md` §4.3, §4.4, §4.7 & §5.4).
//!
//! Fixed-geometry `780px × 560px` two-column layout:
//! `180px` left navigation rail (`General`, `Graphics & Encoding`, `Audio`, `Privacy & Cache`,
//! `Account`) + `flex_1` independently scrollable right content pane.

use gpui::{
    div, prelude::*, px, AnyElement, App, ClipboardItem, Context, FontWeight, MouseButton,
    SharedString, Window,
};
use ratrix_core::{
    CacheSettings, CoreCommand, LayoutMode, PrivateCacheMode, RecoveryStateKind,
    RecoveryStatusSnapshot, SystemSettings, PUBLIC_CACHE_PRESETS_MB,
};
use ratrix_theme::{palette, semantic, spacing, typography, SemanticHue};

use crate::{
    components::mono_slider::{render_mono_slider_bar, MonoSliderConfig},
    desktop_bridge::DesktopCommand,
    rtc_bridge::{
        dbfs_to_meter_fraction, filter_visible_audio_devices, format_ui_gpu_display_name,
        should_warn_double_noise_suppression, should_warn_dummy_output, RtcViewCommand,
        UiAudioDeviceInfo, UiEncoderBackend, UiPttConfig, UiRtcState, UiVoiceInputMode,
        UiVoiceProfile,
    },
    shell::{RatrixShell, UpdateDownloadStage, UpdateUiCommand},
    style::{
        modal_scrim_bg, mono_cta_button, mono_disabled_button, mono_framed_action_button,
        mono_ghost_button, mono_hairline_h, mono_modal_header, mono_rgb, mono_section_overline,
        mono_toggle_button, semantic_badge, semantic_danger_button, semantic_rgb,
    },
    timeline_state::format_byte_size,
    views::account_settings::{
        render_account_devices_section, render_account_profile_section,
        render_ignored_users_section,
    },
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
    PrivacyCache,
    Account,
    Security,
}

impl SettingsTab {
    pub const ALL: [Self; 6] = [
        Self::General,
        Self::GraphicsEncoding,
        Self::Audio,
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

pub fn render_settings_modal(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let state = shell.state();
    let active_tab = shell.settings_tab;
    let is_logged_in = state.auth.session().is_some();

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
                    }
                    this.settings_tab = tab;
                    this.sync_mic_meter_streaming();
                    if tab == SettingsTab::Account {
                        this.on_enter_account_settings_tab(cx);
                    } else if tab == SettingsTab::Security {
                        this.on_enter_security_settings_tab(cx);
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
        SettingsTab::PrivacyCache => {
            render_privacy_cache_section(state.cache, state.cache_stats, cx)
        }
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
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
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

fn render_general_tab(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let state = shell.state();
    let current_layout = state.layout;
    let tray_enabled = state.system.minimize_to_tray_on_close;
    let notifications_enabled = state.system.desktop_notifications;
    let tray_available = shell.tray_available();

    let layout_cards: Vec<AnyElement> = LayoutMode::ALL
        .into_iter()
        .map(|mode| {
            let is_selected = mode == current_layout;
            let status_badge = if is_selected {
                format!("Active · {}", mode.code())
            } else {
                format!("Layout {}", mode.code())
            };

            div()
                .id(SharedString::from(format!(
                    "settings-layout-{}",
                    mode.code()
                )))
                .cursor_pointer()
                .py(px(spacing::SPACE_2))
                .pr(px(spacing::SPACE_3))
                .pl(px(if is_selected {
                    spacing::SPACE_3 - 2.0
                } else {
                    spacing::SPACE_3
                }))
                .bg(mono_rgb(if is_selected {
                    palette::BG_HOVER
                } else {
                    palette::BG_ELEVATED
                }))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .when(is_selected, |el| {
                    el.border_l_2()
                        .border_color(mono_rgb(palette::BORDER_BRIGHT))
                })
                .when(!is_selected, |el| {
                    el.hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                })
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_MICRO))
                .on_click(cx.listener(move |this, _, _, _| {
                    this.dispatch(CoreCommand::SetLayout(mode));
                }))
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
                                .child(mode.title()),
                        )
                        .child(
                            div()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_MICRO))
                                .bg(mono_rgb(if is_selected {
                                    palette::PURE_WHITE
                                } else {
                                    palette::BG_BASE
                                }))
                                .text_color(mono_rgb(if is_selected {
                                    palette::INVERT_FG
                                } else {
                                    palette::TEXT_SECONDARY
                                }))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .child(SharedString::from(status_badge)),
                        ),
                )
                .child(
                    div()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_SM))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child(mode.description()),
                )
                .into_any_element()
        })
        .collect();

    let tray_toggle_row = render_system_toggle_card(
        "settings-toggle-tray",
        "Minimize to System Tray on Close",
        tray_enabled,
        SystemSettings::TRAY_ON_DESCRIPTION,
        SystemSettings::TRAY_OFF_DESCRIPTION,
        CoreCommand::SetMinimizeToTray(!tray_enabled),
        cx,
    );

    let notifications_toggle_row = render_system_toggle_card(
        "settings-toggle-notifications",
        "Desktop Notifications",
        notifications_enabled,
        SystemSettings::NOTIFICATIONS_ON_DESCRIPTION,
        SystemSettings::NOTIFICATIONS_OFF_DESCRIPTION,
        CoreCommand::SetDesktopNotifications(!notifications_enabled),
        cx,
    );

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_4))
        .child(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .pb(px(spacing::SPACE_2))
                        .child(mono_section_overline("Window Layout (A / B / C)")),
                )
                .children(layout_cards),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .pb(px(spacing::SPACE_2))
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(mono_section_overline("System Behavior"))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(if tray_available {
                                    palette::TEXT_SECONDARY
                                } else {
                                    palette::TEXT_MUTED
                                }))
                                .child(if tray_available {
                                    "Tray Host Ready"
                                } else {
                                    "Tray Host Unavailable"
                                }),
                        ),
                )
                .child(tray_toggle_row)
                .child(notifications_toggle_row),
        )
        .child(render_updates_about_section(shell, cx))
        .child(render_diagnostics_section(shell, cx))
        .into_any_element()
}

fn render_diagnostics_section(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let log_path = shell.diagnostic_log_path.clone();
    let copied = shell.copied_feedback_key.as_deref() == Some("diagnostic-log-path");
    let path_label = log_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "Session log file unavailable (stdout only)".to_owned());

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_2))
        .child(mono_section_overline("Diagnostics"))
        .child(
            div()
                .p(px(spacing::SPACE_3))
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_3))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_MICRO))
                        .min_w_0()
                        .flex_1()
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_SM))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child("Session Diagnostic Log"),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .overflow_hidden()
                                .child(SharedString::from(path_label)),
                        ),
                )
                .when_some(log_path, |row, path| {
                    let log_dir = path.parent().unwrap_or(&path).to_path_buf();
                    let path_for_copy = path.display().to_string();
                    row.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(spacing::SPACE_2))
                            .flex_shrink_0()
                            .child(
                                mono_framed_action_button(
                                    "settings-open-logs-folder-btn",
                                    "Open Logs Folder",
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, _| {
                                        this.dispatch_desktop(DesktopCommand::OpenPath {
                                            path: log_dir.clone(),
                                        });
                                    },
                                )),
                            )
                            .child(
                                mono_ghost_button(
                                    "settings-copy-log-path-btn",
                                    if copied { "Copied" } else { "Copy Log Path" },
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.copy_to_clipboard_with_feedback(
                                            "diagnostic-log-path".to_owned(),
                                            path_for_copy.clone(),
                                            cx,
                                        );
                                    },
                                )),
                            ),
                    )
                }),
        )
        .into_any_element()
}

/// Formats a byte count for monochrome in-app updater progress display.
pub fn format_update_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Formats an estimated remaining time in seconds as `MM:SS` or `HH:MM:SS`.
pub fn format_update_eta(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Returns a clamped `0.0..=1.0` fill ratio for the monochrome update progress bar.
pub fn compute_update_progress_ratio(downloaded: u64, total: Option<u64>) -> f32 {
    match total {
        Some(t) if t > 0 => (downloaded as f64 / t as f64).clamp(0.0, 1.0) as f32,
        _ => 0.0,
    }
}

fn render_updates_about_section(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let upd = shell.update_status().clone();
    let auto_check = upd.auto_check_updates;
    let checking = upd.checking;
    let avail = upd.available_version.clone();
    let in_app = upd.supports_in_app_download;
    let stage = upd.download_stage.clone();
    let release_url = upd.release_url.clone().or_else(|| {
        avail
            .as_ref()
            .map(|v| format!("https://github.com/M-K-B-Solutions/Ratrix/releases/tag/{v}"))
    });
    let status_line = if checking {
        "Checking GitHub Releases...".to_owned()
    } else if let Some(ref ver) = avail {
        format!("Update available: {ver}")
    } else if let Some(ref err) = upd.last_check_error {
        err.clone()
    } else {
        format!("Up to date (v{})", upd.current_version)
    };
    let subtitle_line = if in_app {
        "Signed in-app update via GitHub Releases (Ed25519 + SHA-256)".to_owned()
    } else {
        format!("Update command: {}", upd.update_command)
    };
    let stage_busy = matches!(
        stage,
        UpdateDownloadStage::FetchingManifest
            | UpdateDownloadStage::Downloading { .. }
            | UpdateDownloadStage::VerifyingSignature
            | UpdateDownloadStage::VerifyingChecksum
            | UpdateDownloadStage::Applying
    );

    let stage_detail = if in_app {
        match &stage {
            UpdateDownloadStage::Idle => None,
            UpdateDownloadStage::FetchingManifest
            | UpdateDownloadStage::Downloading { .. }
            | UpdateDownloadStage::VerifyingSignature
            | UpdateDownloadStage::VerifyingChecksum => {
                let (label, metrics, ratio) = match &stage {
                    UpdateDownloadStage::FetchingManifest => {
                        ("Fetching signed manifest...".to_owned(), String::new(), 0.0)
                    }
                    UpdateDownloadStage::Downloading {
                        asset_name,
                        downloaded_bytes,
                        total_bytes,
                        bytes_per_sec,
                        eta_secs,
                    } => {
                        let ratio = compute_update_progress_ratio(*downloaded_bytes, *total_bytes);
                        let mut parts = Vec::new();
                        if let Some(total) = total_bytes.filter(|&t| t > 0) {
                            parts.push(format!("{:.1}%", ratio * 100.0));
                            parts.push(format!(
                                "{} / {}",
                                format_update_bytes(*downloaded_bytes),
                                format_update_bytes(total)
                            ));
                        } else {
                            parts.push(format_update_bytes(*downloaded_bytes));
                        }
                        if let Some(bps) = bytes_per_sec.filter(|&s| s > 0) {
                            parts.push(format!("{}/s", format_update_bytes(bps)));
                        }
                        if let Some(eta) = eta_secs {
                            parts.push(format!("ETA {}", format_update_eta(*eta)));
                        }
                        (
                            format!("Downloading {asset_name}..."),
                            parts.join(" · "),
                            ratio,
                        )
                    }
                    UpdateDownloadStage::VerifyingSignature => (
                        "Verifying Ed25519 signature...".to_owned(),
                        String::new(),
                        0.0,
                    ),
                    UpdateDownloadStage::VerifyingChecksum => (
                        "Verifying SHA-256 checksum...".to_owned(),
                        String::new(),
                        1.0,
                    ),
                    _ => unreachable!(),
                };
                Some(
                    div()
                        .pt(px(spacing::SPACE_2))
                        .border_t_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .overflow_hidden()
                                        .child(SharedString::from(label)),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                        .flex_shrink_0()
                                        .child(SharedString::from(metrics)),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(8.0))
                                .bg(mono_rgb(palette::BG_VOID))
                                .border_1()
                                .border_color(mono_rgb(palette::BORDER_STRONG))
                                .child(
                                    div()
                                        .h_full()
                                        .w(gpui::relative(ratio))
                                        .bg(mono_rgb(palette::PURE_WHITE)),
                                ),
                        )
                        .child(div().flex().justify_end().child(
                            mono_ghost_button("settings-update-cancel-btn", "[CANCEL]").on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.send_update_command(UpdateUiCommand::CancelInAppDownload);
                                    cx.notify();
                                }),
                            ),
                        ))
                        .into_any_element(),
                )
            }
            UpdateDownloadStage::ReadyToApply {
                asset_name,
                verified_sha256_prefix,
                action_label,
            } => {
                let action_text = action_label.clone();
                Some(
                    div()
                        .pt(px(spacing::SPACE_2))
                        .border_t_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_2))
                                .min_w_0()
                                .flex_1()
                                .child(semantic_badge(
                                    "[VERIFIED · ED25519 + SHA-256]",
                                    SemanticHue::Ok,
                                ))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                        .overflow_hidden()
                                        .child(SharedString::from(format!(
                                            "{asset_name} · sha256:{verified_sha256_prefix}..."
                                        ))),
                                ),
                        )
                        .child(
                            mono_cta_button("settings-update-apply-btn", action_text, true)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.send_update_command(
                                        UpdateUiCommand::ApplyDownloadedUpdate,
                                    );
                                    cx.notify();
                                })),
                        )
                        .into_any_element(),
                )
            }
            UpdateDownloadStage::Applying => Some(
                div()
                    .pt(px(spacing::SPACE_2))
                    .border_t_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .child("Applying verified update..."),
                    )
                    .child(mono_disabled_button(
                        "settings-update-applying-btn",
                        "[APPLYING...]",
                    ))
                    .into_any_element(),
            ),
            UpdateDownloadStage::Failed { message } => Some(
                div()
                    .p(px(spacing::SPACE_2))
                    .bg(semantic_rgb(semantic::DANGER_BG))
                    .border_1()
                    .border_color(semantic_rgb(semantic::DANGER_BORDER))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(semantic_rgb(semantic::DANGER_FG))
                            .min_w_0()
                            .flex_1()
                            .child(SharedString::from(message.clone())),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(spacing::SPACE_2))
                            .flex_shrink_0()
                            .child(
                                mono_framed_action_button("settings-update-retry-btn", "[RETRY]")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.send_update_command(
                                            UpdateUiCommand::StartInAppDownload,
                                        );
                                        cx.notify();
                                    })),
                            )
                            .when_some(release_url.clone(), |row, url| {
                                row.child(
                                    mono_ghost_button(
                                        "settings-update-fail-notes-btn",
                                        "[RELEASE NOTES]",
                                    )
                                    .on_click(
                                        move |_, _, cx| {
                                            cx.open_url(&url);
                                        },
                                    ),
                                )
                            }),
                    )
                    .into_any_element(),
            ),
        }
    } else {
        None
    };

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_2))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(mono_section_overline("Updates & About"))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child(SharedString::from(format!(
                            "v{} · {}",
                            upd.current_version, upd.install_method_label
                        ))),
                ),
        )
        .child(
            div()
                .p(px(spacing::SPACE_3))
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_3))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_MICRO))
                        .min_w_0()
                        .flex_1()
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_SM))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child("Automatic Update Check"),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_UI_SANS)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child(if auto_check {
                                    "ON: Checks GitHub Releases at most once every 24h (ETag-cached)."
                                } else {
                                    "OFF: Background update checks disabled; check manually below."
                                }),
                        ),
                )
                .child(
                    mono_toggle_button(
                        "settings-toggle-auto-updates",
                        if auto_check { "ON" } else { "OFF" },
                        auto_check,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.send_update_command(UpdateUiCommand::SetAutoCheck(!auto_check));
                        cx.notify();
                    })),
                ),
        )
        .child(
            div()
                .p(px(spacing::SPACE_3))
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing::SPACE_3))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_MICRO))
                                .min_w_0()
                                .flex_1()
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(if avail.is_some() {
                                            palette::PURE_WHITE
                                        } else {
                                            palette::TEXT_PRIMARY
                                        }))
                                        .child(SharedString::from(status_line)),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .overflow_hidden()
                                        .child(SharedString::from(subtitle_line)),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_2))
                                .flex_shrink_0()
                                .child(
                                    mono_framed_action_button(
                                        "settings-check-updates-btn",
                                        if checking {
                                            "Checking..."
                                        } else {
                                            "[CHECK FOR UPDATES NOW]"
                                        },
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if !checking && !stage_busy {
                                            this.send_update_command(UpdateUiCommand::CheckNow);
                                            cx.notify();
                                        }
                                    })),
                                )
                                .when_some(avail, |row, _| {
                                    let show_primary = !in_app
                                        || matches!(stage, UpdateDownloadStage::Idle);
                                    row.when(show_primary, |row| {
                                        row.child(
                                            mono_cta_button(
                                                "settings-update-now-btn",
                                                if in_app {
                                                    "[DOWNLOAD UPDATE]"
                                                } else {
                                                    "[UPDATE]"
                                                },
                                                true,
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if this.update_status().supports_in_app_download {
                                                    this.send_update_command(
                                                        UpdateUiCommand::StartInAppDownload,
                                                    );
                                                    cx.notify();
                                                } else {
                                                    this.trigger_update_action(cx);
                                                }
                                            })),
                                        )
                                    })
                                    .when_some(release_url, |row, url| {
                                        row.when(!in_app || matches!(stage, UpdateDownloadStage::Idle), |row| {
                                            row.child(
                                                mono_ghost_button(
                                                    "settings-update-notes-btn",
                                                    "[RELEASE NOTES]",
                                                )
                                                .on_click(move |_, _, cx| {
                                                    cx.open_url(&url);
                                                }),
                                            )
                                        })
                                    })
                                }),
                        ),
                )
                .children(stage_detail),
        )
        .into_any_element()
}

fn render_graphics_encoding_tab(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let rtc = shell.rtc_state();
    let prefs = &rtc.graphics_prefs;
    let available_encoders = rtc.hardware.available_encoders();
    let restart_needed = prefs.restart_required();

    let auto_gpu_selected = prefs.selected_ui_gpu_id.is_none();
    let default_enc = prefs.default_encoder_backend;
    let prompt_done = prefs.gpu_prompt_completed;

    let mut gpu_cards: Vec<AnyElement> = vec![render_gpu_choice_card(
        "settings-gpu-auto".to_owned(),
        "Auto · OS Default Adapter".to_owned(),
        "Uses your OS / Vulkan / DXGI default graphics adapter without forcing a device override."
            .to_owned(),
        None,
        auto_gpu_selected,
        prefs.active_startup_ui_gpu_id.is_none(),
        None,
        None,
        default_enc,
        prompt_done,
        cx,
    )];

    for gpu in &rtc.hardware.gpus {
        let is_selected = prefs.selected_ui_gpu_id.as_deref() == Some(gpu.id.as_str());
        let is_active_now = prefs.active_startup_ui_gpu_id.as_deref() == Some(gpu.id.as_str());
        let vram = gpu
            .dedicated_vram_mb
            .map(|mb| format!(" · {mb} MB VRAM"))
            .unwrap_or_default();
        let drv = gpu
            .driver_name
            .as_deref()
            .map(|d| format!(" · Driver: {d}"))
            .unwrap_or_default();
        let meta = Some(format!(
            "PCI {:04x}:{:04x}{vram}{drv}",
            gpu.vendor_id, gpu.device_id
        ));

        gpu_cards.push(render_gpu_choice_card(
            format!("settings-gpu-{}", gpu.id),
            format!(
                "{} · {}",
                gpu.class.tag(),
                format_ui_gpu_display_name(gpu.vendor, &gpu.name)
            ),
            gpu.tradeoff_description.clone(),
            meta,
            is_selected,
            is_active_now,
            Some(gpu.id.clone()),
            Some(gpu.device_id),
            default_enc,
            prompt_done,
            cx,
        ));
    }

    let sel_gpu_id = prefs.selected_ui_gpu_id.clone();
    let sel_gpu_dev = prefs.selected_ui_gpu_device_id;
    let auto_enc_selected = prefs.default_encoder_backend.is_none();
    let auto_codec_list = rtc
        .hardware
        .selectable_codecs()
        .into_iter()
        .map(|c| c.label())
        .collect::<Vec<_>>()
        .join(" / ");
    let auto_codec_summary = if auto_codec_list.is_empty() {
        "H.264 / VP8 / VP9".to_owned()
    } else {
        auto_codec_list
    };

    let mut encoder_cards: Vec<AnyElement> = vec![render_default_encoder_card(
        "settings-enc-auto".to_owned(),
        "Auto · Best Available Hardware".to_owned(),
        auto_codec_summary,
        "Automatically selects the highest-priority local hardware encoder compatible with each screenshare codec.".to_owned(),
        auto_enc_selected,
        sel_gpu_id.clone(),
        sel_gpu_dev,
        None,
        prompt_done,
        cx,
    )];

    for enc in available_encoders {
        let codecs = enc
            .supported_codecs
            .iter()
            .map(|c| c.label())
            .collect::<Vec<_>>()
            .join(" / ");
        let tag = if enc.is_hardware { "HW" } else { "SW" };
        encoder_cards.push(render_default_encoder_card(
            format!("settings-enc-{:?}", enc.backend),
            format!("{tag} · {}", enc.display_name),
            codecs,
            enc.vram_fps_tradeoff.clone(),
            prefs.default_encoder_backend == Some(enc.backend),
            sel_gpu_id.clone(),
            sel_gpu_dev,
            Some(enc.backend),
            prompt_done,
            cx,
        ));
    }

    let auto_watch = shell.rtc_state().auto_watch_screenshares;
    let auto_watch_row = div()
        .id("settings-auto-watch-screenshares-toggle")
        .cursor_pointer()
        .px(px(spacing::SPACE_3))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(palette::BG_BASE))
        .border_1()
        .border_color(mono_rgb(if auto_watch {
            palette::PURE_WHITE
        } else {
            palette::BORDER_SUBTLE
        }))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spacing::SPACE_3))
        .hover(|s| s.border_color(mono_rgb(palette::BORDER_BRIGHT)))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.dispatch_rtc(RtcViewCommand::SetAutoWatchScreenshares(!auto_watch));
            cx.notify();
        }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex_shrink_0()
                        .w(px(14.0))
                        .h(px(14.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .border_1()
                        .border_color(mono_rgb(if auto_watch {
                            palette::PURE_WHITE
                        } else {
                            palette::BORDER_STRONG
                        }))
                        .bg(mono_rgb(if auto_watch {
                            palette::PURE_WHITE
                        } else {
                            palette::BG_VOID
                        }))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::INVERT_FG))
                        .when(auto_watch, |box_el| box_el.child("x")),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .font_family(typography::FONT_UI_SANS)
                                .text_size(px(typography::TEXT_SM))
                                .text_color(mono_rgb(if auto_watch {
                                    palette::PURE_WHITE
                                } else {
                                    palette::TEXT_SECONDARY
                                }))
                                .child("Auto-watch incoming screenshares"),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child("When off, incoming video and stream audio stay unsubscribed until you click Watch Stream."),
                        ),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .whitespace_nowrap()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_2XS))
                .font_weight(FontWeight::BOLD)
                .text_color(mono_rgb(if auto_watch {
                    palette::PURE_WHITE
                } else {
                    palette::TEXT_MUTED
                }))
                .child(if auto_watch { "[ON]" } else { "[OFF]" }),
        );

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_4))
        .child(
            div()
                .flex()
                .flex_col()
                .child(div().pb(px(spacing::SPACE_2)).child(mono_section_overline(
                    "UI Renderer GPU (Applied on Startup)",
                )))
                .when(restart_needed, |col| {
                    col.child(
                        div()
                            .mb(px(spacing::SPACE_2))
                            .p(px(spacing::SPACE_2))
                            .bg(mono_rgb(palette::PURE_WHITE))
                            .text_color(mono_rgb(palette::INVERT_FG))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .font_weight(FontWeight::BOLD)
                            .child("Restart Ratrix to apply the selected UI renderer GPU"),
                    )
                })
                .children(gpu_cards),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .child(div().pb(px(spacing::SPACE_2)).child(mono_section_overline(
                    "Default Screenshare Encoder (Host Probed)",
                )))
                .children(encoder_cards),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .pb(px(spacing::SPACE_2))
                        .child(mono_section_overline("Incoming Screenshares")),
                )
                .child(auto_watch_row),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_gpu_choice_card(
    id: String,
    title: String,
    description: String,
    meta: Option<String>,
    is_selected: bool,
    is_active_now: bool,
    gpu_id: Option<String>,
    gpu_device_id: Option<u32>,
    default_encoder: Option<UiEncoderBackend>,
    prompt_done: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    div()
        .id(SharedString::from(id))
        .cursor_pointer()
        .py(px(spacing::SPACE_2))
        .pr(px(spacing::SPACE_3))
        .pl(px(if is_selected {
            spacing::SPACE_3 - 2.0
        } else {
            spacing::SPACE_3
        }))
        .bg(mono_rgb(if is_selected {
            palette::BG_HOVER
        } else {
            palette::BG_ELEVATED
        }))
        .border_b_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .when(is_selected, |el| {
            el.border_l_2()
                .border_color(mono_rgb(palette::BORDER_BRIGHT))
        })
        .when(!is_selected, |el| {
            el.hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
        })
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_MICRO))
        .on_click(cx.listener(move |this, _, _, _| {
            this.dispatch_rtc(RtcViewCommand::SaveGraphicsPreferences {
                ui_gpu_id: gpu_id.clone(),
                ui_gpu_device_id: gpu_device_id,
                default_encoder,
                mark_prompt_completed: prompt_done,
            });
        }))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_SM))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(SharedString::from(title)),
                )
                .child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .when(is_active_now, |row| {
                            row.child(
                                div()
                                    .px(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BG_BASE))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                    .child("Active"),
                            )
                        })
                        .child(
                            div()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_MICRO))
                                .bg(mono_rgb(if is_selected {
                                    palette::PURE_WHITE
                                } else {
                                    palette::BG_BASE
                                }))
                                .text_color(mono_rgb(if is_selected {
                                    palette::INVERT_FG
                                } else {
                                    palette::TEXT_SECONDARY
                                }))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .child(if is_selected { "Saved" } else { "Select" }),
                        ),
                ),
        )
        .when_some(meta, |col, m| {
            col.child(
                div()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child(SharedString::from(m)),
            )
        })
        .child(
            div()
                .font_family(typography::FONT_UI_SANS)
                .text_size(px(typography::TEXT_SM))
                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                .child(SharedString::from(description)),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_default_encoder_card(
    id: String,
    title: String,
    codecs: String,
    tradeoff: String,
    is_selected: bool,
    selected_gpu_id: Option<String>,
    selected_gpu_device_id: Option<u32>,
    backend: Option<UiEncoderBackend>,
    prompt_done: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    div()
        .id(SharedString::from(id))
        .cursor_pointer()
        .py(px(spacing::SPACE_2))
        .pr(px(spacing::SPACE_3))
        .pl(px(if is_selected {
            spacing::SPACE_3 - 2.0
        } else {
            spacing::SPACE_3
        }))
        .bg(mono_rgb(if is_selected {
            palette::BG_HOVER
        } else {
            palette::BG_ELEVATED
        }))
        .border_b_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .when(is_selected, |el| {
            el.border_l_2()
                .border_color(mono_rgb(palette::BORDER_BRIGHT))
        })
        .when(!is_selected, |el| {
            el.hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
        })
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_MICRO))
        .on_click(cx.listener(move |this, _, _, _| {
            this.encoder_rack_form.draft.preferred_backend = backend;
            this.dispatch_rtc(RtcViewCommand::SaveGraphicsPreferences {
                ui_gpu_id: selected_gpu_id.clone(),
                ui_gpu_device_id: selected_gpu_device_id,
                default_encoder: backend,
                mark_prompt_completed: prompt_done,
            });
        }))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_SM))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(SharedString::from(title)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(if is_selected {
                            palette::PURE_WHITE
                        } else {
                            palette::TEXT_MUTED
                        }))
                        .child(SharedString::from(codecs)),
                ),
        )
        .child(
            div()
                .font_family(typography::FONT_UI_SANS)
                .text_size(px(typography::TEXT_SM))
                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                .child(SharedString::from(tradeoff)),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_audio_device_selector(
    section_title: &'static str,
    id_prefix: &'static str,
    devices: &[&UiAudioDeviceInfo],
    default_target: Option<&UiAudioDeviceInfo>,
    selected_name: Option<&str>,
    is_input: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let default_selected = selected_name.is_none();
    let default_title = match default_target {
        Some(dev) => format!("System Default ({})", dev.name),
        None => "System Default".to_owned(),
    };
    let default_subtitle = match default_target {
        Some(dev) if dev.is_virtual => Some("Follows OS default · VIRTUAL".to_owned()),
        _ => Some("Follows OS default".to_owned()),
    };

    let mut rows: Vec<AnyElement> = vec![render_audio_device_row(
        format!("{id_prefix}-default"),
        default_title,
        default_subtitle,
        default_selected,
        false,
        None,
        None,
        is_input,
        cx,
    )];

    let mut matched_saved = default_selected;
    for (idx, dev) in devices.iter().enumerate() {
        let is_selected = selected_name == Some(dev.name.as_str());
        if is_selected {
            matched_saved = true;
        }
        let subtitle = if dev.is_default {
            Some("OS Default Device".to_owned())
        } else {
            None
        };
        rows.push(render_audio_device_row(
            format!("{id_prefix}-dev-{idx}"),
            dev.name.clone(),
            subtitle,
            is_selected,
            dev.is_default,
            Some(dev.is_virtual),
            Some(dev.name.clone()),
            is_input,
            cx,
        ));
    }

    if let (false, Some(saved)) = (matched_saved, selected_name) {
        rows.push(render_audio_device_row(
            format!("{id_prefix}-saved-missing"),
            saved.to_owned(),
            Some("Saved device unavailable — falls back to System Default".to_owned()),
            true,
            false,
            None,
            Some(saved.to_owned()),
            is_input,
            cx,
        ));
    }

    div()
        .flex()
        .flex_col()
        .child(
            div()
                .pb(px(spacing::SPACE_2))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(mono_section_overline(section_title))
                .child(
                    mono_ghost_button(format!("{id_prefix}-refresh"), "Refresh").on_click(
                        cx.listener(|this, _, _, _| {
                            this.dispatch_rtc(RtcViewCommand::RefreshAudioDevices);
                        }),
                    ),
                ),
        )
        .children(rows)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_audio_device_row(
    id: String,
    title: String,
    subtitle: Option<String>,
    is_selected: bool,
    is_os_default: bool,
    is_virtual: Option<bool>,
    device_value: Option<String>,
    is_input: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    div()
        .id(SharedString::from(id))
        .cursor_pointer()
        .py(px(spacing::SPACE_2))
        .pr(px(spacing::SPACE_3))
        .pl(px(if is_selected {
            spacing::SPACE_3 - 2.0
        } else {
            spacing::SPACE_3
        }))
        .bg(mono_rgb(if is_selected {
            palette::BG_HOVER
        } else {
            palette::BG_ELEVATED
        }))
        .border_b_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .when(is_selected, |el| {
            el.border_l_2()
                .border_color(mono_rgb(palette::BORDER_BRIGHT))
        })
        .when(!is_selected, |el| {
            el.hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
        })
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_MICRO))
        .on_click(cx.listener(move |this, _, _, _| {
            let cmd = if is_input {
                RtcViewCommand::SetAudioInputDevice(device_value.clone())
            } else {
                RtcViewCommand::SetAudioOutputDevice(device_value.clone())
            };
            this.dispatch_rtc(cmd);
        }))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_SM))
                        .font_weight(if is_selected {
                            FontWeight::BOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(mono_rgb(if is_selected {
                            palette::PURE_WHITE
                        } else {
                            palette::TEXT_PRIMARY
                        }))
                        .child(SharedString::from(title)),
                )
                .child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .when_some(is_virtual, |row, virt| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BG_BASE))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .child(if virt { "[VIRTUAL]" } else { "[HARDWARE]" }),
                            )
                        })
                        .when(is_os_default && !is_selected, |row| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BG_BASE))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .child("OS Default"),
                            )
                        })
                        .child(
                            div()
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_MICRO))
                                .bg(mono_rgb(if is_selected {
                                    palette::PURE_WHITE
                                } else {
                                    palette::BG_BASE
                                }))
                                .text_color(mono_rgb(if is_selected {
                                    palette::INVERT_FG
                                } else {
                                    palette::TEXT_SECONDARY
                                }))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .child(if is_selected { "Active" } else { "Select" }),
                        ),
                ),
        )
        .when_some(subtitle, |col, sub| {
            col.child(
                div()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child(SharedString::from(sub)),
            )
        })
        .into_any_element()
}

fn render_audio_tab(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let rtc = shell.rtc_state();
    let meter = shell.mic_meter();
    let is_in_call = rtc.connection.is_active();
    let current_profile = rtc.voice_profile;
    let current_mode = rtc.voice_input_mode;
    let show_raw_alsa = shell.show_raw_alsa_plugins;
    let visible_inputs = filter_visible_audio_devices(
        &rtc.hardware.audio_inputs,
        rtc.selected_audio_input.as_deref(),
        show_raw_alsa,
    );
    let visible_outputs = filter_visible_audio_devices(
        &rtc.hardware.audio_outputs,
        rtc.selected_audio_output.as_deref(),
        show_raw_alsa,
    );
    let hidden_alsa_count = rtc
        .hardware
        .audio_inputs
        .len()
        .saturating_sub(visible_inputs.len())
        + rtc
            .hardware
            .audio_outputs
            .len()
            .saturating_sub(visible_outputs.len());

    let default_input_target = rtc.hardware.audio_inputs.iter().find(|d| d.is_default);
    let default_output_target = rtc.hardware.audio_outputs.iter().find(|d| d.is_default);
    let input_selector = render_audio_device_selector(
        "Input Device (Microphone)",
        "settings-audio-in",
        &visible_inputs,
        default_input_target,
        rtc.selected_audio_input.as_deref(),
        true,
        cx,
    );
    let output_selector = render_audio_device_selector(
        "Output Device (Speakers / Headset)",
        "settings-audio-out",
        &visible_outputs,
        default_output_target,
        rtc.selected_audio_output.as_deref(),
        false,
        cx,
    );
    let dummy_output_warning = should_warn_dummy_output(
        &rtc.hardware.audio_outputs,
        rtc.selected_audio_output.as_deref(),
    );
    let double_ns_mic = should_warn_double_noise_suppression(
        &rtc.hardware.audio_inputs,
        rtc.selected_audio_input.as_deref(),
        rtc.noise_suppression_enabled,
    );

    let raw_alsa_label = if hidden_alsa_count > 0 {
        format!("Show raw ALSA plugins ({hidden_alsa_count} hidden)")
    } else {
        "Show raw ALSA plugins".to_owned()
    };
    let raw_alsa_toggle = div()
        .id("settings-audio-show-raw-alsa")
        .cursor_pointer()
        .px(px(spacing::SPACE_3))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(palette::BG_ELEVATED))
        .border_1()
        .border_color(mono_rgb(if show_raw_alsa {
            palette::BORDER_BRIGHT
        } else {
            palette::BORDER_SUBTLE
        }))
        .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spacing::SPACE_2))
        .on_click(cx.listener(|this, _, _, cx| {
            this.show_raw_alsa_plugins = !this.show_raw_alsa_plugins;
            cx.notify();
        }))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .w(px(14.0))
                        .h(px(14.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .border_1()
                        .border_color(mono_rgb(if show_raw_alsa {
                            palette::PURE_WHITE
                        } else {
                            palette::BORDER_STRONG
                        }))
                        .bg(mono_rgb(if show_raw_alsa {
                            palette::PURE_WHITE
                        } else {
                            palette::BG_VOID
                        }))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::INVERT_FG))
                        .when(show_raw_alsa, |box_el| box_el.child("x")),
                )
                .child(
                    div()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_SM))
                        .text_color(mono_rgb(if show_raw_alsa {
                            palette::PURE_WHITE
                        } else {
                            palette::TEXT_SECONDARY
                        }))
                        .child(SharedString::from(raw_alsa_label)),
                ),
        )
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_2XS))
                .text_color(mono_rgb(palette::TEXT_MUTED))
                .child(if show_raw_alsa { "Shown" } else { "Filtered" }),
        );

    let profile_cards: Vec<AnyElement> = UiVoiceProfile::ALL
        .into_iter()
        .map(|prof| {
            let active = prof == current_profile;
            div()
                .id(SharedString::from(format!("settings-vp-{:?}", prof)))
                .cursor_pointer()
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
                    palette::BG_ELEVATED
                }))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .when(active, |el| {
                    el.border_l_2()
                        .border_color(mono_rgb(palette::BORDER_BRIGHT))
                })
                .when(!active, |el| {
                    el.hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                })
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_3))
                .on_click(cx.listener(move |this, _, _, _| {
                    this.dispatch_rtc(RtcViewCommand::SetVoiceProfile(prof));
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_SM))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(if active {
                            palette::PURE_WHITE
                        } else {
                            palette::TEXT_SECONDARY
                        }))
                        .child(prof.label()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(prof.short_tag()),
                        )
                        .when(active, |g| {
                            g.child(
                                div()
                                    .px(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_MICRO))
                                    .bg(mono_rgb(palette::PURE_WHITE))
                                    .text_color(mono_rgb(palette::INVERT_FG))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .font_weight(FontWeight::BOLD)
                                    .child("[ACTIVE]"),
                            )
                        }),
                )
                .into_any_element()
        })
        .collect();

    let is_vad = matches!(current_mode, UiVoiceInputMode::VoiceActivity { .. });
    let is_open = matches!(current_mode, UiVoiceInputMode::OpenMic);
    let is_ptt = matches!(current_mode, UiVoiceInputMode::PushToTalk { .. });

    let meter_frac = dbfs_to_meter_fraction(meter.rms_dbfs);
    let vad_threshold_opt = match current_mode {
        UiVoiceInputMode::VoiceActivity {
            threshold_dbfs,
            auto_sensitivity: false,
            ..
        } => Some(threshold_dbfs),
        _ => None,
    };
    let threshold_frac = vad_threshold_opt.map(dbfs_to_meter_fraction);
    let rms_text = if meter.rms_dbfs <= -119.0 {
        "RMS: Silence".to_owned()
    } else {
        format!("RMS: {:.1} dBFS", meter.rms_dbfs)
    };

    let meter_block = div()
        .py(px(spacing::SPACE_2))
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
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .child(SharedString::from(rms_text)),
                        )
                        .child(
                            div()
                                .px(px(spacing::SPACE_1))
                                .bg(mono_rgb(if meter.gate_open {
                                    palette::PURE_WHITE
                                } else {
                                    palette::BG_BASE
                                }))
                                .text_color(mono_rgb(if meter.gate_open {
                                    palette::INVERT_FG
                                } else {
                                    palette::TEXT_MUTED
                                }))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .child(if meter.gate_open {
                                    "TX Open"
                                } else {
                                    "TX Gated"
                                }),
                        ),
                )
                .child({
                    let testing = if is_in_call {
                        rtc.local_testing_mic
                    } else {
                        meter.testing_idle_mic
                    };
                    let loopback = rtc.mic_test_loopback;
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .child(
                            mono_toggle_button(
                                "settings-audio-mic-loopback",
                                if loopback {
                                    "Hear Yourself: ON"
                                } else {
                                    "Hear Yourself: OFF"
                                },
                                loopback,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, _| {
                                    let next = !loopback;
                                    this.dispatch_rtc(RtcViewCommand::SetMicTestLoopback(next));
                                    if next && !testing {
                                        this.dispatch_rtc(RtcViewCommand::SetIdleMicTest(true));
                                    }
                                },
                            )),
                        )
                        .child(
                            mono_toggle_button(
                                "settings-audio-test-mic",
                                if testing { "Stop Mic Test" } else { "Test Mic" },
                                testing,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, _| {
                                    this.dispatch_rtc(RtcViewCommand::SetIdleMicTest(!testing));
                                },
                            )),
                        )
                }),
        )
        .child(
            div()
                .relative()
                .w_full()
                .h(px(14.0))
                .bg(mono_rgb(palette::BG_VOID))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .child(div().h_full().w(gpui::relative(meter_frac)).bg(mono_rgb(
                    if meter.gate_open {
                        palette::PURE_WHITE
                    } else {
                        palette::TEXT_SECONDARY
                    },
                )))
                .when_some(threshold_frac, |bar, tf| {
                    bar.child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left(gpui::relative(tf))
                            .w(px(2.0))
                            .bg(mono_rgb(palette::PURE_WHITE)),
                    )
                }),
        );

    let mode_detail = match current_mode {
        UiVoiceInputMode::VoiceActivity {
            threshold_dbfs,
            holdover_ms,
            auto_sensitivity,
        } => {
            let bridge_thresh = shell.rtc_bridge();
            let holdover_buttons: Vec<AnyElement> = [150u32, 250, 400, 600]
                .into_iter()
                .map(|ms| {
                    mono_toggle_button(
                        SharedString::from(format!("settings-vad-hold-{ms}")),
                        SharedString::from(format!("{ms} ms")),
                        holdover_ms == ms,
                    )
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.dispatch_rtc(RtcViewCommand::SetVoiceInputMode(
                            UiVoiceInputMode::VoiceActivity {
                                threshold_dbfs,
                                holdover_ms: ms,
                                auto_sensitivity,
                            },
                        ));
                    }))
                    .into_any_element()
                })
                .collect();

            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(meter_block)
                .child(mono_hairline_h())
                .child(
                    div()
                        .pt(px(spacing::SPACE_1))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(spacing::SPACE_2))
                                .child(mono_section_overline(if auto_sensitivity {
                                    "VAD Sensitivity (Auto Noise-Floor Tracking)"
                                } else {
                                    "VAD Activation Threshold (-80..-6.0 dBFS)"
                                }))
                                .child(
                                    mono_toggle_button(
                                        "settings-vad-auto-sensitivity",
                                        if auto_sensitivity {
                                            "AUTO SENSITIVITY: ON"
                                        } else {
                                            "AUTO SENSITIVITY: OFF"
                                        },
                                        auto_sensitivity,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, _| {
                                            this.dispatch_rtc(RtcViewCommand::SetVoiceInputMode(
                                                UiVoiceInputMode::VoiceActivity {
                                                    threshold_dbfs,
                                                    holdover_ms,
                                                    auto_sensitivity: !auto_sensitivity,
                                                },
                                            ));
                                        },
                                    )),
                                ),
                        )
                        .child(render_mono_slider_bar(
                            MonoSliderConfig {
                                id: "settings-vad-thresh",
                                value: threshold_dbfs,
                                min: -80.0,
                                max: -6.0,
                                step: 2.0,
                                segments: 24,
                                unity_fraction: Some((-42.0 - (-80.0)) / (-6.0 - (-80.0))),
                                value_label: if auto_sensitivity {
                                    "AUTO".to_owned()
                                } else {
                                    format!("{threshold_dbfs:.0} dB")
                                },
                                unity_label: Some("-42 dB"),
                                disabled: auto_sensitivity,
                            },
                            move |new_db, _, _| {
                                bridge_thresh.send(RtcViewCommand::SetVoiceInputMode(
                                    UiVoiceInputMode::VoiceActivity {
                                        threshold_dbfs: new_db.round(),
                                        holdover_ms,
                                        auto_sensitivity: false,
                                    },
                                ));
                            },
                        ))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child("Release holdover"),
                                )
                                .children(holdover_buttons),
                        ),
                )
                .into_any_element()
        }
        UiVoiceInputMode::OpenMic => div()
            .flex()
            .flex_col()
            .gap(px(spacing::SPACE_2))
            .child(meter_block)
            .child(
                div()
                    .pt(px(spacing::SPACE_1))
                    .font_family(typography::FONT_UI_SANS)
                    .text_size(px(typography::TEXT_SM))
                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                    .child("Open Mic transmits continuously whenever your microphone is unmuted and not deafened."),
            )
            .into_any_element(),
        UiVoiceInputMode::PushToTalk { release_delay_ms } => {
            #[cfg(target_os = "linux")]
            let presets: &[&str] = &["Control+Alt+v", "Super+v", "Control+Shift+m"];
            #[cfg(target_os = "windows")]
            let presets: &[&str] = &["F13", "V", "CapsLock", "XButton1"];

            let preset_btns: Vec<AnyElement> = presets
                .iter()
                .map(|&trig| {
                    mono_toggle_button(
                        SharedString::from(format!("settings-ptt-pre-{trig}")),
                        trig,
                        rtc.ptt_config.preferred_trigger == trig,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.ptt_shortcut_input
                            .update(cx, |inp, cx| inp.set_text(trig.to_owned(), cx));
                        this.dispatch_rtc(RtcViewCommand::SetPttShortcut(trig.to_owned()));
                    }))
                    .into_any_element()
                })
                .collect();

            let release_btns: Vec<AnyElement> = [0u32, 120, 250, 500]
                .into_iter()
                .map(|ms| {
                    mono_toggle_button(
                        SharedString::from(format!("settings-ptt-rel-{ms}")),
                        SharedString::from(format!("{ms} ms")),
                        release_delay_ms == ms,
                    )
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.dispatch_rtc(RtcViewCommand::SetVoiceInputMode(
                            UiVoiceInputMode::PushToTalk {
                                release_delay_ms: ms,
                            },
                        ));
                    }))
                    .into_any_element()
                })
                .collect();

            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(meter_block)
                .child(mono_hairline_h())
                .child(
                    div()
                        .pt(px(spacing::SPACE_1))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child(SharedString::from(format!(
                            "Global shortcut status: {} · Bound: {}",
                            rtc.ptt_config.backend_status,
                            rtc.ptt_config.bound_trigger.as_deref().unwrap_or("Unbound")
                        ))),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(div().flex_1().child(shell.ptt_shortcut_input.clone()))
                        .child(
                            mono_cta_button("settings-ptt-apply-btn", "Apply", true).on_click(
                                cx.listener(|this, _, _, cx| {
                                    let trig = this
                                        .ptt_shortcut_input
                                        .read(cx)
                                        .text()
                                        .trim()
                                        .to_owned();
                                    if !trig.is_empty() {
                                        this.dispatch_rtc(RtcViewCommand::SetPttShortcut(trig));
                                    }
                                }),
                            ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .children(preset_btns),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child("Release tail delay"),
                        )
                        .children(release_btns),
                )
                .into_any_element()
        }
    };

    let ns_enabled = shell.rtc_state().noise_suppression_enabled;
    let mic_gain = shell.rtc_state().mic_input_gain.clamp(0.5, 4.0);

    let noise_suppression_row = div()
        .id("settings-noise-suppression-toggle")
        .cursor_pointer()
        .px(px(spacing::SPACE_3))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(palette::BG_BASE))
        .border_1()
        .border_color(mono_rgb(if ns_enabled {
            palette::PURE_WHITE
        } else {
            palette::BORDER_SUBTLE
        }))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spacing::SPACE_3))
        .hover(|s| s.border_color(mono_rgb(palette::BORDER_BRIGHT)))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.dispatch_rtc(RtcViewCommand::SetNoiseSuppressionEnabled(!ns_enabled));
            cx.notify();
        }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex_shrink_0()
                        .w(px(14.0))
                        .h(px(14.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .border_1()
                        .border_color(mono_rgb(if ns_enabled {
                            palette::PURE_WHITE
                        } else {
                            palette::BORDER_STRONG
                        }))
                        .bg(mono_rgb(if ns_enabled {
                            palette::PURE_WHITE
                        } else {
                            palette::BG_VOID
                        }))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::INVERT_FG))
                        .when(ns_enabled, |box_el| box_el.child("x")),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_SM))
                        .text_color(mono_rgb(if ns_enabled {
                            palette::PURE_WHITE
                        } else {
                            palette::TEXT_SECONDARY
                        }))
                        .child("Background Noise Filter"),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .whitespace_nowrap()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child("[RNNOISE]"),
                )
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(if ns_enabled {
                            palette::PURE_WHITE
                        } else {
                            palette::TEXT_MUTED
                        }))
                        .child(if ns_enabled { "[ON]" } else { "[OFF]" }),
                ),
        );

    let gain_steps: Vec<AnyElement> = (0usize..=14)
        .map(|idx| {
            let step_val = 0.5 + (idx as f32) * 0.25;
            let active = mic_gain + 0.01 >= step_val;
            div()
                .id(("settings-mic-gain-step", idx))
                .cursor_pointer()
                .flex_1()
                .h(px(14.0))
                .bg(mono_rgb(if active {
                    palette::PURE_WHITE
                } else {
                    palette::BG_BASE
                }))
                .border_1()
                .border_color(mono_rgb(if active {
                    palette::PURE_WHITE
                } else {
                    palette::BORDER_SUBTLE
                }))
                .hover(|s| s.border_color(mono_rgb(palette::BORDER_BRIGHT)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.dispatch_rtc(RtcViewCommand::SetMicInputGain(step_val));
                    cx.notify();
                }))
                .into_any_element()
        })
        .collect();

    let mic_gain_row = div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_2))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(mono_section_overline("Microphone Input Gain"))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .child(format!("{:.0}% ({:.2}x)", mic_gain * 100.0, mic_gain)),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .child(
                    div()
                        .id("settings-mic-gain-dec")
                        .cursor_pointer()
                        .px(px(spacing::SPACE_2))
                        .py(px(spacing::SPACE_1))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .hover(|s| s.border_color(mono_rgb(palette::BORDER_BRIGHT)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let next = (((mic_gain - 0.25) * 4.0).round() / 4.0).clamp(0.5, 4.0);
                            this.dispatch_rtc(RtcViewCommand::SetMicInputGain(next));
                            cx.notify();
                        }))
                        .child("-"),
                )
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap(px(2.0))
                        .children(gain_steps),
                )
                .child(
                    div()
                        .id("settings-mic-gain-inc")
                        .cursor_pointer()
                        .px(px(spacing::SPACE_2))
                        .py(px(spacing::SPACE_1))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .hover(|s| s.border_color(mono_rgb(palette::BORDER_BRIGHT)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let next = (((mic_gain + 0.25) * 4.0).round() / 4.0).clamp(0.5, 4.0);
                            this.dispatch_rtc(RtcViewCommand::SetMicInputGain(next));
                            cx.notify();
                        }))
                        .child("+"),
                ),
        );

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_4))
        .child(input_selector)
        .when_some(rtc.mic_unavailable_warning.clone(), |col, msg| {
            col.child(
                div()
                    .px(px(spacing::SPACE_3))
                    .py(px(spacing::SPACE_2))
                    .bg(semantic_rgb(semantic::WARN_BG))
                    .border_1()
                    .border_color(semantic_rgb(semantic::WARN_BORDER))
                    .flex()
                    .items_center()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(semantic_rgb(semantic::WARN_FG))
                            .child("[NO MIC]"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_PRIMARY))
                            .child(SharedString::from(msg)),
                    ),
            )
        })
        .child(output_selector)
        .when(dummy_output_warning, |col| {
            col.child(
                div()
                    .px(px(spacing::SPACE_3))
                    .py(px(spacing::SPACE_2))
                    .bg(semantic_rgb(semantic::WARN_BG))
                    .border_1()
                    .border_color(semantic_rgb(semantic::WARN_BORDER))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(semantic_rgb(semantic::WARN_FG))
                    .child("Dummy Output / null sink detected — check PipeWire or audio driver."),
            )
        })
        .child(raw_alsa_toggle)
        .child(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .pb(px(spacing::SPACE_2))
                        .child(mono_section_overline("Voice Mode")),
                )
                .children(profile_cards),
        )
        .child(noise_suppression_row)
        .when_some(double_ns_mic, |col, mic_name| {
            col.child(
                div()
                    .px(px(spacing::SPACE_3))
                    .py(px(spacing::SPACE_2))
                    .bg(semantic_rgb(semantic::WARN_BG))
                    .border_1()
                    .border_color(semantic_rgb(semantic::WARN_BORDER))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(spacing::SPACE_3))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(semantic_rgb(semantic::WARN_FG))
                            .child(format!(
                                "Virtual mic detected ({mic_name}) — built-in RNNoise may double-process voice."
                            )),
                    )
                    .child(
                        mono_ghost_button("settings-audio-disable-double-ns", "TURN OFF")
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .on_click(cx.listener(|this, _, _, _| {
                                this.dispatch_rtc(RtcViewCommand::SetNoiseSuppressionEnabled(
                                    false,
                                ));
                            })),
                    ),
            )
        })
        .child(mic_gain_row)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(mono_section_overline("Microphone Input Mode"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .child(
                            mono_toggle_button("settings-mode-vad", "VAD", is_vad).on_click(
                                cx.listener(|this, _, _, _| {
                                    if !matches!(
                                        this.rtc_state().voice_input_mode,
                                        UiVoiceInputMode::VoiceActivity { .. }
                                    ) {
                                        let mode = vad_mode_for_toggle(this.rtc_state());
                                        this.dispatch_rtc(RtcViewCommand::SetVoiceInputMode(mode));
                                    }
                                }),
                            ),
                        )
                        .child(
                            mono_toggle_button("settings-mode-open", "Open Mic", is_open).on_click(
                                cx.listener(|this, _, _, _| {
                                    this.dispatch_rtc(RtcViewCommand::SetVoiceInputMode(
                                        UiVoiceInputMode::OpenMic,
                                    ));
                                }),
                            ),
                        )
                        .child(
                            mono_toggle_button("settings-mode-ptt", "Push-to-Talk", is_ptt)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.dispatch_rtc(RtcViewCommand::SetVoiceInputMode(
                                        UiVoiceInputMode::PushToTalk {
                                            release_delay_ms: 120,
                                        },
                                    ));
                                    this.ptt_shortcut_input
                                        .update(cx, |input, cx| input.focus(window, cx));
                                })),
                        ),
                )
                .child(mode_detail),
        )
        .child(mono_hairline_h())
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_3))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_SM))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child("Restore audio devices, voice profile, VAD/PTT mode, and soundboard volume to defaults."),
                )
                .child(
                    mono_framed_action_button(
                        "settings-audio-reset-defaults",
                        "[RESET AUDIO DEFAULTS]",
                    )
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .on_click(cx.listener(|this, _, _, cx| {
                        let default_trigger = UiPttConfig::default().preferred_trigger;
                        this.ptt_shortcut_input
                            .update(cx, |inp, cx| inp.set_text(default_trigger, cx));
                        this.dispatch_rtc(RtcViewCommand::ResetAudioDefaults);
                    })),
                ),
        )
        .into_any_element()
}

/// Returns the VAD [`UiVoiceInputMode`] to activate when clicking the `VAD` mode toggle,
/// preserving the user's configured threshold and holdover instead of resetting to defaults.
pub(crate) fn vad_mode_for_toggle(rtc: &UiRtcState) -> UiVoiceInputMode {
    match rtc.voice_input_mode {
        vad @ UiVoiceInputMode::VoiceActivity { .. } => vad,
        _ => UiVoiceInputMode::VoiceActivity {
            threshold_dbfs: rtc.last_vad_threshold_dbfs,
            holdover_ms: rtc.last_vad_holdover_ms,
            auto_sensitivity: rtc.last_vad_auto_sensitivity,
        },
    }
}

fn render_account_tab(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let state = shell.state();
    let Some(meta) = state.auth.session().cloned() else {
        return div().into_any_element();
    };
    let (cross_tag, cross_color) = if meta.cross_signing_ready {
        ("Cross-Signing Ready", semantic_rgb(semantic::OK_FG))
    } else {
        ("Cross-Signing Missing", semantic_rgb(semantic::WARN_FG))
    };

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_4))
        .child(render_account_profile_section(shell, cx))
        .child(mono_hairline_h())
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(mono_section_overline("Account & E2EE Session"))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .child(SharedString::from(format!(
                            "User: {} · Device: {}",
                            meta.user_id, meta.device_id
                        ))),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .child(div().text_color(mono_rgb(palette::TEXT_SECONDARY)).child(
                            SharedString::from(format!("Server: {} ·", meta.homeserver_url)),
                        ))
                        .child(
                            div()
                                .font_weight(FontWeight::BOLD)
                                .text_color(cross_color)
                                .child(cross_tag),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            mono_ghost_button("settings-open-security-btn", "Security & Recovery")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_settings_tab(SettingsTab::Security, window, cx);
                                })),
                        )
                        .child(
                            mono_ghost_button("settings-open-ver-btn", "Open E2EE Verification")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_verification(window, cx);
                                })),
                        )
                        .child(
                            semantic_danger_button("settings-logout-btn", "Log Out", true)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.logout_account(window, cx);
                                })),
                        ),
                ),
        )
        .child(mono_hairline_h())
        .child(render_account_devices_section(shell, cx))
        .child(mono_hairline_h())
        .child(render_ignored_users_section(shell, cx))
        .into_any_element()
}

fn render_security_tab(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let state = shell.state();
    if state.auth.session().is_none() {
        return div().into_any_element();
    }
    let status = &state.recovery_status;
    let recovery_badge = recovery_state_badge(status.state);
    let recovery_hue = match status.state {
        RecoveryStateKind::Enabled => Some(SemanticHue::Ok),
        RecoveryStateKind::Incomplete | RecoveryStateKind::Disabled => Some(SemanticHue::Warn),
        RecoveryStateKind::Unknown => None,
    };
    let (cross_signing_badge, cross_signing_hue) = if status.is_cross_signing_ready {
        (
            RecoveryBadgeSpec {
                label: "READY",
                emphasized: true,
            },
            Some(SemanticHue::Ok),
        )
    } else {
        (
            RecoveryBadgeSpec {
                label: "NOT READY",
                emphasized: false,
            },
            Some(SemanticHue::Warn),
        )
    };
    let (key_backup_badge, key_backup_hue) = if status.is_backup_enabled {
        (
            RecoveryBadgeSpec {
                label: "ENABLED",
                emphasized: true,
            },
            Some(SemanticHue::Ok),
        )
    } else {
        (
            RecoveryBadgeSpec {
                label: "DISABLED",
                emphasized: false,
            },
            Some(SemanticHue::Warn),
        )
    };
    let (this_device_badge, this_device_hue) = if status.is_current_device_verified {
        (
            RecoveryBadgeSpec {
                label: "VERIFIED",
                emphasized: true,
            },
            Some(SemanticHue::Ok),
        )
    } else {
        (
            RecoveryBadgeSpec {
                label: "UNVERIFIED",
                emphasized: false,
            },
            Some(SemanticHue::Warn),
        )
    };

    let revealed = shell.recovery_key_revealed;
    let can_restore =
        can_submit_recovery_key(shell.recovery_key_input.read(cx).text(), status.busy);
    let armed = shell.recovery_reset_confirm.armed;
    let trigger_label = RecoveryResetConfirmState::trigger_label(status.state);
    let confirm_label = RecoveryResetConfirmState::confirm_label(status.state);
    let generated_key = status
        .generated_recovery_key
        .as_ref()
        .map(|secret| secret.expose().to_owned());
    let sas_fallback = security_sas_fallback_spec(state.auth.user_id(), status);
    let sas_error_cmd = sas_fallback.command.clone();
    let sas_section_cmd = sas_fallback.command.clone();

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_4))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(mono_section_overline("4S SECRET STORAGE & RECOVERY"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .when(status.busy, |row| {
                            row.child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                    .child("WORKING..."),
                            )
                        })
                        .child(
                            mono_ghost_button("security-refresh-status-btn", "[REFRESH STATUS]")
                                .on_click(cx.listener(|this, _, _, _| {
                                    if !this.state().recovery_status.busy {
                                        this.dispatch(CoreCommand::FetchEncryptionRecoveryState);
                                    }
                                })),
                        ),
                ),
        )
        .when_some(status.last_error.clone(), |col, err| {
            col.child(
                div()
                    .bg(semantic_rgb(semantic::DANGER_BG))
                    .border_1()
                    .border_color(semantic_rgb(semantic::DANGER_BORDER))
                    .child(
                        div()
                            .pl(px(spacing::SPACE_3 - 2.0))
                            .pr(px(spacing::SPACE_3))
                            .py(px(spacing::SPACE_2))
                            .border_l_2()
                            .border_color(semantic_rgb(semantic::DANGER_FG))
                            .flex()
                            .flex_col()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                div()
                                    .flex()
                                    .items_start()
                                    .gap(px(spacing::SPACE_1))
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(semantic_rgb(semantic::DANGER_FG))
                                            .child("[ERROR]"),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                            .child(SharedString::from(err)),
                                    ),
                            )
                            .when(sas_fallback.show_in_error_banner, |box_col| {
                                let Some(cmd) = sas_error_cmd.clone() else {
                                    return box_col;
                                };
                                box_col.child(
                                    div().flex().justify_end().child(
                                        mono_cta_button(
                                            "security-error-verify-emoji-btn",
                                            sas_fallback.button_label,
                                            true,
                                        )
                                        .on_click(cx.listener(
                                            move |this, _, window, cx| {
                                                this.request_device_verification_and_open_modal(
                                                    cmd.clone(),
                                                    window,
                                                    cx,
                                                );
                                            },
                                        )),
                                    ),
                                )
                            }),
                    ),
            )
        })
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(spacing::SPACE_2))
                        .child(render_security_status_cell(
                            "RECOVERY",
                            recovery_badge,
                            recovery_hue,
                        ))
                        .child(render_security_status_cell(
                            "CROSS-SIGNING",
                            cross_signing_badge,
                            cross_signing_hue,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(spacing::SPACE_2))
                        .child(render_security_status_cell(
                            "KEY BACKUP",
                            key_backup_badge,
                            key_backup_hue,
                        ))
                        .child(render_security_status_cell(
                            "THIS DEVICE",
                            this_device_badge,
                            this_device_hue,
                        )),
                ),
        )
        .when_some(generated_key, |col, key_str| {
            let key_for_copy = key_str.clone();
            col.child(
                div()
                    .p(px(spacing::SPACE_3))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_2()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .child("NEW RECOVERY KEY — SAVE OFFLINE NOW"),
                    )
                    .child(
                        div()
                            .p(px(spacing::SPACE_2))
                            .bg(mono_rgb(palette::BG_VOID))
                            .border_1()
                            .border_color(mono_rgb(palette::BORDER_STRONG))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_SM))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .child(SharedString::from(key_str)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                mono_cta_button("security-copy-key-btn", "[COPY KEY]", true)
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            key_for_copy.clone(),
                                        ));
                                    })),
                            )
                            .child(
                                mono_framed_action_button(
                                    "security-dismiss-key-btn",
                                    "[I SAVED THIS KEY — DISMISS]",
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.clear_generated_recovery_key(cx);
                                })),
                            ),
                    ),
            )
        })
        .child(mono_hairline_h())
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(mono_section_overline(if sas_fallback.prominent {
                    "VERIFY WITH ANOTHER DEVICE (RECOMMENDED)"
                } else {
                    "VERIFY WITH ANOTHER DEVICE"
                }))
                .child(
                    div()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child(sas_fallback.description),
                )
                .child(div().flex().justify_end().child({
                    let can_verify = sas_section_cmd.is_some();
                    if sas_fallback.prominent {
                        mono_cta_button(
                            "security-verify-emoji-btn",
                            sas_fallback.button_label,
                            can_verify,
                        )
                    } else if can_verify {
                        mono_framed_action_button(
                            "security-verify-emoji-btn",
                            sas_fallback.button_label,
                        )
                    } else {
                        mono_cta_button(
                            "security-verify-emoji-btn",
                            sas_fallback.button_label,
                            false,
                        )
                    }
                    .when_some(sas_section_cmd, |btn, cmd| {
                        btn.on_click(cx.listener(move |this, _, window, cx| {
                            this.request_device_verification_and_open_modal(
                                cmd.clone(),
                                window,
                                cx,
                            );
                        }))
                    })
                })),
        )
        .child(mono_hairline_h())
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(mono_section_overline("RESTORE WITH RECOVERY KEY"))
                .child(
                    div()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child("Enter your 4S Recovery Key to unlock cross-signing and decrypt backed-up room keys."),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(shell.recovery_key_input.clone()),
                        )
                        .child(
                            mono_ghost_button(
                                "security-toggle-reveal-btn",
                                if revealed { "[HIDE]" } else { "[SHOW]" },
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.recovery_key_revealed = !this.recovery_key_revealed;
                                let masked = !this.recovery_key_revealed;
                                this.recovery_key_input.update(cx, |input, cx| {
                                    input.set_masked(masked, cx);
                                });
                                cx.notify();
                            })),
                        ),
                )
                .child(
                    div().flex().justify_end().child(
                        mono_cta_button(
                            "security-restore-backup-btn",
                            if status.busy {
                                "WORKING..."
                            } else {
                                "[RESTORE BACKUP]"
                            },
                            can_restore,
                        )
                        .when(can_restore, |btn| {
                            btn.on_click(cx.listener(|this, _, _, cx| {
                                this.submit_recover_with_key(cx);
                            }))
                        }),
                    ),
                ),
        )
        .child(mono_hairline_h())
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(mono_section_overline(
                    if status.state == RecoveryStateKind::Disabled {
                        "RESET / ENABLE RECOVERY KEY"
                    } else {
                        "RESET RECOVERY KEY (LAST RESORT)"
                    },
                ))
                .child(
                    div()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child(if status.state == RecoveryStateKind::Disabled {
                            "Generate a fresh 4S recovery key and re-seal Secret Storage for this account."
                        } else {
                            "Last resort — destructive: generating a new recovery key replaces your account's existing 4S secret storage and can break decryption of older backups if you have not verified from another device first."
                        }),
                )
                .when(!armed, |col| {
                    col.child(
                        div().flex().justify_end().child(
                            if status.state == RecoveryStateKind::Disabled {
                                mono_cta_button(
                                    "security-arm-reset-btn",
                                    trigger_label,
                                    !status.busy,
                                )
                            } else {
                                semantic_danger_button(
                                    "security-arm-reset-btn",
                                    trigger_label,
                                    !status.busy,
                                )
                            }
                            .when(!status.busy, |btn| {
                                btn.on_click(cx.listener(|this, _, _, cx| {
                                    let busy = this.state().recovery_status.busy;
                                    if this.recovery_reset_confirm.arm(busy) {
                                        cx.notify();
                                    }
                                }))
                            }),
                        ),
                    )
                })
                .when(armed, |col| {
                    let is_destructive_reset = status.state != RecoveryStateKind::Disabled;
                    let confirm_text = if status.busy {
                        "WORKING..."
                    } else {
                        confirm_label
                    };
                    col.child(
                        div()
                            .pl(px(spacing::SPACE_3))
                            .pr(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_2))
                            .bg(if is_destructive_reset {
                                semantic_rgb(semantic::DANGER_BG)
                            } else {
                                mono_rgb(palette::BG_BASE)
                            })
                            .border_l_2()
                            .border_color(if is_destructive_reset {
                                semantic_rgb(semantic::DANGER_FG)
                            } else {
                                mono_rgb(palette::BORDER_BRIGHT)
                            })
                            .flex()
                            .flex_col()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .text_color(if is_destructive_reset {
                                        semantic_rgb(semantic::DANGER_FG)
                                    } else {
                                        mono_rgb(palette::PURE_WHITE)
                                    })
                                    .child("Generating a new recovery key replaces the previous 4S key. Proceed?"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_end()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        mono_ghost_button(
                                            "security-cancel-reset-btn",
                                            "[CANCEL]",
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.recovery_reset_confirm.cancel();
                                            cx.notify();
                                        })),
                                    )
                                    .child(
                                        if is_destructive_reset {
                                            semantic_danger_button(
                                                "security-confirm-reset-btn",
                                                confirm_text,
                                                !status.busy,
                                            )
                                        } else {
                                            mono_cta_button(
                                                "security-confirm-reset-btn",
                                                confirm_text,
                                                !status.busy,
                                            )
                                        }
                                        .when(!status.busy, |btn| {
                                            btn.on_click(cx.listener(|this, _, _, cx| {
                                                this.confirm_reset_recovery_key(cx);
                                            }))
                                        }),
                                    ),
                            ),
                    )
                }),
        )
        .into_any_element()
}

fn render_security_status_cell(
    label: &'static str,
    badge: RecoveryBadgeSpec,
    hue: Option<SemanticHue>,
) -> AnyElement {
    let (bg, border, fg) = match hue {
        Some(h) => {
            let tone = semantic::tone(h);
            (
                semantic_rgb(tone.bg),
                semantic_rgb(tone.border),
                semantic_rgb(tone.fg),
            )
        }
        None => (
            mono_rgb(palette::BG_ELEVATED),
            mono_rgb(palette::BORDER_SUBTLE),
            mono_rgb(palette::TEXT_MUTED),
        ),
    };
    div()
        .flex_1()
        .min_w_0()
        .p(px(spacing::SPACE_2))
        .bg(mono_rgb(palette::BG_BASE))
        .border_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spacing::SPACE_2))
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_2XS))
                .text_color(mono_rgb(palette::TEXT_MUTED))
                .child(label),
        )
        .child(
            div()
                .px(px(spacing::SPACE_2))
                .py(px(spacing::SPACE_MICRO))
                .bg(bg)
                .border_1()
                .border_color(border)
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_2XS))
                .font_weight(FontWeight::BOLD)
                .text_color(fg)
                .child(badge.label),
        )
        .into_any_element()
}

fn render_privacy_cache_section(
    settings: CacheSettings,
    stats: ratrix_core::CacheStats,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let ram_only_effective = stats.effective_private_mode == PrivateCacheMode::RamOnly;
    let ram_only_requested = settings.private_mode == PrivateCacheMode::RamOnly;
    let keyring_available = stats.keyring_available;
    let forced_ram_only = !keyring_available;

    let toggle_label = if forced_ram_only {
        "On (Forced)"
    } else if ram_only_effective {
        "On"
    } else {
        "Off"
    };

    let keyring_badge = if keyring_available {
        "Keyring Ready"
    } else {
        "Keyring Unavailable — Forced RAM-Only"
    };

    let on_text_color = if ram_only_effective {
        palette::TEXT_PRIMARY
    } else {
        palette::TEXT_MUTED
    };
    let off_text_color = if !ram_only_effective {
        palette::TEXT_PRIMARY
    } else {
        palette::TEXT_MUTED
    };

    let next_mode = if ram_only_requested {
        PrivateCacheMode::EncryptedAtRest
    } else {
        PrivateCacheMode::RamOnly
    };

    let private_usage_text = if ram_only_effective {
        format!(
            "RAM buffer: {}",
            format_byte_size(stats.private_ram_bytes_used)
        )
    } else {
        format!(
            "Encrypted disk: {} · RAM: {}",
            format_byte_size(stats.private_disk_bytes_used),
            format_byte_size(stats.private_ram_bytes_used)
        )
    };

    let public_usage_text = format!(
        "Used: {} / {} MB ({} items)",
        format_byte_size(stats.public_bytes_used),
        settings.public_max_mb,
        stats.public_item_count
    );

    let preset_buttons: Vec<AnyElement> = PUBLIC_CACHE_PRESETS_MB
        .into_iter()
        .map(|mb| {
            let is_active = settings.public_max_mb == mb;
            mono_toggle_button(
                SharedString::from(format!("settings-public-cap-{mb}")),
                SharedString::from(format!("{mb} MB")),
                is_active,
            )
            .on_click(cx.listener(move |this, _, _, _| {
                this.dispatch(CoreCommand::SetPublicCacheMaxMb(mb));
            }))
            .into_any_element()
        })
        .collect();

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_4))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(mono_section_overline("Privacy & Media Cache"))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(if keyring_available {
                            palette::TEXT_SECONDARY
                        } else {
                            palette::PURE_WHITE
                        }))
                        .child(keyring_badge),
                ),
        )
        // Private Room Media Tier Section
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing::SPACE_3))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_SM))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child("Private Room Media — RAM-Only Mode"),
                        )
                        .child(
                            mono_toggle_button(
                                "settings-toggle-private-ram-only",
                                toggle_label,
                                ram_only_effective,
                            )
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .when(!forced_ram_only, |btn| {
                                btn.on_click(cx.listener(move |this, _, _, _| {
                                    this.dispatch(CoreCommand::SetPrivateCacheMode(next_mode));
                                }))
                            }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_1))
                        .child(render_on_off_description_row(
                            "On",
                            CacheSettings::PRIVATE_RAM_ONLY_ON_DESCRIPTION,
                            on_text_color,
                        ))
                        .child(render_on_off_description_row(
                            "Off",
                            CacheSettings::PRIVATE_RAM_ONLY_OFF_DESCRIPTION,
                            off_text_color,
                        )),
                )
                .child(
                    div()
                        .pt(px(spacing::SPACE_1))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing::SPACE_3))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(SharedString::from(private_usage_text)),
                        )
                        .child(
                            mono_ghost_button("settings-wipe-private-cache", "Wipe Private Cache")
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.wipe_private_cache(window, cx);
                                })),
                        ),
                ),
        )
        .child(mono_hairline_h())
        // Public Asset LRU Disk Cache Section
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_SM))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child("Public Asset LRU Disk Cache (Emojis / Stickers / Audio)"),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child(SharedString::from(public_usage_text)),
                        ),
                )
                .child(
                    div()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_SM))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child(CacheSettings::PUBLIC_CACHE_DESCRIPTION),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .flex_wrap()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .flex_wrap()
                                .gap(px(spacing::SPACE_1))
                                .children(preset_buttons),
                        )
                        .child(
                            mono_ghost_button("settings-clear-public-cache", "Clear Public Cache")
                                .on_click(cx.listener(|this, _, _, _| {
                                    this.dispatch(CoreCommand::ClearPublicCache);
                                })),
                        ),
                ),
        )
        .into_any_element()
}

fn render_system_toggle_card(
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

fn render_on_off_description_row(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_graphics_encoding_tab_requests_runtime_encoder_probe() {
        let requesting: Vec<SettingsTab> = SettingsTab::ALL
            .into_iter()
            .filter(|tab| tab.needs_runtime_encoders())
            .collect();
        assert_eq!(requesting, [SettingsTab::GraphicsEncoding]);
    }

    #[test]
    fn recovery_state_badge_maps_all_four_variants() {
        assert_eq!(
            recovery_state_badge(RecoveryStateKind::Enabled),
            RecoveryBadgeSpec {
                label: "ENABLED",
                emphasized: true,
            }
        );
        assert_eq!(
            recovery_state_badge(RecoveryStateKind::Incomplete),
            RecoveryBadgeSpec {
                label: "INCOMPLETE",
                emphasized: false,
            }
        );
        assert_eq!(
            recovery_state_badge(RecoveryStateKind::Disabled),
            RecoveryBadgeSpec {
                label: "DISABLED",
                emphasized: false,
            }
        );
        assert_eq!(
            recovery_state_badge(RecoveryStateKind::Unknown),
            RecoveryBadgeSpec {
                label: "UNKNOWN",
                emphasized: false,
            }
        );
    }

    #[test]
    fn recovery_reset_confirm_state_guards_busy_and_dispatches_reset_command() {
        let mut confirm = RecoveryResetConfirmState::default();
        assert!(!confirm.armed);
        assert_eq!(confirm.confirm(false), None);

        // Cannot arm while busy.
        assert!(!confirm.arm(true));
        assert!(!confirm.armed);

        // Arming when idle succeeds; cancel clears it.
        assert!(confirm.arm(false));
        assert!(confirm.armed);
        confirm.cancel();
        assert!(!confirm.armed);

        // Arm and confirm while busy does not consume or emit.
        assert!(confirm.arm(false));
        assert_eq!(confirm.confirm(true), None);
        assert!(confirm.armed);

        // Confirm while idle emits ResetRecoveryKey and disarms.
        assert_eq!(confirm.confirm(false), Some(CoreCommand::ResetRecoveryKey));
        assert!(!confirm.armed);

        assert_eq!(
            RecoveryResetConfirmState::trigger_label(RecoveryStateKind::Disabled),
            "[ENABLE RECOVERY]"
        );
        assert_eq!(
            RecoveryResetConfirmState::trigger_label(RecoveryStateKind::Enabled),
            "[RESET RECOVERY KEY]"
        );
        assert_eq!(
            RecoveryResetConfirmState::confirm_label(RecoveryStateKind::Disabled),
            "[CONFIRM ENABLE]"
        );
        assert_eq!(
            RecoveryResetConfirmState::confirm_label(RecoveryStateKind::Incomplete),
            "[CONFIRM RESET]"
        );
    }

    #[test]
    fn can_submit_recovery_key_requires_non_blank_and_idle() {
        assert!(!can_submit_recovery_key("", false));
        assert!(!can_submit_recovery_key("   \t\n ", false));
        assert!(!can_submit_recovery_key("EsTc-1234", true));
        assert!(can_submit_recovery_key("  EsTc-1234  ", false));
    }

    #[test]
    fn security_sas_fallback_spec_surfaces_emoji_verification_when_unverified_or_after_recovery_error(
    ) {
        let unverified = RecoveryStatusSnapshot {
            state: RecoveryStateKind::Incomplete,
            is_cross_signing_ready: true,
            is_backup_enabled: true,
            is_current_device_verified: false,
            busy: false,
            last_error: None,
            generated_recovery_key: None,
        };
        let unverified_spec = security_sas_fallback_spec(Some(" @alice:localhost "), &unverified);
        assert!(unverified_spec.prominent);
        assert!(!unverified_spec.show_in_error_banner);
        assert_eq!(
            unverified_spec.button_label,
            "Verify with Another Device (Emoji)"
        );
        assert_eq!(
            unverified_spec.command,
            Some(CoreCommand::RequestDeviceVerification {
                user_id: "@alice:localhost".to_owned(),
                device_id: String::new(),
            })
        );

        let after_error = RecoveryStatusSnapshot {
            last_error: Some("This recovery key does not match...".to_owned()),
            is_current_device_verified: true,
            ..unverified.clone()
        };
        let error_spec = security_sas_fallback_spec(Some("@alice:localhost"), &after_error);
        assert!(error_spec.prominent);
        assert!(error_spec.show_in_error_banner);
        assert_eq!(
            error_spec.command,
            Some(CoreCommand::RequestDeviceVerification {
                user_id: "@alice:localhost".to_owned(),
                device_id: String::new(),
            })
        );

        let verified_clean = RecoveryStatusSnapshot {
            state: RecoveryStateKind::Enabled,
            is_cross_signing_ready: true,
            is_backup_enabled: true,
            is_current_device_verified: true,
            busy: false,
            last_error: None,
            generated_recovery_key: None,
        };
        let clean_spec = security_sas_fallback_spec(Some("@alice:localhost"), &verified_clean);
        assert!(!clean_spec.prominent);
        assert!(!clean_spec.show_in_error_banner);
        assert!(clean_spec.command.is_some());

        let logged_out_spec = security_sas_fallback_spec(None, &after_error);
        assert_eq!(logged_out_spec.command, None);
        assert!(!logged_out_spec.show_in_error_banner);
        let blank_user_spec = security_sas_fallback_spec(Some("   "), &after_error);
        assert_eq!(blank_user_spec.command, None);
        assert!(!blank_user_spec.show_in_error_banner);
    }

    #[test]
    fn vad_toggle_preserves_configured_threshold_and_holdover() {
        let mut rtc = UiRtcState {
            voice_input_mode: UiVoiceInputMode::VoiceActivity {
                threshold_dbfs: -58.0,
                holdover_ms: 400,
                auto_sensitivity: false,
            },
            last_vad_threshold_dbfs: -58.0,
            last_vad_holdover_ms: 400,
            last_vad_auto_sensitivity: false,
            ..Default::default()
        };

        assert_eq!(
            vad_mode_for_toggle(&rtc),
            UiVoiceInputMode::VoiceActivity {
                threshold_dbfs: -58.0,
                holdover_ms: 400,
                auto_sensitivity: false,
            }
        );

        // Switching away to OpenMic or PTT and back to VAD preserves -58 dBFS / 400 ms / manual.
        rtc.voice_input_mode = UiVoiceInputMode::OpenMic;
        assert_eq!(
            vad_mode_for_toggle(&rtc),
            UiVoiceInputMode::VoiceActivity {
                threshold_dbfs: -58.0,
                holdover_ms: 400,
                auto_sensitivity: false,
            }
        );

        rtc.voice_input_mode = UiVoiceInputMode::PushToTalk {
            release_delay_ms: 120,
        };
        assert_eq!(
            vad_mode_for_toggle(&rtc),
            UiVoiceInputMode::VoiceActivity {
                threshold_dbfs: -58.0,
                holdover_ms: 400,
                auto_sensitivity: false,
            }
        );
    }

    #[test]
    fn update_progress_formatting_helpers_handle_bytes_eta_and_ratio() {
        assert_eq!(format_update_bytes(512), "512 B");
        assert_eq!(format_update_bytes(2048), "2 KB");
        assert_eq!(format_update_bytes(5 * 1024 * 1024 + 512 * 1024), "5.5 MB");
        assert_eq!(format_update_bytes(2 * 1024 * 1024 * 1024), "2.0 GB");

        assert_eq!(format_update_eta(0), "00:00");
        assert_eq!(format_update_eta(65), "01:05");
        assert_eq!(format_update_eta(3661), "01:01:01");

        assert_eq!(compute_update_progress_ratio(0, None), 0.0);
        assert_eq!(compute_update_progress_ratio(10, Some(0)), 0.0);
        assert!((compute_update_progress_ratio(50, Some(100)) - 0.5).abs() < f32::EPSILON);
        assert_eq!(compute_update_progress_ratio(200, Some(100)), 1.0);
    }
}
