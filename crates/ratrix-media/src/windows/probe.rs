//! Windows GPU & hardware encoder probe (DXGI + Media Foundation MFT + NVENC + Software).
//!
//! Guard 1: NEVER infer `VideoCodec::Av1` support from `NvEncodeAPIGetMaxSupportedVersion` >= 12.0;
//! driver API versions do not reflect GPU silicon capabilities (Turing/Ampere lack AV1 NVENC).

use std::ffi::{c_int, c_uint};

use windows::{
    core::{s, w, Interface, GUID},
    Win32::{
        Foundation::FreeLibrary,
        Graphics::Dxgi::{
            CreateDXGIFactory1, IDXGIFactory1, IDXGIFactory6, DXGI_ADAPTER_FLAG_SOFTWARE,
            DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE, DXGI_GPU_PREFERENCE_MINIMUM_POWER,
        },
        Media::{
            Audio::{
                eCapture, eCommunications, eConsole, eRender, EDataFlow, IMMDeviceEnumerator,
                MMDeviceEnumerator,
            },
            MediaFoundation::{
                IMFActivate, MFMediaType_Video, MFShutdown, MFStartup, MFTEnumEx,
                MFT_ENUM_HARDWARE_URL_Attribute, MFVideoFormat_AV1, MFVideoFormat_H264,
                MFVideoFormat_VP90, MFSTARTUP_NOSOCKET, MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_REGISTER_TYPE_INFO,
                MF_VERSION,
            },
        },
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
                COINIT_MULTITHREADED,
            },
            LibraryLoader::{GetProcAddress, LoadLibraryW},
        },
    },
};

use crate::{
    hardware::{
        encoder_tradeoff_description, format_gpu_display_name, format_nvenc_display_name,
        normalize_audio_devices, software_fallback_encoder, AudioDeviceDirection, AudioDeviceInfo,
        EncoderBackend, EncoderCapability, GpuClass, GpuInfo, GpuVendor, HardwareCapabilities,
        VideoCodec,
    },
    traits::HardwareProbe,
};

/// Windows host [`HardwareProbe`] implementation.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsHardwareProbe;

impl HardwareProbe for WindowsHardwareProbe {
    fn probe(&self) -> HardwareCapabilities {
        let gpus = probe_dxgi_gpus();
        let mut encoders = Vec::new();
        if let Some(nvenc) = probe_nvenc_windows(&gpus) {
            encoders.push(nvenc);
        }
        if let Some(mf) = probe_media_foundation_encoders(&gpus) {
            encoders.push(mf);
        }
        encoders.push(software_fallback_encoder());

        let (audio_inputs, audio_outputs) = probe_windows_audio_devices();

        HardwareCapabilities {
            gpus,
            encoders,
            audio_inputs,
            audio_outputs,
        }
    }
}

/// Resolves the friendly name of the Windows default `eCommunications` audio endpoint for
/// `direction`, falling back gracefully to `eConsole` when `eCommunications` is unavailable.
#[allow(unsafe_code)]
pub fn get_default_communications_endpoint_name(direction: AudioDeviceDirection) -> Option<String> {
    let wasapi_dir = match direction {
        AudioDeviceDirection::Input => wasapi::Direction::Capture,
        AudioDeviceDirection::Output => wasapi::Direction::Render,
    };
    let flow = match direction {
        AudioDeviceDirection::Input => eCapture,
        AudioDeviceDirection::Output => eRender,
    };
    let _ = wasapi::initialize_mta();
    let default_id = unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        default_endpoint_id_preferring_communications(&enumerator, flow)
    }?;
    let enumerator = wasapi::DeviceEnumerator::new().ok()?;
    let collection = enumerator.get_device_collection(wasapi_dir).ok()?;
    let count = collection.get_nbr_devices().unwrap_or(0);
    for idx in 0..count {
        let Ok(dev) = collection.get_device_at_index(idx) else {
            continue;
        };
        if dev.get_id().ok().as_deref() == Some(default_id.as_str()) {
            return dev.get_friendlyname().ok();
        }
    }
    None
}

#[allow(unsafe_code)]
fn default_endpoint_id_preferring_communications(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
) -> Option<String> {
    // SAFETY: Queries the active default communications endpoint via standard MMDevice COM API,
    // falling back to `eConsole` on error (e.g. `E_NOTFOUND`), and frees the returned PWSTR.
    unsafe {
        let device = enumerator
            .GetDefaultAudioEndpoint(flow, eCommunications)
            .or_else(|_| enumerator.GetDefaultAudioEndpoint(flow, eConsole))
            .ok()?;
        let raw_id = device.GetId().ok()?;
        let id = raw_id.to_string().ok();
        CoTaskMemFree(Some(raw_id.0.cast()));
        id
    }
}

