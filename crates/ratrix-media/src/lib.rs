//! OS screen/audio capture, hardware GPU/encoder probing, and bounded media channels.
//!
//! Strictly targets **Linux (Wayland + PipeWire)** and **Windows (WGC + WASAPI + Raw Input)**
//! with zero macOS code and zero `#[cfg(unix)]` branches.

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
compile_error!("Ratrix targets Linux and Windows desktop platforms only.");

pub mod audio;
pub mod audio_watch;
pub mod call_cues;
mod capture_fps_gate;
pub mod channel;
pub mod dual_compositor;
pub mod error;
pub mod frame;
pub mod hardware;
pub mod hotkeys;
pub mod screenshare_audio;
pub mod soundboard_decode;
pub mod soundboard_mixer;
pub mod synthetic_capture;
pub mod traits;
pub mod voice_note;

#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(target_os = "windows")]
pub mod windows;

pub use audio::{
    apply_soft_limited_gain, compute_audio_level, convert_interleaved_channels, downmix_to_stereo,
    mono_to_stereo, pcm_i16_to_f32, pcm_le_f32_bytes_to_vec, pcm_s32_to_f32,
    resample_interleaved_linear, stereo_to_mono, AudioChannels, AudioLevel, DcBlocker,
    EarProtectionLimiter, LinearResampler, MicSafetyLimiter, RawAudioFrame,
    SmartStereoToMonoFolder, StereoFoldMode, TransientDeclicker, VoiceHighPassFilter,
    VoiceSafetyProcessor, CANONICAL_AUDIO_SAMPLE_RATE_HZ, EAR_PROTECTION_LOOKAHEAD_MS,
    EAR_PROTECTION_PEAK_CEILING, EAR_PROTECTION_RMS_CEILING, EAR_PROTECTION_RMS_WINDOW_MS,
    MIC_SAFETY_LIMITER_CEILING, SILENCE_DBFS, TRANSIENT_DECLICKER_DUCK_MS,
    TRANSIENT_DECLICKER_SLEW_THRESHOLD, VOICE_HPF_CUTOFF_HZ,
};
pub use audio_watch::{
    AudioDeviceChangeEvent, AudioDeviceChangeKind, AudioDeviceEventDebouncer,
    AudioDeviceWatcherHandle, AUDIO_DEVICE_DEBOUNCE_WINDOW, AUDIO_DEVICE_WATCH_CHANNEL_CAPACITY,
};
pub use call_cues::{
    sanitize_cue_sounds_volume, CallCue, CallCuePlaybackDecision, CallCueSettings, CallCueTracker,
    CALL_CUE_JOIN_BURST_SUPPRESSION, DEFAULT_CUE_SOUNDS_VOLUME,
};
pub use channel::{
    frame_channel, try_frame_channel, ChannelClosed, FrameChannelMetrics, FrameReceiver,
    FrameSender, RecvTimeoutError, SendOutcome, TryRecvError, DEFAULT_AUDIO_QUEUE_CAPACITY,
    DEFAULT_VIDEO_QUEUE_CAPACITY,
};
pub use dual_compositor::{
    aspect_fit_rect, build_dual_share_audio_filter, compute_dual_layout_plan,
    compute_tight_dual_canvas_size, resolve_slot_audio_app_id, CanvasRect, DualCompositorControl,
    DualCompositorSession, DualFrameCompositor, DualLayoutGeometry, DualShareAudioPairing,
    DualShareConfig, DualShareFocusMode, DualShareLayout, DualShareSlot, DualShareSlotStatus,
    PipCorner, PipScale, SlotRenderPlan, StartedDualCompositor, DUAL_CANVAS_ALIGN,
    DUAL_CANVAS_MAX_HEIGHT, DUAL_CANVAS_MAX_WIDTH, DUAL_PIP_BORDER_PX, DUAL_PIP_MARGIN_PX,
    DUAL_SPLIT_DIVIDER_PX,
};
pub use error::{MediaError, MediaValidationError};
pub use frame::{
    FrameBufferRecycler, PixelFormat, RawVideoFrame, ValidatedFrameLayout, MAX_VIDEO_DIMENSION,
};
pub use hardware::{
    encoder_tradeoff_description, format_gpu_display_name, format_nvenc_display_name,
    is_dummy_or_null_sink, is_virtual_or_pseudo_audio_device, normalize_audio_devices,
    resolve_preferred_or_fallback_device, software_fallback_encoder, ui_gpu_tradeoff_description,
    AudioDeviceDirection, AudioDeviceInfo, EncoderBackend, EncoderCapability, GpuClass, GpuInfo,
    GpuVendor, HardwareCapabilities, ResolvedAudioDevice, VideoCodec,
};
pub use hotkeys::{
    chord_to_win32_hotkey, chord_to_x11_binding, chord_to_xdg_trigger, normalize_hotkey_key_name,
    win32_hotkey_to_chord, x11_binding_to_chord, xdg_trigger_to_chord, GlobalHotkeyBackendStatus,
    GlobalHotkeyChord, GlobalHotkeyEvent, GlobalHotkeyModifiers, GlobalHotkeySpec,
    GlobalHotkeysBackend, GlobalHotkeysSession, GlobalHotkeysStartOutcome, Win32HotkeyBinding,
    X11KeyBinding, GLOBAL_HOTKEY_EVENT_CHANNEL_CAPACITY, GLOBAL_HOTKEY_SHUTDOWN_TIMEOUT,
    WIN32_MOD_ALT, WIN32_MOD_CONTROL, WIN32_MOD_NOREPEAT, WIN32_MOD_SHIFT, WIN32_MOD_WIN,
    X11_IGNORED_LOCK_MASKS, X11_MOD_CONTROL, X11_MOD_LOCK, X11_MOD_MOD1_ALT, X11_MOD_MOD2_NUMLOCK,
    X11_MOD_MOD4_SUPER, X11_MOD_SHIFT, X11_SIGNIFICANT_MOD_MASK,
};
pub use screenshare_audio::{
    canonicalize_audio_app_id, derive_audio_app_identity, enumerate_audio_apps,
    f32_to_i16_stereo_clamped, f32_to_i16_with_gain_into, group_audio_app_entries,
    is_always_excluded_audio_label, is_always_excluded_audio_source, is_generic_wrapper_binary,
    is_ratrix_own_audio_label, mix_f32_sources_soft_limited, soft_limit_sample,
    validate_screenshare_audio_gain, AudioAppEntry, BoundedPcmRingBuffer, RawAudioAppStream,
    ScreenshareAudioCapturer, ScreenshareAudioConfig, ScreenshareAudioFilter,
    ScreenshareAudioFilterMode, ScreenshareAudioHandle, ScreenshareAudioNormalizer,
    ScreenshareAudioPcmFrame, DEFAULT_PCM_RING_CAPACITY_SAMPLES, DEFAULT_SCREENSHARE_AUDIO_GAIN,
    MAX_SCREENSHARE_AUDIO_GAIN, MIN_SCREENSHARE_AUDIO_GAIN, SCREENSHARE_AUDIO_CHANNELS,
    SCREENSHARE_AUDIO_FRAME_SAMPLES, SCREENSHARE_AUDIO_FRAME_SAMPLES_PER_CHANNEL,
    SCREENSHARE_AUDIO_NODE_NAME, SCREENSHARE_AUDIO_SAMPLE_RATE_HZ,
};
pub use soundboard_decode::{
    decode_chat_audio_attachment, decode_soundboard_audio, parse_opus_head, DecodedSoundClip,
    ParsedOpusHead, SoundboardDecodeError, MAX_CHAT_AUDIO_COMPRESSED_BYTES,
    MAX_CHAT_AUDIO_DURATION_SECS, MAX_CHAT_AUDIO_FLAC_BLOCKS, MAX_CHAT_AUDIO_MP3_FRAMES,
    MAX_CHAT_AUDIO_OGG_PACKETS, MAX_CHAT_AUDIO_OUTPUT_FRAMES_48K, MAX_FLAC_BLOCKS, MAX_MP3_FRAMES,
    MAX_OGG_PACKETS, MAX_SOUNDBOARD_COMPRESSED_BYTES, MAX_SOUNDBOARD_DURATION_SECS,
    MAX_SOUNDBOARD_OUTPUT_FRAMES_48K,
};
pub use soundboard_mixer::{
    FixedStereoOutputResampler, SoundboardMixerEngine, SoundboardPeakLimiter,
    DEFAULT_SOUNDBOARD_MASTER_VOLUME, MAX_SOUNDBOARD_POLYPHONY, SOUNDBOARD_LIMITER_CEILING_DBFS,
    SOUNDBOARD_LIMITER_CEILING_LINEAR, SOUNDBOARD_LIMITER_RELEASE_MS,
};
pub use synthetic_capture::{
    SyntheticCaptureConfig, SyntheticScreenCapture, DEFAULT_SYNTHETIC_FPS,
    DEFAULT_SYNTHETIC_HEIGHT, DEFAULT_SYNTHETIC_WIDTH,
};
pub use traits::{
    AppAudioCaptureRequest, AppAudioCaptureSource, AppAudioTarget, AppAudioTargetDescriptor,
    AudioCaptureSession, CaptureTargetDescriptor, CaptureTargetKind, CursorMode, GlobalPttBackend,
    GlobalPttSession, HardwareProbe, PttEvent, PttShortcutSpec, ScreenCaptureMetadata,
    ScreenCaptureRequest, ScreenCaptureSession, ScreenCaptureSource, ScreenCaptureTarget,
    StaticHardwareProbe,
};
pub use voice_note::{
    compute_msc3245_waveform, encode_voice_note_wav, finalize_voice_note_samples,
    RecordedVoiceNote, VoiceNoteError, VoiceNoteRecorder, VoiceNoteTelemetry,
    VOICE_NOTE_MAX_DURATION_MS, VOICE_NOTE_MAX_SAMPLES, VOICE_NOTE_MIME_TYPE,
    VOICE_NOTE_MIN_DURATION_MS, VOICE_NOTE_PIPEWIRE_NODE_NAME, VOICE_NOTE_PREVIEW_BARS,
    VOICE_NOTE_SAMPLE_RATE_HZ, VOICE_NOTE_WAVEFORM_MAX_AMPLITUDE, VOICE_NOTE_WAVEFORM_SAMPLES,
};

