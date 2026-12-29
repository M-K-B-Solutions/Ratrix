//! Settings modal General tab: layout, system toggles, diagnostics, and updates/about.

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, SharedString};
use ratrix_core::{CoreCommand, LayoutMode, SystemSettings};
use ratrix_theme::{palette, semantic, spacing, typography, SemanticHue};

use crate::{
    desktop_bridge::DesktopCommand,
    shell::{RatrixShell, UpdateDownloadStage, UpdateUiCommand},
    style::{
        mono_cta_button, mono_disabled_button, mono_framed_action_button, mono_ghost_button,
        mono_rgb, mono_section_overline, mono_toggle_button, semantic_badge, semantic_rgb,
    },
};

use super::*;

pub(super) fn render_general_tab(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UpdateInstalledBannerSpec {
    pub message: String,
    pub button_label: &'static str,
    pub command: UpdateUiCommand,
}

/// Returns the post-install restart confirmation spec when an in-app update is installed and
/// waiting for the user to trigger restart.
pub(super) fn update_installed_banner_spec(
    stage: &UpdateDownloadStage,
) -> Option<UpdateInstalledBannerSpec> {
    match stage {
        UpdateDownloadStage::InstalledPendingRestart { version } => {
            Some(UpdateInstalledBannerSpec {
                message: format!(
                    "Update installed ({version}) — restart Ratrix to finish applying."
                ),
                button_label: "[RESTART NOW]",
                command: UpdateUiCommand::RestartNow,
            })
        }
        _ => None,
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
    let installed_spec = update_installed_banner_spec(&stage);
    let status_line = if checking {
        "Checking GitHub Releases...".to_owned()
    } else if let UpdateDownloadStage::InstalledPendingRestart { ref version } = stage {
        format!("Update installed ({version}) — restart required")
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
            | UpdateDownloadStage::InstalledPendingRestart { .. }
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
            UpdateDownloadStage::InstalledPendingRestart { .. } => {
                let spec = installed_spec.expect("matched InstalledPendingRestart");
                let cmd = spec.command;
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
                                .child(semantic_badge("[INSTALLED]", SemanticHue::Ok))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .overflow_hidden()
                                        .child(SharedString::from(spec.message)),
                                ),
                        )
                        .child(
                            mono_cta_button("settings-update-restart-btn", spec.button_label, true)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.send_update_command(cmd.clone());
                                    cx.notify();
                                })),
                        )
                        .into_any_element(),
                )
            }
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
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child(SharedString::from(format!(
                                    "v{} · {}",
                                    upd.current_version, upd.install_method_label
                                ))),
                        )
                        .child(
                            mono_ghost_button("settings-whats-new-btn", "[WHAT'S NEW]").on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.open_whats_new_modal(cx);
                                }),
                            ),
                        ),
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
