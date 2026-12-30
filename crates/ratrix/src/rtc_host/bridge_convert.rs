//! Pure conversions between `ratrix-media` / `ratrix-rtc` domain types
//! and `ratrix-ui::rtc_bridge` UI-mirror DTOs.

use std::collections::BTreeMap;

use ratrix_media::{
    sanitize_cue_sounds_volume, DualShareConfig, DualShareFocusMode, DualShareLayout,
    DualShareSlot, DualShareSlotStatus, EncoderBackend, EncoderCapability,
    GlobalHotkeyBackendStatus, GlobalHotkeyChord, GlobalHotkeyModifiers, GpuClass, GpuInfo,
    GpuVendor, HardwareCapabilities, PipCorner, PipScale, ScreenshareAudioFilter,
    ScreenshareAudioFilterMode, VideoCodec,
};
use ratrix_rtc::{
    validate_mic_input_gain, CallConnectionState, CallE2eeStatus, CallTelemetry, FrameRatePreset,
    ParticipantState, ResolutionPreset, ResolvedScreensharePlan, RtcState, ScreenshareConfig,
    VoiceInputMode, VoiceProfile,
};
use ratrix_ui::{
    GlobalHotkeysStatus, KeyChord, KeybindAction, UiAudioDeviceInfo, UiCallConnectionState,
    UiCallE2eeStatus, UiCallTakeoverPrompt, UiCallTelemetry, UiDualShareConfig,
    UiDualShareFocusMode, UiDualShareLayout, UiDualShareSlot, UiDualShareSlotStatus,
    UiEncoderBackend, UiEncoderCapability, UiFrameRatePreset, UiGpuClass, UiGpuInfo, UiGpuVendor,
    UiGraphicsPrefs, UiHardwareCapabilities, UiParticipantAudio, UiParticipantState, UiPipCorner,
    UiPipScale, UiResolutionPreset, UiResolvedScreensharePlan, UiRtcState,
    UiScreenshareAudioFilter, UiScreenshareAudioFilterMode, UiScreenshareConfig, UiVideoCodec,
    UiVoiceInputMode, UiVoiceProfile,
};

use crate::prefs::PersistedRtcPrefs;

pub(super) fn merge_core_rtc_state(
    ui: &mut UiRtcState,
    core: &RtcState,
    host_caps: &HardwareCapabilities,
    prefs: &PersistedRtcPrefs,
    active_startup_gpu_id: &Option<String>,
) {
    ui.connection = from_connection_state(&core.connection);
    ui.active_room_id = core.active_room_id.clone();
    ui.local_participant_id = core.local_participant_id.clone();
    ui.mic_muted = core.mic_muted;
    ui.mic_force_muted_by_room = core.mic_force_muted_by_room;
    ui.deafened = core.deafened;
    ui.call_join_blocked_rooms = core.call_join_blocked_rooms.clone();
    ui.voice_profile = from_voice_profile(core.voice_profile);
    ui.voice_input_mode = from_voice_input_mode(core.voice_input_mode);
    if let UiVoiceInputMode::VoiceActivity {
        threshold_dbfs,
        holdover_ms,
        auto_sensitivity,
    } = ui.voice_input_mode
    {
        ui.last_vad_threshold_dbfs = threshold_dbfs;
        ui.last_vad_holdover_ms = holdover_ms;
        ui.last_vad_auto_sensitivity = auto_sensitivity;
    }
    ui.ptt_pressed = core.ptt_pressed;
    ui.active_screenshare = core
        .active_screenshare
        .as_ref()
        .map(from_resolved_screenshare_plan);
    ui.local_screenshare_audio_active = core.local_screenshare_audio_active;
    ui.screenshare_audio_filter = from_screenshare_audio_filter(&core.screenshare_audio_filter);
    ui.quick_share = prefs.quick_share.sanitized();
    ui.local_testing_mic = core.local_testing_mic;
    ui.participants = core
        .participants
        .iter()
        .map(|(k, v)| (k.clone(), from_participant_state(v)))
        .collect::<BTreeMap<_, _>>();
    ui.remote_departed_at_ms = core.remote_departed_at_ms.clone();
    ui.telemetry = from_call_telemetry(&core.telemetry);
    ui.hardware = from_hardware_caps(host_caps);
    ui.graphics_prefs = from_graphics_prefs(prefs, active_startup_gpu_id.clone());
    ui.selected_audio_input = prefs.selected_audio_input.clone();
    ui.selected_audio_output = prefs.selected_audio_output.clone();
    ui.noise_suppression_enabled = prefs.noise_suppression_enabled;
    ui.auto_watch_screenshares = prefs.auto_watch_screenshares;
    ui.mic_input_gain = validate_mic_input_gain(prefs.mic_input_gain);
    ui.soundboard_master_volume = core.soundboard_master_volume;
    ui.soundboard_muted_users = core.soundboard_muted_users.clone();
    ui.cue_sounds_volume = sanitize_cue_sounds_volume(prefs.cue_sounds_volume);
    ui.cue_join_leave_enabled = prefs.cue_join_leave_enabled;
    ui.cue_mute_deafen_enabled = prefs.cue_mute_deafen_enabled;
    ui.cue_ringtone_enabled = prefs.cue_ringtone_enabled;
    ui.call_notice = core.call_notice.clone();
    ui.mic_unavailable_warning = core.mic_unavailable_warning.clone();
    ui.pending_takeover_prompt =
        core.pending_takeover_prompt
            .as_ref()
            .map(|p| UiCallTakeoverPrompt {
                room_id: p.room_id.clone(),
                other_device_ids: p.other_device_ids.clone(),
                message: p.message.clone(),
            });
    ui.last_error = core.last_error.clone();
}

