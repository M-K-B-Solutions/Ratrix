use super::*;
use crate::rtc_bridge::UiRtcState;
use crate::{UpdateDownloadStage, UpdateUiCommand};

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
fn security_sas_fallback_spec_surfaces_emoji_verification_when_unverified_or_after_recovery_error()
{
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

#[test]
fn installed_pending_restart_spec_shows_restart_now_command() {
    assert_eq!(
        general_tab::update_installed_banner_spec(&UpdateDownloadStage::Idle),
        None
    );
    assert_eq!(
        general_tab::update_installed_banner_spec(&UpdateDownloadStage::Applying),
        None
    );
    assert_eq!(
        general_tab::update_installed_banner_spec(&UpdateDownloadStage::Failed {
            message: "err".to_owned(),
        }),
        None
    );

    let spec =
        general_tab::update_installed_banner_spec(&UpdateDownloadStage::InstalledPendingRestart {
            version: "v0.4.12".to_owned(),
        })
        .expect("InstalledPendingRestart must yield restart spec");
    assert_eq!(spec.button_label, "[RESTART NOW]");
    assert_eq!(spec.command, UpdateUiCommand::RestartNow);
    assert!(
        spec.message.contains("v0.4.12"),
        "expected version in message: {}",
        spec.message
    );
}
