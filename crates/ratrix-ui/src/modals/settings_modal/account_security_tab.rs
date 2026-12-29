//! Settings modal Account & Security tabs: profile, devices, ignored users, and E2EE recovery.

use gpui::{div, prelude::*, px, AnyElement, ClipboardItem, Context, FontWeight, SharedString};
use ratrix_core::{CoreCommand, RecoveryStateKind, RoomKeyBackupOpResult};
use ratrix_theme::{palette, semantic, spacing, typography, SemanticHue};

use crate::{
    shell::RatrixShell,
    style::{
        mono_cta_button, mono_framed_action_button, mono_ghost_button, mono_hairline_h, mono_rgb,
        mono_section_overline, semantic_danger_button, semantic_rgb,
    },
    views::account_settings::{
        render_account_devices_section, render_account_profile_section,
        render_ignored_users_section,
    },
};

use super::*;

pub(super) fn render_account_tab(
    shell: &mut RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let Some(meta) = shell.state().auth.session().cloned() else {
        return div().into_any_element();
    };
    let (cross_tag, cross_color) = if meta.cross_signing_ready {
        ("Cross-Signing Ready", semantic_rgb(semantic::OK_FG))
    } else {
        ("Cross-Signing Missing", semantic_rgb(semantic::WARN_FG))
    };

    let profile_section = render_account_profile_section(shell, cx);
    let devices_section = render_account_devices_section(shell, cx);
    let ignored_section = render_ignored_users_section(shell, cx);

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_4))
        .child(profile_section)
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
        .child(devices_section)
        .child(mono_hairline_h())
        .child(ignored_section)
        .into_any_element()
}

pub(super) fn render_security_tab(
    shell: &RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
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
        .child(mono_hairline_h())
        .child(render_manual_room_key_backup_section(shell, cx))
        .into_any_element()
}

fn render_manual_room_key_backup_section(
    shell: &RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let backup = &shell.state().room_key_backup;
    let form = &shell.room_key_backup_form;
    let busy = backup.busy;
    let export_path_label = form
        .export_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "No export file selected".to_owned());
    let import_path_label = form
        .import_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "No backup file selected".to_owned());
    let export_revealed = form.export_revealed;
    let import_revealed = form.import_revealed;

    let error_msg = form
        .local_validation_error
        .clone()
        .or_else(|| backup.last_error.clone());
    let success_msg = match &backup.last_result {
        Some(RoomKeyBackupOpResult::Exported { path }) => {
            Some(format!("Exported E2EE room keys to {path}."))
        }
        Some(RoomKeyBackupOpResult::Imported {
            imported_count,
            total_count,
        }) => Some(format!(
            "Imported {imported_count} of {total_count} E2EE room keys."
        )),
        None => None,
    };

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_3))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(mono_section_overline(
                    "MANUAL ROOM KEY BACKUP (EXPORT / IMPORT)",
                ))
                .when(busy, |row| {
                    row.child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .child("WORKING..."),
                    )
                }),
        )
        .child(
            div()
                .font_family(typography::FONT_UI_SANS)
                .text_size(px(typography::TEXT_XS))
                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                .child("Export or import passphrase-encrypted Matrix E2EE room keys (compatible with Element Web/Desktop key backups)."),
        )
        .when_some(error_msg, |col, err| {
            col.child(
                div()
                    .px(px(spacing::SPACE_3))
                    .py(px(spacing::SPACE_2))
                    .bg(semantic_rgb(semantic::DANGER_BG))
                    .border_1()
                    .border_color(semantic_rgb(semantic::DANGER_BORDER))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .text_color(semantic_rgb(semantic::DANGER_FG))
                    .child(SharedString::from(format!("[ERROR] {err}"))),
            )
        })
        .when_some(success_msg, |col, msg| {
            col.child(
                div()
                    .px(px(spacing::SPACE_3))
                    .py(px(spacing::SPACE_2))
                    .bg(semantic_rgb(semantic::OK_BG))
                    .border_1()
                    .border_color(semantic_rgb(semantic::OK_BORDER))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .text_color(semantic_rgb(semantic::OK_FG))
                    .child(SharedString::from(format!("[OK] {msg}"))),
            )
        })
        // Export card
        .child(
            div()
                .p(px(spacing::SPACE_3))
                .bg(mono_rgb(palette::BG_BASE))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child("EXPORT ROOM KEYS"),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(SharedString::from(export_path_label)),
                        )
                        .child(
                            mono_framed_action_button(
                                "security-choose-export-file-btn",
                                "[CHOOSE FILE...]",
                            )
                            .when(!busy, |btn| {
                                btn.on_click(cx.listener(|this, _, _, cx| {
                                    this.prompt_export_room_keys_path(cx);
                                }))
                            }),
                        ),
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
                                .child(form.export_passphrase_input.clone()),
                        )
                        .child(
                            mono_ghost_button(
                                "security-toggle-export-reveal-btn",
                                if export_revealed { "[HIDE]" } else { "[SHOW]" },
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.room_key_backup_form.export_revealed =
                                    !this.room_key_backup_form.export_revealed;
                                let masked = !this.room_key_backup_form.export_revealed;
                                this.room_key_backup_form
                                    .export_passphrase_input
                                    .update(cx, |inp, cx| inp.set_masked(masked, cx));
                                this.room_key_backup_form
                                    .export_confirm_input
                                    .update(cx, |inp, cx| inp.set_masked(masked, cx));
                                cx.notify();
                            })),
                        ),
                )
                .child(form.export_confirm_input.clone())
                .child(
                    div().flex().justify_end().child(
                        mono_cta_button(
                            "security-export-room-keys-btn",
                            if busy { "WORKING..." } else { "[EXPORT KEYS]" },
                            !busy,
                        )
                        .when(!busy, |btn| {
                            btn.on_click(cx.listener(|this, _, _, cx| {
                                this.submit_export_room_keys(cx);
                            }))
                        }),
                    ),
                ),
        )
        // Import card
        .child(
            div()
                .p(px(spacing::SPACE_3))
                .bg(mono_rgb(palette::BG_BASE))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child("IMPORT ROOM KEYS"),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(SharedString::from(import_path_label)),
                        )
                        .child(
                            mono_framed_action_button(
                                "security-choose-import-file-btn",
                                "[CHOOSE FILE...]",
                            )
                            .when(!busy, |btn| {
                                btn.on_click(cx.listener(|this, _, _, cx| {
                                    this.prompt_import_room_keys_path(cx);
                                }))
                            }),
                        ),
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
                                .child(form.import_passphrase_input.clone()),
                        )
                        .child(
                            mono_ghost_button(
                                "security-toggle-import-reveal-btn",
                                if import_revealed { "[HIDE]" } else { "[SHOW]" },
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.room_key_backup_form.import_revealed =
                                    !this.room_key_backup_form.import_revealed;
                                let masked = !this.room_key_backup_form.import_revealed;
                                this.room_key_backup_form
                                    .import_passphrase_input
                                    .update(cx, |inp, cx| inp.set_masked(masked, cx));
                                cx.notify();
                            })),
                        ),
                )
                .child(
                    div().flex().justify_end().child(
                        mono_cta_button(
                            "security-import-room-keys-btn",
                            if busy { "WORKING..." } else { "[IMPORT KEYS]" },
                            !busy,
                        )
                        .when(!busy, |btn| {
                            btn.on_click(cx.listener(|this, _, _, cx| {
                                this.submit_import_room_keys(cx);
                            }))
                        }),
                    ),
                ),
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