pub(super) fn to_media_hotkey_chord(chord: &KeyChord) -> Option<GlobalHotkeyChord> {
    GlobalHotkeyChord::new(
        GlobalHotkeyModifiers {
            control: chord.modifiers.control,
            alt: chord.modifiers.alt,
            shift: chord.modifiers.shift,
            platform: chord.modifiers.platform,
        },
        &chord.key,
    )
}

pub(super) fn from_global_hotkey_backend_status(
    status: &GlobalHotkeyBackendStatus,
) -> GlobalHotkeysStatus {
    match status {
        GlobalHotkeyBackendStatus::Inactive => GlobalHotkeysStatus::Inactive,
        GlobalHotkeyBackendStatus::Active {
            backend,
            registered_ids,
        } => GlobalHotkeysStatus::Active {
            backend: backend.clone(),
            registered_count: registered_ids.len(),
        },
        GlobalHotkeyBackendStatus::PortalConfigured {
            registered_ids,
            can_configure_in_portal,
            bound_triggers,
        } => {
            let mapped_triggers = bound_triggers
                .iter()
                .filter_map(|(id, trigger)| {
                    KeybindAction::from_global_shortcut_id(id)
                        .map(|action| (action, trigger.clone()))
                })
                .collect();
            GlobalHotkeysStatus::PortalConfigured {
                registered_count: registered_ids.len(),
                can_configure_in_portal: *can_configure_in_portal,
                bound_triggers: mapped_triggers,
            }
        }
        GlobalHotkeyBackendStatus::Unsupported { reason } => GlobalHotkeysStatus::Unsupported {
            reason: reason.clone(),
        },
        GlobalHotkeyBackendStatus::Conflict {
            backend,
            conflict_ids,
            registered_ids,
            detail,
        } => {
            let actions = conflict_ids
                .iter()
                .filter_map(|id| KeybindAction::from_global_shortcut_id(id))
                .collect();
            GlobalHotkeysStatus::Conflict {
                actions,
                backend: backend.clone(),
                registered_count: registered_ids.len(),
                detail: (!detail.trim().is_empty()).then(|| detail.clone()),
            }
        }
    }
}