/// Enumerates the currently active WASAPI `(inputs, outputs)`; `is_default` marks the default
/// communications endpoint. Blocking COM calls: run it off async worker threads.
pub fn probe_windows_audio_devices() -> (Vec<AudioDeviceInfo>, Vec<AudioDeviceInfo>) {
    let _ = wasapi::initialize_mta();
    let Ok(enumerator) = wasapi::DeviceEnumerator::new() else {
        return (Vec::new(), Vec::new());
    };

    let inputs = enumerate_wasapi_direction(
        &enumerator,
        wasapi::Direction::Capture,
        AudioDeviceDirection::Input,
    );
    let outputs = enumerate_wasapi_direction(
        &enumerator,
        wasapi::Direction::Render,
        AudioDeviceDirection::Output,
    );
    (inputs, outputs)
}

#[allow(unsafe_code)]
fn enumerate_wasapi_direction(
    enumerator: &wasapi::DeviceEnumerator,
    wasapi_dir: wasapi::Direction,
    direction: AudioDeviceDirection,
) -> Vec<AudioDeviceInfo> {
    let flow = match direction {
        AudioDeviceDirection::Input => eCapture,
        AudioDeviceDirection::Output => eRender,
    };
    let default_id = unsafe {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .ok()
            .and_then(|mm| default_endpoint_id_preferring_communications(&mm, flow))
    }
    .or_else(|| {
        enumerator
            .get_default_device(wasapi_dir)
            .ok()
            .and_then(|d| d.get_id().ok())
    });
    let Ok(collection) = enumerator.get_device_collection(wasapi_dir) else {
        return Vec::new();
    };
    let count = collection.get_nbr_devices().unwrap_or(0);
    let mut out = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let Ok(dev) = collection.get_device_at_index(idx) else {
            continue;
        };
        let Ok(name) = dev.get_friendlyname() else {
            continue;
        };
        let node_id = dev.get_id().ok();
        let is_default = default_id
            .as_deref()
            .zip(node_id.as_deref())
            .is_some_and(|(a, b)| a == b);
        let is_virtual = crate::hardware::is_virtual_audio_device_hint(&name, node_id.as_deref());
        out.push(AudioDeviceInfo {
            name,
            direction,
            is_default,
            node_name: node_id,
            is_virtual,
        });
    }
    normalize_audio_devices(out)
}

#[allow(unsafe_code)]
fn probe_dxgi_gpus() -> Vec<GpuInfo> {
    let mut out = Vec::new();

    // SAFETY: Standard Win32 DXGI adapter enumeration over COM interfaces returned by
    // `CreateDXGIFactory1`; all COM references drop cleanly before returning.
    unsafe {
        let Ok(factory1) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return out;
        };
        let factory6 = factory1.cast::<IDXGIFactory6>().ok();

        let min_power_luid = factory6.as_ref().and_then(|f6| {
            f6.EnumAdapterByGpuPreference::<windows::Win32::Graphics::Dxgi::IDXGIAdapter1>(
                0,
                DXGI_GPU_PREFERENCE_MINIMUM_POWER,
            )
            .ok()
            .and_then(|a| {
                a.GetDesc1()
                    .ok()
                    .map(|d| (d.AdapterLuid.LowPart, d.AdapterLuid.HighPart))
            })
        });

        let high_perf_luid = factory6.as_ref().and_then(|f6| {
            f6.EnumAdapterByGpuPreference::<windows::Win32::Graphics::Dxgi::IDXGIAdapter1>(
                0,
                DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
            )
            .ok()
            .and_then(|a| {
                a.GetDesc1()
                    .ok()
                    .map(|d| (d.AdapterLuid.LowPart, d.AdapterLuid.HighPart))
            })
        });

        let mut idx = 0u32;
        while let Ok(adapter) = factory1.EnumAdapters1(idx) {
            if let Ok(desc) = adapter.GetDesc1() {
                let is_software = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
                let end = desc
                    .Description
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(desc.Description.len());
                let raw_name = String::from_utf16_lossy(&desc.Description[..end]);
                let vendor = GpuVendor::from_pci_vendor_id(desc.VendorId);
                let name = format_gpu_display_name(vendor, &raw_name);
                let vram_mb = (desc.DedicatedVideoMemory / (1024 * 1024)) as u64;
                let luid = (desc.AdapterLuid.LowPart, desc.AdapterLuid.HighPart);

                let class = if is_software {
                    GpuClass::Other
                } else if min_power_luid == Some(luid) && high_perf_luid != Some(luid) {
                    GpuClass::Integrated
                } else if (high_perf_luid == Some(luid) && min_power_luid != Some(luid))
                    || vendor == GpuVendor::Nvidia
                    || vram_mb >= 1024
                {
                    GpuClass::Discrete
                } else {
                    GpuClass::Integrated
                };

                out.push(GpuInfo {
                    id: format!("dxgi-{idx}-{:04x}:{:04x}", desc.VendorId, desc.DeviceId),
                    name,
                    vendor,
                    vendor_id: desc.VendorId,
                    device_id: desc.DeviceId,
                    class,
                    dedicated_vram_mb: (vram_mb > 0).then_some(vram_mb),
                    driver_name: None,
                    render_node: None,
                });
            }
            idx += 1;
        }
    }

    out
}