#[cfg(target_os = "linux")]
pub use linux::{
    configure_glibc_arena_limit, reclaim_idle_process_memory, reclaim_os_heap_memory,
    set_x11_window_always_on_top,
    start_audio_device_watcher as start_platform_audio_device_watcher,
    LinuxAppAudioCapture as PlatformAppAudioCapture, LinuxGlobalHotkeys as PlatformGlobalHotkeys,
    LinuxGlobalPtt as PlatformGlobalPtt, LinuxHardwareProbe as PlatformHardwareProbe,
    LinuxScreenCapture as PlatformScreenCapture,
};

#[cfg(target_os = "windows")]
pub use windows::{
    reclaim_idle_process_memory, reclaim_os_heap_memory, set_win32_window_always_on_top,
    start_audio_device_watcher as start_platform_audio_device_watcher,
    WindowsAppAudioCapture as PlatformAppAudioCapture,
    WindowsGlobalHotkeys as PlatformGlobalHotkeys, WindowsGlobalPtt as PlatformGlobalPtt,
    WindowsHardwareProbe as PlatformHardwareProbe, WindowsScreenCapture as PlatformScreenCapture,
};

/// Zero-cost no-op on Windows (glibc `mallopt(M_ARENA_MAX, 2)` is Linux GNU-only).
#[cfg(target_os = "windows")]
#[inline]
pub fn configure_glibc_arena_limit() -> bool {
    false
}