pub fn from_graphics_prefs(
    prefs: &PersistedRtcPrefs,
    active_startup_ui_gpu_id: Option<String>,
) -> UiGraphicsPrefs {
    UiGraphicsPrefs {
        selected_ui_gpu_id: prefs.selected_ui_gpu_id.clone(),
        selected_ui_gpu_device_id: prefs.selected_ui_gpu_device_id,
        gpu_prompt_completed: prefs.gpu_prompt_completed,
        active_startup_ui_gpu_id,
        default_encoder_backend: prefs.default_encoder_backend.map(from_encoder_backend),
        default_screenshare_codec: prefs.default_screenshare_codec.map(from_video_codec),
    }
}

pub fn from_hardware_caps(caps: &HardwareCapabilities) -> UiHardwareCapabilities {
    UiHardwareCapabilities {
        gpus: caps.gpus.iter().map(from_gpu_info).collect(),
        encoders: caps.encoders.iter().map(from_encoder_cap).collect(),
        audio_inputs: caps
            .audio_inputs
            .iter()
            .map(|d| UiAudioDeviceInfo {
                name: d.name.clone(),
                is_default: d.is_default,
                node_name: d.node_name.clone(),
                is_virtual: d.is_virtual,
            })
            .collect(),
        audio_outputs: caps
            .audio_outputs
            .iter()
            .map(|d| UiAudioDeviceInfo {
                name: d.name.clone(),
                is_default: d.is_default,
                node_name: d.node_name.clone(),
                is_virtual: d.is_virtual,
            })
            .collect(),
        should_prompt_gpu_selection: caps.should_prompt_gpu_selection(),
        recommended_ui_gpu_id: caps.recommended_ui_gpu().map(|g| g.id.clone()),
    }
}

fn from_gpu_info(gpu: &GpuInfo) -> UiGpuInfo {
    let class = match gpu.class {
        GpuClass::Integrated => UiGpuClass::Integrated,
        GpuClass::Discrete => UiGpuClass::Discrete,
        GpuClass::Other => UiGpuClass::Other,
    };
    let vendor = match gpu.vendor {
        GpuVendor::Intel => UiGpuVendor::Intel,
        GpuVendor::Amd => UiGpuVendor::Amd,
        GpuVendor::Nvidia => UiGpuVendor::Nvidia,
        GpuVendor::Other(v) => UiGpuVendor::Other(v),
    };
    UiGpuInfo {
        id: gpu.id.clone(),
        name: gpu.name.clone(),
        vendor,
        vendor_id: gpu.vendor_id,
        device_id: gpu.device_id,
        class,
        dedicated_vram_mb: gpu.dedicated_vram_mb,
        driver_name: gpu.driver_name.clone(),
        tradeoff_description: ratrix_media::ui_gpu_tradeoff_description(gpu.class).to_owned(),
    }
}

fn from_encoder_cap(enc: &EncoderCapability) -> UiEncoderCapability {
    UiEncoderCapability {
        backend: from_encoder_backend(enc.backend),
        display_name: enc.display_name.clone(),
        gpu_id: enc.gpu_id.clone(),
        gpu_class: enc.gpu_class.map(|c| match c {
            GpuClass::Integrated => UiGpuClass::Integrated,
            GpuClass::Discrete => UiGpuClass::Discrete,
            GpuClass::Other => UiGpuClass::Other,
        }),
        supported_codecs: enc
            .supported_codecs
            .iter()
            .copied()
            .map(from_video_codec)
            .collect(),
        vram_fps_tradeoff: enc.vram_fps_tradeoff.clone(),
        is_hardware: enc.is_hardware,
        available: enc.available,
    }
}

pub fn from_video_codec(c: VideoCodec) -> UiVideoCodec {
    match c {
        VideoCodec::H264 => UiVideoCodec::H264,
        VideoCodec::Vp8 => UiVideoCodec::Vp8,
        VideoCodec::Vp9 => UiVideoCodec::Vp9,
        VideoCodec::Av1 => UiVideoCodec::Av1,
    }
}

