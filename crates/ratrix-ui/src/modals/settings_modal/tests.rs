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

#[test]
fn update_primary_action_spec_uses_single_update_button_with_no_intermediate_install_step() {
    // No available version -> no primary button.
    assert_eq!(
        general_tab::update_primary_action_spec(true, None, &UpdateDownloadStage::Idle),
        None
    );
    assert_eq!(
        general_tab::update_primary_action_spec(false, None, &UpdateDownloadStage::Idle),
        None
    );

    // In-app eligible methods show a single `[UPDATE]` button while Idle.
    let idle_in_app =
        general_tab::update_primary_action_spec(true, Some("v0.5.1"), &UpdateDownloadStage::Idle)
            .expect("Idle in-app must show [UPDATE]");
    assert_eq!(idle_in_app.label, "[UPDATE]");
    assert!(idle_in_app.starts_in_app);

    // During download/verify/install/pending-restart/failed, primary button is hidden
    // (no separate `[INSTALL]` click exists; `[RETRY]` and `[RESTART NOW]` live in stage detail).
    for stage in [
        UpdateDownloadStage::FetchingManifest,
        UpdateDownloadStage::Downloading {
            asset_name: "ratrix.AppImage".to_owned(),
            downloaded_bytes: 50,
            total_bytes: Some(100),
            bytes_per_sec: Some(10),
            eta_secs: Some(5),
        },
        UpdateDownloadStage::VerifyingSignature,
        UpdateDownloadStage::VerifyingChecksum,
        UpdateDownloadStage::Applying,
        UpdateDownloadStage::InstalledPendingRestart {
            version: "v0.5.1".to_owned(),
        },
        UpdateDownloadStage::Failed {
            message: "SHA-256 mismatch".to_owned(),
        },
    ] {
        assert_eq!(
            general_tab::update_primary_action_spec(true, Some("v0.5.1"), &stage),
            None,
            "stage {stage:?} must not show primary button"
        );
    }

    // Non-in-app methods keep `[UPDATE]` calling the external/terminal action.
    let external =
        general_tab::update_primary_action_spec(false, Some("v0.5.1"), &UpdateDownloadStage::Idle)
            .expect("non-in-app must show [UPDATE]");
    assert_eq!(external.label, "[UPDATE]");
    assert!(!external.starts_in_app);
}

#[test]
fn graphics_tab_active_renderer_row_displays_adapter_backend_and_software_badge_iff_software() {
    use crate::rtc_bridge::UiActiveRendererInfo;

    // Missing snapshot shows neutral detecting placeholder without software warning badge.
    let pending = graphics_tab::build_active_renderer_row_spec(None);
    assert_eq!(pending.label, "UI RENDERER");
    assert!(!pending.show_software_fallback_badge);
    assert_eq!(pending.warning_badge_label, None);

    // Hardware Vulkan adapter displays `<Adapter Name> · <Backend>` and hides warning badge.
    let hw_vulkan = UiActiveRendererInfo {
        adapter_name: "NVIDIA GeForce RTX 4070".to_owned(),
        backend: "Vulkan".to_owned(),
        device_type: "Discrete GPU".to_owned(),
        driver_name: "NVIDIA".to_owned(),
        driver_info: "570.124".to_owned(),
        is_software_fallback: false,
    };
    let hw_spec = graphics_tab::build_active_renderer_row_spec(Some(&hw_vulkan));
    assert_eq!(hw_spec.label, "UI RENDERER");
    assert_eq!(hw_spec.value, "NVIDIA GeForce RTX 4070 · Vulkan");
    assert_eq!(
        hw_spec.detail.as_deref(),
        Some("Discrete GPU · Driver: NVIDIA")
    );
    assert!(!hw_spec.show_software_fallback_badge);
    assert_eq!(hw_spec.warning_badge_label, None);

    // Software fallback adapter displays `<Adapter Name> · <Backend>` AND `[SOFTWARE FALLBACK]`.
    let sw_llvmpipe = UiActiveRendererInfo {
        adapter_name: "llvmpipe (LLVM 19.1.0, 256 bits)".to_owned(),
        backend: "OpenGL".to_owned(),
        device_type: "CPU".to_owned(),
        driver_name: "Mesa".to_owned(),
        driver_info: "25.0.0".to_owned(),
        is_software_fallback: true,
    };
    let sw_spec = graphics_tab::build_active_renderer_row_spec(Some(&sw_llvmpipe));
    assert_eq!(sw_spec.label, "UI RENDERER");
    assert_eq!(sw_spec.value, "llvmpipe (LLVM 19.1.0, 256 bits) · OpenGL");
    assert!(sw_spec.show_software_fallback_badge);
    assert_eq!(sw_spec.warning_badge_label, Some("[SOFTWARE FALLBACK]"));

    // Windows / GPUI GpuSpecs fallback helper detects software names even if flag is false.
    let warp_info = UiActiveRendererInfo::from_gpui_specs(
        gpui::GpuSpecs {
            is_software_emulated: false,
            device_name: "Microsoft Basic Render Driver".to_owned(),
            driver_name: "Microsoft".to_owned(),
            driver_info: "10.0".to_owned(),
        },
        "Direct3D 11",
    );
    assert!(warp_info.is_software_fallback);
    let warp_spec = graphics_tab::build_active_renderer_row_spec(Some(&warp_info));
    assert_eq!(
        warp_spec.value,
        "Microsoft Basic Render Driver · Direct3D 11"
    );
    assert!(warp_spec.show_software_fallback_badge);
    assert_eq!(warp_spec.warning_badge_label, Some("[SOFTWARE FALLBACK]"));
}

#[test]
fn manual_room_key_backup_form_validation_enforces_path_and_passphrase_match() {
    let p = std::path::Path::new("/tmp/ratrix-keys.txt");

    // Export validation: requires path, non-empty passphrase, and exact confirmation match.
    assert!(validate_export_key_form(None, "secret", "secret").is_err());
    assert!(validate_export_key_form(Some(std::path::Path::new("")), "secret", "secret").is_err());
    assert!(validate_export_key_form(Some(p), "   ", "   ").is_err());
    let mismatch =
        validate_export_key_form(Some(p), "secret-1", "secret-2").expect_err("mismatch guard");
    assert!(mismatch.contains("match"));
    assert!(validate_export_key_form(Some(p), "secret-1", "secret-1").is_ok());

    // Import validation: requires path and non-empty passphrase.
    assert!(validate_import_key_form(None, "secret").is_err());
    assert!(validate_import_key_form(Some(p), "   ").is_err());
    assert!(validate_import_key_form(Some(p), "secret").is_ok());
}
