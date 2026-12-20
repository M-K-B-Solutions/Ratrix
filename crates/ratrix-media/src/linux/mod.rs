//! Linux primary media implementation: Wayland XDG Portals (`ashpd`), PipeWire (`pipewire`),
//! and hardware GPU/encoder probing (`ash` Vulkan + `libloading` VA-API / NVENC).

pub mod audio_watch;
pub mod memory;
pub mod pipewire_capture;
pub(crate) mod pipewire_voice_note;
pub mod portal;
pub mod probe;

pub use audio_watch::start_audio_device_watcher;
pub use memory::{configure_glibc_arena_limit, reclaim_os_heap_memory};
pub use pipewire_capture::{ensure_pipewire_init, LinuxAppAudioCapture, LinuxScreenCapture};
pub use portal::LinuxGlobalPtt;
pub use probe::LinuxHardwareProbe;