pub fn to_video_codec(c: UiVideoCodec) -> VideoCodec {
    match c {
        UiVideoCodec::H264 => VideoCodec::H264,
        UiVideoCodec::Vp8 => VideoCodec::Vp8,
        UiVideoCodec::Vp9 => VideoCodec::Vp9,
        UiVideoCodec::Av1 => VideoCodec::Av1,
    }
}

pub fn from_encoder_backend(b: EncoderBackend) -> UiEncoderBackend {
    match b {
        EncoderBackend::Nvenc => UiEncoderBackend::Nvenc,
        EncoderBackend::Vaapi => UiEncoderBackend::Vaapi,
        EncoderBackend::MediaFoundation => UiEncoderBackend::MediaFoundation,
        EncoderBackend::Software => UiEncoderBackend::Software,
    }
}

pub fn to_encoder_backend(b: UiEncoderBackend) -> EncoderBackend {
    match b {
        UiEncoderBackend::Nvenc => EncoderBackend::Nvenc,
        UiEncoderBackend::Vaapi => EncoderBackend::Vaapi,
        UiEncoderBackend::MediaFoundation => EncoderBackend::MediaFoundation,
        UiEncoderBackend::Software => EncoderBackend::Software,
    }
}

pub fn from_voice_profile(p: VoiceProfile) -> UiVoiceProfile {
    match p {
        VoiceProfile::StudioPure => UiVoiceProfile::StudioPure,
        VoiceProfile::Balanced => UiVoiceProfile::Balanced,
    }
}

pub fn to_voice_profile(p: UiVoiceProfile) -> VoiceProfile {
    match p {
        UiVoiceProfile::StudioPure => VoiceProfile::StudioPure,
        UiVoiceProfile::Balanced => VoiceProfile::Balanced,
    }
}

pub fn from_voice_input_mode(m: VoiceInputMode) -> UiVoiceInputMode {
    match m {
        VoiceInputMode::VoiceActivity {
            threshold_dbfs,
            holdover_ms,
            auto_sensitivity,
        } => UiVoiceInputMode::VoiceActivity {
            threshold_dbfs,
            holdover_ms,
            auto_sensitivity,
        },
        VoiceInputMode::OpenMic => UiVoiceInputMode::OpenMic,
        VoiceInputMode::PushToTalk { release_delay_ms } => {
            UiVoiceInputMode::PushToTalk { release_delay_ms }
        }
    }
}

pub fn to_voice_input_mode(m: UiVoiceInputMode) -> VoiceInputMode {
    match m {
        UiVoiceInputMode::VoiceActivity {
            threshold_dbfs,
            holdover_ms,
            auto_sensitivity,
        } => VoiceInputMode::VoiceActivity {
            threshold_dbfs,
            holdover_ms,
            auto_sensitivity,
        },
        UiVoiceInputMode::OpenMic => VoiceInputMode::OpenMic,
        UiVoiceInputMode::PushToTalk { release_delay_ms } => {
            VoiceInputMode::PushToTalk { release_delay_ms }
        }
    }
}

pub fn from_screenshare_audio_filter(f: &ScreenshareAudioFilter) -> UiScreenshareAudioFilter {
    let clean = f.sanitized();
    UiScreenshareAudioFilter {
        mode: match clean.mode {
            ScreenshareAudioFilterMode::ExcludeApps => UiScreenshareAudioFilterMode::ExcludeApps,
            ScreenshareAudioFilterMode::IncludeApps => UiScreenshareAudioFilterMode::IncludeApps,
        },
        app_ids: clean.app_ids,
    }
}

pub fn to_screenshare_audio_filter(f: &UiScreenshareAudioFilter) -> ScreenshareAudioFilter {
    ScreenshareAudioFilter {
        mode: match f.mode {
            UiScreenshareAudioFilterMode::ExcludeApps => ScreenshareAudioFilterMode::ExcludeApps,
            UiScreenshareAudioFilterMode::IncludeApps => ScreenshareAudioFilterMode::IncludeApps,
        },
        app_ids: f.app_ids.clone(),
    }
    .sanitized()
}

