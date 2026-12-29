//! Windows secondary media implementation: Windows Graphics Capture (`windows-capture`),
//! WASAPI process/system loopback (`wasapi`), Win32 Raw Input global PTT, and DXGI/MFT/NVENC probe.

pub mod audio_watch;
pub mod hotkeys;
pub mod memory;
pub mod probe;
pub mod ptt;
pub mod wasapi_capture;
pub(crate) mod wasapi_voice_note;
pub mod wgc;
pub mod window_ops;

pub use audio_watch::start_audio_device_watcher;
pub use hotkeys::WindowsGlobalHotkeys;
pub use memory::{reclaim_idle_process_memory, reclaim_os_heap_memory};
pub use probe::{
    get_default_communications_endpoint_name, probe_windows_audio_devices, WindowsHardwareProbe,
};
pub use ptt::WindowsGlobalPtt;
pub use wasapi_capture::WindowsAppAudioCapture;
pub use wgc::{WgcBufferPool, WindowsScreenCapture};
pub use window_ops::set_win32_window_always_on_top;
