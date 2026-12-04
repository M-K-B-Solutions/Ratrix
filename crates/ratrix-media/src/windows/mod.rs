//! Windows secondary media implementation: Windows Graphics Capture (`windows-capture`),
//! WASAPI process/system loopback (`wasapi`), Win32 Raw Input global PTT, and DXGI/MFT/NVENC probe.

pub mod probe;
pub mod ptt;
pub mod wasapi_capture;
pub mod wgc;

pub use probe::WindowsHardwareProbe;
pub use ptt::WindowsGlobalPtt;
pub use wasapi_capture::WindowsAppAudioCapture;
pub use wgc::WindowsScreenCapture;