pub fn to_dual_share_slot(slot: UiDualShareSlot) -> DualShareSlot {
    match slot {
        UiDualShareSlot::SlotA => DualShareSlot::SlotA,
        UiDualShareSlot::SlotB => DualShareSlot::SlotB,
    }
}

pub fn to_dual_share_layout(layout: UiDualShareLayout) -> DualShareLayout {
    match layout {
        UiDualShareLayout::SideBySide => DualShareLayout::SideBySide,
        UiDualShareLayout::TopBottom => DualShareLayout::TopBottom,
        UiDualShareLayout::FocusSide => DualShareLayout::FocusSide,
        UiDualShareLayout::PictureInPicture { corner, scale } => {
            DualShareLayout::PictureInPicture {
                corner: match corner {
                    UiPipCorner::TopLeft => PipCorner::TopLeft,
                    UiPipCorner::TopRight => PipCorner::TopRight,
                    UiPipCorner::BottomLeft => PipCorner::BottomLeft,
                    UiPipCorner::BottomRight => PipCorner::BottomRight,
                },
                scale: match scale {
                    UiPipScale::Small => PipScale::Small,
                    UiPipScale::Medium => PipScale::Medium,
                    UiPipScale::Large => PipScale::Large,
                },
            }
        }
    }
}

pub fn from_dual_share_layout(layout: DualShareLayout) -> UiDualShareLayout {
    match layout {
        DualShareLayout::SideBySide => UiDualShareLayout::SideBySide,
        DualShareLayout::TopBottom => UiDualShareLayout::TopBottom,
        DualShareLayout::FocusSide => UiDualShareLayout::FocusSide,
        DualShareLayout::PictureInPicture { corner, scale } => {
            UiDualShareLayout::PictureInPicture {
                corner: match corner {
                    PipCorner::TopLeft => UiPipCorner::TopLeft,
                    PipCorner::TopRight => UiPipCorner::TopRight,
                    PipCorner::BottomLeft => UiPipCorner::BottomLeft,
                    PipCorner::BottomRight => UiPipCorner::BottomRight,
                },
                scale: match scale {
                    PipScale::Small => UiPipScale::Small,
                    PipScale::Medium => UiPipScale::Medium,
                    PipScale::Large => UiPipScale::Large,
                },
            }
        }
    }
}

pub fn to_dual_share_focus_mode(mode: UiDualShareFocusMode) -> DualShareFocusMode {
    match mode {
        UiDualShareFocusMode::Composite => DualShareFocusMode::Composite,
        UiDualShareFocusMode::SoloA => DualShareFocusMode::SoloA,
        UiDualShareFocusMode::SoloB => DualShareFocusMode::SoloB,
    }
}

pub fn from_dual_share_focus_mode(mode: DualShareFocusMode) -> UiDualShareFocusMode {
    match mode {
        DualShareFocusMode::Composite => UiDualShareFocusMode::Composite,
        DualShareFocusMode::SoloA => UiDualShareFocusMode::SoloA,
        DualShareFocusMode::SoloB => UiDualShareFocusMode::SoloB,
    }
}

pub fn from_dual_share_slot_status(status: DualShareSlotStatus) -> UiDualShareSlotStatus {
    match status {
        DualShareSlotStatus::Waiting => UiDualShareSlotStatus::Waiting,
        DualShareSlotStatus::Active => UiDualShareSlotStatus::Active,
        DualShareSlotStatus::PausedMinimized => UiDualShareSlotStatus::PausedMinimized,
    }
}

pub fn to_dual_share_slot_status(status: UiDualShareSlotStatus) -> DualShareSlotStatus {
    match status {
        UiDualShareSlotStatus::Waiting => DualShareSlotStatus::Waiting,
        UiDualShareSlotStatus::Active => DualShareSlotStatus::Active,
        UiDualShareSlotStatus::PausedMinimized => DualShareSlotStatus::PausedMinimized,
    }
}

