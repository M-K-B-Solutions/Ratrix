//! Linux primary media implementation: Wayland XDG Portals (`ashpd`), PipeWire (`pipewire`),
//! and hardware GPU/encoder probing (`ash` Vulkan + `libloading` VA-API / NVENC).

pub mod audio_watch;
pub mod hotkeys;
pub mod memory;
pub mod pipewire_audio;
pub mod pipewire_capture;
pub(crate) mod pipewire_voice_note;
pub mod portal;
pub mod probe;
pub mod window_ops;
pub mod x11_capture;

pub use audio_watch::start_audio_device_watcher;
pub use hotkeys::{LinuxDisplaySession, LinuxGlobalHotkeys};
pub use memory::{
    configure_glibc_arena_limit, reclaim_idle_process_memory, reclaim_os_heap_memory,
};
pub use pipewire_audio::{
    build_pw_audio_enum_format_pod, build_pw_audio_properties, pw_reopen_backoff_ms,
    resolve_pw_target_node_name, start_pipewire_audio_output, start_pipewire_mic_capture,
    PwAudioOpenError, PwAudioRole, PwAudioStreamHandle, PwTargetResolution, PwTargetResolver,
    PW_CALL_NODE_LATENCY, PW_REOPEN_MAX_ATTEMPTS, PW_SOUNDBOARD_OUT_NODE_NAME,
    PW_VOICE_MIC_NODE_NAME, PW_VOICE_OUT_NODE_NAME,
};
pub use pipewire_capture::{ensure_pipewire_init, LinuxAppAudioCapture, LinuxScreenCapture};
pub use portal::LinuxGlobalPtt;
pub use probe::LinuxHardwareProbe;
pub use window_ops::set_x11_window_always_on_top;