#[allow(unsafe_code)]
fn probe_nvenc_windows(gpus: &[GpuInfo]) -> Option<EncoderCapability> {
    let nvidia_gpu = gpus.iter().find(|g| g.vendor == GpuVendor::Nvidia)?;

    type NvEncodeApiGetMaxSupportedVersion =
        unsafe extern "system" fn(version: *mut c_uint) -> c_int;

    // SAFETY: Loads `nvEncodeAPI64.dll`, resolves `NvEncodeAPIGetMaxSupportedVersion`, queries into
    // a stack `u32`, and unloads the module before returning.
    let api_ok = unsafe {
        let Ok(module) = LoadLibraryW(w!("nvEncodeAPI64.dll")) else {
            return None;
        };
        let proc = GetProcAddress(module, s!("NvEncodeAPIGetMaxSupportedVersion"));
        let ok = if let Some(func) = proc {
            let typed: NvEncodeApiGetMaxSupportedVersion = std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                NvEncodeApiGetMaxSupportedVersion,
            >(func);
            let mut version: c_uint = 0;
            typed(&mut version) == 0 && version > 0
        } else {
            false
        };
        let _ = FreeLibrary(module);
        ok
    };

    if !api_ok {
        return None;
    }

    // Guard 1: NEVER infer VideoCodec::Av1 from driver API version >= 12.0. Report H.264
    // conservatively unless actual per-GPU encode GUIDs are verified.
    Some(EncoderCapability {
        backend: EncoderBackend::Nvenc,
        display_name: format_nvenc_display_name(&nvidia_gpu.name),
        gpu_id: Some(nvidia_gpu.id.clone()),
        gpu_class: Some(nvidia_gpu.class),
        supported_codecs: vec![VideoCodec::H264],
        vram_fps_tradeoff: encoder_tradeoff_description(
            EncoderBackend::Nvenc,
            Some(nvidia_gpu.class),
        )
        .to_owned(),
        is_hardware: true,
        available: true,
    })
}

#[allow(unsafe_code)]
fn probe_media_foundation_encoders(gpus: &[GpuInfo]) -> Option<EncoderCapability> {
    // SAFETY: Initializes COM/Media Foundation for this probe scope, enumerates hardware encoder
    // MFTs with `MFTEnumEx`, frees the returned `IMFActivate` array via `CoTaskMemFree`, and shuts down.
    let codecs = unsafe {
        let com_hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let should_uninit_com = com_hr.is_ok();
        if MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_err() {
            if should_uninit_com {
                CoUninitialize();
            }
            return None;
        }

        let mut supported = Vec::new();
        let checks: [(VideoCodec, GUID); 3] = [
            (VideoCodec::H264, MFVideoFormat_H264),
            (VideoCodec::Vp9, MFVideoFormat_VP90),
            (VideoCodec::Av1, MFVideoFormat_AV1),
        ];

        for (codec, subtype) in checks {
            let output_type = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: subtype,
            };
            let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count: u32 = 0;
            let enumerated = MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                None,
                Some(&output_type),
                &mut activates,
                &mut count,
            )
            .is_ok();
            if enumerated && !activates.is_null() {
                if count > 0 {
                    let mut has_hardware_mft = false;
                    let slice = std::slice::from_raw_parts_mut(activates, count as usize);
                    for slot in slice {
                        if let Some(activate) = slot.take() {
                            // Require a non-empty hardware URL to exclude software MFTs
                            // (e.g. CMSH264EncoderMFT), matching MftVideoEncoderFactory::IsSupported().
                            if !has_hardware_mft
                                && activate
                                    .GetStringLength(&MFT_ENUM_HARDWARE_URL_Attribute)
                                    .is_ok_and(|len| len > 0)
                            {
                                has_hardware_mft = true;
                            }
                        }
                    }
                    if has_hardware_mft {
                        supported.push(codec);
                    }
                }
                CoTaskMemFree(Some(activates.cast()));
            }
        }

        let _ = MFShutdown();
        if should_uninit_com {
            CoUninitialize();
        }
        supported
    };

    if codecs.is_empty() {
        return None;
    }

    let primary_gpu = gpus
        .iter()
        .find(|g| g.class == GpuClass::Integrated)
        .or_else(|| gpus.first());
    let gpu_class = primary_gpu.map(|g| g.class);

    Some(EncoderCapability {
        backend: EncoderBackend::MediaFoundation,
        display_name: EncoderBackend::MediaFoundation.display_label().to_owned(),
        gpu_id: primary_gpu.map(|g| g.id.clone()),
        gpu_class,
        supported_codecs: codecs,
        vram_fps_tradeoff: encoder_tradeoff_description(EncoderBackend::MediaFoundation, gpu_class)
            .to_owned(),
        is_hardware: true,
        available: true,
    })
}