pub fn to_dual_share_config(cfg: &UiDualShareConfig) -> DualShareConfig {
    DualShareConfig {
        enabled: cfg.enabled,
        layout: to_dual_share_layout(cfg.layout),
        focus_mode: to_dual_share_focus_mode(cfg.focus_mode),
        swapped: cfg.swapped,
        slot_a_target_id: cfg.slot_a_target_id.clone(),
        slot_b_target_id: cfg.slot_b_target_id.clone(),
        slot_a_label: cfg.slot_a_label.clone(),
        slot_b_label: cfg.slot_b_label.clone(),
        slot_a_status: to_dual_share_slot_status(cfg.slot_a_status),
        slot_b_status: to_dual_share_slot_status(cfg.slot_b_status),
    }
}

pub fn from_dual_share_config(cfg: &DualShareConfig) -> UiDualShareConfig {
    UiDualShareConfig {
        enabled: cfg.enabled,
        layout: from_dual_share_layout(cfg.layout),
        focus_mode: from_dual_share_focus_mode(cfg.focus_mode),
        swapped: cfg.swapped,
        slot_a_target_id: cfg.slot_a_target_id.clone(),
        slot_b_target_id: cfg.slot_b_target_id.clone(),
        slot_a_label: cfg.slot_a_label.clone(),
        slot_b_label: cfg.slot_b_label.clone(),
        slot_a_status: from_dual_share_slot_status(cfg.slot_a_status),
        slot_b_status: from_dual_share_slot_status(cfg.slot_b_status),
    }
}

pub fn to_screenshare_config(cfg: &UiScreenshareConfig) -> ScreenshareConfig {
    ScreenshareConfig {
        codec: to_video_codec(cfg.codec),
        resolution: match cfg.resolution {
            UiResolutionPreset::P720 => ResolutionPreset::P720,
            UiResolutionPreset::P1080 => ResolutionPreset::P1080,
            UiResolutionPreset::P1440 => ResolutionPreset::P1440,
            UiResolutionPreset::Native => ResolutionPreset::Native,
        },
        fps: match cfg.fps {
            UiFrameRatePreset::Fps15 => FrameRatePreset::Fps15,
            UiFrameRatePreset::Fps30 => FrameRatePreset::Fps30,
            UiFrameRatePreset::Fps60 => FrameRatePreset::Fps60,
        },
        max_bitrate_bps: cfg.max_bitrate_bps,
        simulcast: cfg.simulcast,
        preferred_backend: cfg.preferred_backend.map(to_encoder_backend),
        include_system_audio: cfg.include_system_audio,
        capture_source_id: cfg.selected_capture_target_id.clone(),
        audio_source_id: cfg.selected_audio_target_id.clone(),
        audio_filter: to_screenshare_audio_filter(&cfg.audio_filter),
        preserve_resolution: cfg.preserve_resolution,
        dual_share: to_dual_share_config(&cfg.dual_share),
    }
}

fn from_resolved_screenshare_plan(plan: &ResolvedScreensharePlan) -> UiResolvedScreensharePlan {
    UiResolvedScreensharePlan {
        config: UiScreenshareConfig {
            codec: from_video_codec(plan.config.codec),
            resolution: match plan.config.resolution {
                ResolutionPreset::P720 => UiResolutionPreset::P720,
                ResolutionPreset::P1080 => UiResolutionPreset::P1080,
                ResolutionPreset::P1440 => UiResolutionPreset::P1440,
                ResolutionPreset::Native => UiResolutionPreset::Native,
            },
            fps: match plan.config.fps {
                FrameRatePreset::Fps15 => UiFrameRatePreset::Fps15,
                FrameRatePreset::Fps30 => UiFrameRatePreset::Fps30,
                FrameRatePreset::Fps60 => UiFrameRatePreset::Fps60,
            },
            max_bitrate_bps: plan.config.max_bitrate_bps,
            simulcast: plan.config.simulcast,
            preferred_backend: plan.config.preferred_backend.map(from_encoder_backend),
            include_system_audio: plan.config.include_system_audio,
            selected_capture_target_id: plan.config.capture_source_id.clone(),
            selected_audio_target_id: plan.config.audio_source_id.clone(),
            audio_filter: from_screenshare_audio_filter(&plan.config.audio_filter),
            preserve_resolution: plan.config.preserve_resolution,
            dual_share: from_dual_share_config(&plan.config.dual_share),
        },
        selected_encoder_backend: from_encoder_backend(plan.selected_encoder.backend),
        selected_encoder_name: plan.selected_encoder.display_name.clone(),
        fallback_reason: plan.fallback_reason.clone(),
    }
}

