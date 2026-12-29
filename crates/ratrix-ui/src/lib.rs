//! Raw GPUI pure-monochrome desktop UI shell for Ratrix.
//!
//! Hard Invariants:
//! - Zero `tokio` dependency: never block GPUI's foreground executor.
//! - Zero hardcoded color literals: every color originates from `ratrix-theme` (`palette` or `semantic`).
//! - Sharp `0px` corners, zero blur, zero gradients, and crisp `1px–2px` borders.

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
compile_error!("Ratrix targets Linux and Windows desktop platforms only.");

pub mod components;
pub mod composer_state;
pub mod desktop_bridge;
pub mod foreground_tray;
pub mod fullscreen_chrome;
pub mod inline_content;
pub mod keybindings;
pub mod layouts;
pub mod lightbox;
pub mod media_assets;
pub mod mention_autocomplete;
pub mod modals;
pub mod perf_control;
pub mod perf_state;
pub mod quick_jump;
mod repaint_gate;
pub mod rtc_bridge;
pub mod shell;
pub mod shortcode_autocomplete;
pub mod style;
pub mod timeline_state;
mod typing_idle;
pub mod updater_bridge;
pub mod viewport_report;
pub mod views;
pub mod whats_new;

pub use desktop_bridge::{
    create_desktop_bridge, ActivationTokenSinkFn, DesktopBridge, DesktopCommand, DesktopEvent,
    DesktopWorkerEndpoints, ForegroundTrayInit, StagedAttachment,
    MAX_DROPPED_ATTACHMENTS_PER_BATCH, MAX_STAGED_ATTACHMENT_BYTES,
};
pub use foreground_tray::{
    ForegroundTray, ForegroundTraySlot, TrayPrimaryAction, TrayPublishOutcome, TrayUpdate,
    TrayVisual, TrayVisualDelta,
};
pub use keybindings::{
    resolve_keybind_dispatch, resolve_next_unread_room_id, GlobalHotkeyDeduplicator,
    GlobalHotkeysStatus, GlobalHotkeysStatusTone, GlobalHotkeysStatusView, HotkeyTriggerSource,
    KeyChord, KeyDispatchContext, KeybindAction, KeybindConflict, KeybindGroup,
    KeybindRecordOutcome, KeybindRecorderState, KeybindingsConfig, Modifiers as KeyModifiers,
    GLOBAL_HOTKEY_DEDUP_WINDOW,
};
pub use modals::settings_modal::SettingsTab;
pub use perf_control::{
    parse_perf_control_line, PerfControlCommand, DEFAULT_PERF_SCREENSHARE_FPS,
    DEFAULT_PERF_SCREENSHARE_HEIGHT, DEFAULT_PERF_SCREENSHARE_WIDTH, PERF_CONTROL_CHANNEL_CAPACITY,
};
pub use perf_state::{PerfStateSinkFn, PerfStateSnapshot, PERF_STATE_SCHEMA_V};
pub use rtc_bridge::{
    build_ui_dual_share_audio_filter, create_rtc_view_bridge, create_ui_video_slot,
    is_software_renderer_name, resolve_ui_slot_audio_app_id, ActiveRendererProviderFn,
    RtcViewBridge, RtcViewCommand, RtcViewEvent, RtcViewWorkerEndpoints, UiActiveRendererInfo,
    UiAppAudioTarget, UiAudioAppEntry, UiAudioDeviceInfo, UiCallConnectionState, UiCallE2eeStatus,
    UiCallTakeoverPrompt, UiCallTelemetry, UiCaptureTarget, UiDualShareAudioPairing,
    UiDualShareConfig, UiDualShareFocusMode, UiDualShareLayout, UiDualShareSlot,
    UiDualShareSlotStatus, UiEncoderBackend, UiEncoderCapability, UiFrameRatePreset, UiGpuClass,
    UiGpuInfo, UiGpuVendor, UiGraphicsPrefs, UiHardwareCapabilities, UiMicMeter,
    UiParticipantAudio, UiParticipantState, UiPipCorner, UiPipScale, UiPixelFormat, UiPttConfig,
    UiResolutionPreset, UiResolvedScreensharePlan, UiRtcState, UiScreenshareAudioFilter,
    UiScreenshareAudioFilterMode, UiScreenshareConfig, UiVideoCodec, UiVideoFrame,
    UiVideoFrameReceiver, UiVideoFrameSender, UiVideoSlotClosed, UiVoiceInputMode, UiVoiceProfile,
};
pub use shell::{
    run_app, run_app_with_options, RatrixShell, ShellLaunchOptions, MAIN_WINDOW_APP_ID,
};
pub use updater_bridge::{
    UpdateDownloadStage, UpdateUiBridge, UpdateUiCommand, UpdateUiEvent, UpdateUiStatus,
};
pub use views::login_view::SessionBootstrapInfo;
pub use views::stream_popout::{NativePopoutHandle, WindowAlwaysOnTopFn, POPOUT_WINDOW_APP_ID};
pub use whats_new::{
    load_embedded_whats_new_manifest, parse_whats_new_manifest, resolve_whats_new_for_launch,
    resolve_whats_new_for_review, OtherOsNote, PlatformTarget, ResolvedWhatsNew, WhatsNewBody,
    WhatsNewEntry, WhatsNewResolution, WHATS_NEW_MANIFEST_JSON,
};