fn from_connection_state(conn: &CallConnectionState) -> UiCallConnectionState {
    match conn {
        CallConnectionState::Idle => UiCallConnectionState::Idle,
        CallConnectionState::DiscoveringFocus => UiCallConnectionState::DiscoveringFocus,
        CallConnectionState::Joining => UiCallConnectionState::Joining,
        CallConnectionState::Connected => UiCallConnectionState::Connected,
        CallConnectionState::Reconnecting => UiCallConnectionState::Reconnecting,
        CallConnectionState::Failed(msg) => UiCallConnectionState::Failed(msg.clone()),
    }
}

pub fn from_call_telemetry(t: &CallTelemetry) -> UiCallTelemetry {
    UiCallTelemetry {
        video_codec: t.video_codec.map(from_video_codec),
        audio_codec: t.audio_codec.clone(),
        resolution: t.resolution,
        fps: t.fps,
        video_bitrate_kbps: t.video_bitrate_kbps,
        audio_bitrate_kbps: t.audio_bitrate_kbps,
        rtt_ms: t.rtt_ms,
        packet_loss_pct: t.packet_loss_pct,
        encoder_backend: t.encoder_backend.map(from_encoder_backend),
        encoder_implementation: t.encoder_implementation.clone(),
        e2ee_status: match &t.e2ee_status {
            CallE2eeStatus::Unencrypted => UiCallE2eeStatus::Unencrypted,
            CallE2eeStatus::NegotiatingKeys {
                keys_installed,
                expected_peers,
            } => UiCallE2eeStatus::NegotiatingKeys {
                keys_installed: *keys_installed,
                expected_peers: *expected_peers,
            },
            CallE2eeStatus::Locked {
                cipher,
                peers_verified,
            } => UiCallE2eeStatus::Locked {
                cipher: cipher.clone(),
                peers_verified: *peers_verified,
            },
            CallE2eeStatus::Error { reason } => UiCallE2eeStatus::Error {
                reason: reason.clone(),
            },
        },
        sample_timestamp_ms: t.sample_timestamp_ms,
        freeze_count_delta: t.freeze_count_delta,
        total_freeze_duration_ms_delta: t.total_freeze_duration_ms_delta,
        bandwidth_limited: t.bandwidth_limited,
    }
}

pub fn from_participant_state(p: &ParticipantState) -> UiParticipantState {
    UiParticipantState {
        participant_id: p.participant_id.clone(),
        user_id: p.user_id.clone(),
        device_id: p.device_id.clone(),
        display_name: p.display_name.clone(),
        audio: UiParticipantAudio {
            voice_volume: p.voice_gain,
            voice_muted: p.voice_locally_muted,
            stream_volume: p.screenshare_audio_gain,
            stream_muted: p.screenshare_audio_locally_muted,
            soundboard_muted: p.soundboard_muted,
        },
        is_speaking: p.is_speaking,
        mic_muted_remotely: p.mic_muted_remotely,
        has_screenshare_video: p.has_screenshare_video,
        screenshare_video_track_ids: p.screenshare_video_track_ids.clone(),
        screenshare_video_subscribed: p.screenshare_video_subscribed,
        has_screenshare_audio: p.has_screenshare_audio,
        screenshare_audio_track_ids: p.screenshare_audio_track_ids.clone(),
        screenshare_audio_subscribed: p.screenshare_audio_subscribed,
        e2ee_key_installed: p.e2ee_key_installed,
        testing_mic: p.testing_mic,
    }
}
