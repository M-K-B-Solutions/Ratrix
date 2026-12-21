//! Linux GPU & hardware video encoder probe (`ash` Vulkan + `/sys/class/drm` + `libva` + `libnvidia-encode`).
//!
//! Uses `libloading` / `ash::Entry::load` so missing Vulkan, VA-API, or NVIDIA libraries degrade
//! cleanly at runtime instead of failing to launch.
//!
//! Guard 1: NEVER infer `VideoCodec::Av1` support from `NvEncodeAPIGetMaxSupportedVersion` >= 12.0;
//! driver API versions do not reflect GPU silicon capabilities (Turing/Ampere lack AV1 NVENC).

use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    ffi::{c_int, c_uint, c_void},
    fs::{self, File},
    os::fd::AsRawFd,
    path::Path,
    rc::Rc,
    time::Duration,
};

use ash::vk;
use pipewire as pw;
use pw::metadata::{Metadata, MetadataListener};

use crate::{
    hardware::{
        encoder_tradeoff_description, format_gpu_display_name, format_nvenc_display_name,
        is_monitor_audio_device, is_virtual_audio_device_hint, normalize_audio_devices,
        software_fallback_encoder, AudioDeviceDirection, AudioDeviceInfo, EncoderBackend,
        EncoderCapability, GpuClass, GpuInfo, GpuVendor, HardwareCapabilities, VideoCodec,
    },
    linux::{
        audio_watch::parse_pipewire_default_metadata_name, pipewire_capture::ensure_pipewire_init,
    },
    traits::HardwareProbe,
};

const VA_STATUS_SUCCESS: c_int = 0;
const VA_PROFILE_H264_MAIN: c_int = 6;
const VA_PROFILE_H264_HIGH: c_int = 7;
const VA_PROFILE_H264_CONSTRAINED_BASELINE: c_int = 13;
const VA_PROFILE_VP8_VERSION_0_3: c_int = 14;
const VA_PROFILE_VP9_PROFILE0: c_int = 19;
const VA_PROFILE_AV1_PROFILE0: c_int = 32;
const VA_ENTRYPOINT_ENC_SLICE: c_int = 6;
const VA_ENTRYPOINT_ENC_SLICE_LP: c_int = 8;
const MAX_VA_ENTRYPOINTS_LIMIT: c_int = 1024;

/// Linux host [`HardwareProbe`] implementation.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxHardwareProbe;

impl HardwareProbe for LinuxHardwareProbe {
    fn probe(&self) -> HardwareCapabilities {
        let drm_cards = read_sysfs_drm_cards();
        let gpus = probe_gpus_with_vulkan_or_sysfs(&drm_cards);

        let mut encoders = Vec::new();
        encoders.extend(probe_vaapi_encoders(&gpus, &drm_cards));
        if let Some(nvenc) = probe_nvenc_encoder(&gpus) {
            encoders.push(nvenc);
        }
        encoders.push(software_fallback_encoder());

        let (audio_inputs, audio_outputs) = probe_pipewire_audio_devices();

        HardwareCapabilities {
            gpus,
            encoders,
            audio_inputs,
            audio_outputs,
        }
    }
}

#[derive(Debug, Clone)]
struct ProbedPipewireNode {
    direction: AudioDeviceDirection,
    display_name: String,
    node_name: String,
}

#[derive(Debug, Default)]
struct ProbedPipewireDefaults {
    effective_source: Option<String>,
    effective_sink: Option<String>,
    configured_source: Option<String>,
    configured_sink: Option<String>,
}

fn finalize_probed_pipewire_devices(
    nodes: Vec<ProbedPipewireNode>,
    defaults: &ProbedPipewireDefaults,
) -> (Vec<AudioDeviceInfo>, Vec<AudioDeviceInfo>) {
    if defaults.configured_source.is_some()
        && defaults.configured_source != defaults.effective_source
    {
        tracing::debug!(
            effective = ?defaults.effective_source,
            configured = ?defaults.configured_source,
            "PipeWire default.audio.source differs from default.configured.audio.source"
        );
    }
    if defaults.configured_sink.is_some() && defaults.configured_sink != defaults.effective_sink {
        tracing::debug!(
            effective = ?defaults.effective_sink,
            configured = ?defaults.configured_sink,
            "PipeWire default.audio.sink differs from default.configured.audio.sink"
        );
    }

    let mut inputs = Vec::new();
    let mut outputs = Vec::new();
    for node in nodes {
        if node.direction == AudioDeviceDirection::Input
            && is_monitor_audio_device(&node.display_name, Some(&node.node_name))
        {
            continue;
        }
        let default_node = match node.direction {
            AudioDeviceDirection::Input => defaults.effective_source.as_deref(),
            AudioDeviceDirection::Output => defaults.effective_sink.as_deref(),
        };
        let is_default = default_node.is_some_and(|def| def.eq_ignore_ascii_case(&node.node_name));
        let is_virtual = is_virtual_audio_device_hint(&node.display_name, Some(&node.node_name));
        let info = AudioDeviceInfo {
            name: node.display_name,
            direction: node.direction,
            is_default,
            node_name: Some(node.node_name),
            is_virtual,
        };
        match node.direction {
            AudioDeviceDirection::Input => inputs.push(info),
            AudioDeviceDirection::Output => outputs.push(info),
        }
    }
    (
        normalize_audio_devices(inputs),
        normalize_audio_devices(outputs),
    )
}

/// Probes available PipeWire `Audio/Source` (microphones) and `Audio/Sink` (speakers/headsets)
/// endpoints along with live `default.audio.source` / `default.audio.sink` metadata via a short
/// bounded registry roundtrip. Suspended nodes remain selectable; degrades cleanly to empty lists
/// if PipeWire is unavailable (e.g. headless CI).
pub fn probe_pipewire_audio_devices() -> (Vec<AudioDeviceInfo>, Vec<AudioDeviceInfo>) {
    ensure_pipewire_init();

    let Ok(mainloop) = pw::main_loop::MainLoopRc::new(None) else {
        return (Vec::new(), Vec::new());
    };
    let Ok(context) = pw::context::ContextRc::new(&mainloop, None) else {
        return (Vec::new(), Vec::new());
    };
    let Ok(core) = context.connect_rc(None) else {
        return (Vec::new(), Vec::new());
    };
    let Ok(registry) = core.get_registry_rc() else {
        return (Vec::new(), Vec::new());
    };

    let nodes: Rc<RefCell<Vec<ProbedPipewireNode>>> = Rc::new(RefCell::new(Vec::new()));
    let defaults: Rc<RefCell<ProbedPipewireDefaults>> =
        Rc::new(RefCell::new(ProbedPipewireDefaults::default()));
    let metadata_proxies: Rc<RefCell<Vec<(Metadata, MetadataListener)>>> =
        Rc::new(RefCell::new(Vec::new()));

    let pending = Rc::new(Cell::new(None));
    let pending_done = Rc::clone(&pending);
    let ml_done = mainloop.clone();
    let _core_listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if Some(seq) == pending_done.get() && id == pw::core::PW_ID_CORE {
                ml_done.quit();
            }
        })
        .register();

    let ml_timeout = mainloop.clone();
    let timer = mainloop.loop_().add_timer(move |_| ml_timeout.quit());
    let _ = timer.update_timer(Some(Duration::from_millis(250)), None);

    let nodes_reg = Rc::clone(&nodes);
    let defaults_reg = Rc::clone(&defaults);
    let registry_bind = registry.clone();
    let core_sync = core.clone();
    let pending_bind = Rc::clone(&pending);
    let metadata_proxies_reg = Rc::clone(&metadata_proxies);
    let _reg_listener = registry
        .add_listener_local()
        .global(move |global| match global.type_ {
            pw::types::ObjectType::Metadata => {
                let Some(props) = global.props.as_ref() else {
                    return;
                };
                if props.get("metadata.name") != Some("default") {
                    return;
                }
                let Ok(metadata) = registry_bind.bind::<Metadata, _>(global) else {
                    return;
                };
                let defaults_meta = Rc::clone(&defaults_reg);
                let listener = metadata
                    .add_listener_local()
                    .property(move |_subject, key, _type_, value| {
                        let Some(node_name) = value.and_then(parse_pipewire_default_metadata_name)
                        else {
                            return 0;
                        };
                        let mut defs = defaults_meta.borrow_mut();
                        match key {
                            Some("default.audio.source") => defs.effective_source = Some(node_name),
                            Some("default.audio.sink") => defs.effective_sink = Some(node_name),
                            Some("default.configured.audio.source") => {
                                defs.configured_source = Some(node_name)
                            }
                            Some("default.configured.audio.sink") => {
                                defs.configured_sink = Some(node_name)
                            }
                            _ => {}
                        }
                        0
                    })
                    .register();
                metadata_proxies_reg.borrow_mut().push((metadata, listener));
                if let Ok(seq) = core_sync.sync(0) {
                    pending_bind.set(Some(seq));
                }
            }
            pw::types::ObjectType::Node => {
                let Some(props) = global.props.as_ref() else {
                    return;
                };
                let media_class = props.get("media.class").unwrap_or("");
                let direction = match media_class {
                    "Audio/Source" | "Audio/Source/Virtual" => AudioDeviceDirection::Input,
                    "Audio/Sink" => AudioDeviceDirection::Output,
                    _ => return,
                };
                // Keep Suspended PipeWire nodes selectable; WirePlumber resumes them on connect.
                let node_name = props.get("node.name").unwrap_or("").trim();
                let raw_name = props
                    .get("node.description")
                    .or_else(|| props.get("node.nick"))
                    .or(Some(node_name))
                    .unwrap_or("")
                    .trim();
                if raw_name.is_empty() {
                    return;
                }
                let stable_node_name = if node_name.is_empty() {
                    raw_name
                } else {
                    node_name
                };
                nodes_reg.borrow_mut().push(ProbedPipewireNode {
                    direction,
                    display_name: raw_name.to_owned(),
                    node_name: stable_node_name.to_owned(),
                });
            }
            _ => {}
        })
        .register();

    pending.set(core.sync(0).ok());
    mainloop.run();

    let collected_nodes = nodes.borrow().clone();
    let collected_defaults = defaults.borrow();
    finalize_probed_pipewire_devices(collected_nodes, &collected_defaults)
}

#[derive(Debug, Clone)]
struct DrmSysfsCard {
    card_name: String,
    vendor_id: u32,
    device_id: u32,
    driver_name: Option<String>,
    boot_vga: bool,
    render_node: Option<String>,
}

fn read_sysfs_drm_cards() -> Vec<DrmSysfsCard> {
    let mut cards = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/drm") else {
        return cards;
    };

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("card") || name.contains('-') {
            continue;
        }
        let dev_dir = entry.path().join("device");
        let Some(vendor_id) = read_hex_u32(&dev_dir.join("vendor")) else {
            continue;
        };
        let device_id = read_hex_u32(&dev_dir.join("device")).unwrap_or(0);
        let boot_vga = fs::read_to_string(dev_dir.join("boot_vga"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false);
        let driver_name = fs::read_to_string(dev_dir.join("uevent"))
            .ok()
            .and_then(|txt| {
                txt.lines()
                    .find_map(|line| line.strip_prefix("DRIVER=").map(str::to_owned))
            });
        let render_node = find_render_node_for_device(&dev_dir);

        cards.push(DrmSysfsCard {
            card_name: name,
            vendor_id,
            device_id,
            driver_name,
            boot_vga,
            render_node,
        });
    }

    cards.sort_by(|a, b| a.card_name.cmp(&b.card_name));
    cards
}

fn find_render_node_for_device(dev_dir: &Path) -> Option<String> {
    let drm_dir = dev_dir.join("drm");
    let entries = fs::read_dir(drm_dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("renderD") {
            let path = format!("/dev/dri/{name}");
            if Path::new(&path).exists() {
                return Some(path);
            }
        }
    }
    None
}

fn read_hex_u32(path: &Path) -> Option<u32> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim().strip_prefix("0x").unwrap_or(raw.trim());
    u32::from_str_radix(trimmed, 16).ok()
}

fn probe_gpus_with_vulkan_or_sysfs(drm_cards: &[DrmSysfsCard]) -> Vec<GpuInfo> {
    if let Some(vk_gpus) = probe_vulkan_gpus(drm_cards) {
        if !vk_gpus.is_empty() {
            return vk_gpus;
        }
    }

    drm_cards
        .iter()
        .map(|card| {
            let vendor = GpuVendor::from_pci_vendor_id(card.vendor_id);
            let class = match vendor {
                GpuVendor::Nvidia => GpuClass::Discrete,
                GpuVendor::Intel => GpuClass::Integrated,
                GpuVendor::Amd => {
                    if card.boot_vga {
                        GpuClass::Integrated
                    } else {
                        GpuClass::Other
                    }
                }
                GpuVendor::Other(_) => GpuClass::Other,
            };
            GpuInfo {
                id: card.card_name.clone(),
                name: format!(
                    "{} GPU ({:#06x}:{:#06x})",
                    vendor.name(),
                    card.vendor_id,
                    card.device_id
                ),
                vendor,
                vendor_id: card.vendor_id,
                device_id: card.device_id,
                class,
                dedicated_vram_mb: None,
                driver_name: card.driver_name.clone(),
                render_node: card.render_node.clone(),
            }
        })
        .collect()
}

#[allow(unsafe_code)]
fn probe_vulkan_gpus(drm_cards: &[DrmSysfsCard]) -> Option<Vec<GpuInfo>> {
    // SAFETY: `ash::Entry::load()` opens `libvulkan.so.1` via dlopen and queries standard loader
    // entrypoints; all Vulkan handles created here are destroyed before returning.
    unsafe {
        let entry = ash::Entry::load().ok()?;
        let app_info = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
        let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
        let instance = entry.create_instance(&create_info, None).ok()?;
        let phys_devs = instance.enumerate_physical_devices().ok();

        let mut gpus = Vec::new();
        if let Some(devs) = phys_devs {
            for (idx, pdev) in devs.into_iter().enumerate() {
                let props = instance.get_physical_device_properties(pdev);
                let mem_props = instance.get_physical_device_memory_properties(pdev);

                let class = match props.device_type {
                    vk::PhysicalDeviceType::INTEGRATED_GPU => GpuClass::Integrated,
                    vk::PhysicalDeviceType::DISCRETE_GPU => GpuClass::Discrete,
                    _ => GpuClass::Other,
                };

                let raw_name = props
                    .device_name_as_c_str()
                    .map(|cstr| cstr.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let vendor = GpuVendor::from_pci_vendor_id(props.vendor_id);
                let name = format_gpu_display_name(vendor, &raw_name);

                let vram_bytes = device_local_vram_bytes(&mem_props);
                let dedicated_vram_mb = (class == GpuClass::Discrete && vram_bytes > 0)
                    .then_some(vram_bytes / (1024 * 1024));

                let matched_drm = drm_cards
                    .iter()
                    .find(|c| c.vendor_id == props.vendor_id && c.device_id == props.device_id)
                    .or_else(|| drm_cards.iter().find(|c| c.vendor_id == props.vendor_id));

                gpus.push(GpuInfo {
                    id: format!("vk-{idx}-{:04x}:{:04x}", props.vendor_id, props.device_id),
                    name,
                    vendor,
                    vendor_id: props.vendor_id,
                    device_id: props.device_id,
                    class,
                    dedicated_vram_mb,
                    driver_name: matched_drm.and_then(|c| c.driver_name.clone()),
                    render_node: matched_drm.and_then(|c| c.render_node.clone()),
                });
            }
        }

        instance.destroy_instance(None);
        Some(gpus)
    }
}

/// Selects DRM render nodes eligible for VA-API probing, skipping proprietary NVIDIA nodes
/// (`DRIVER=nvidia`) so startup never loads `nvidia-vaapi-driver` / `libEGL` / `libLLVM`
/// or initializes a spurious CUDA context, while preserving Intel (`i915`/`xe`), AMD (`amdgpu`),
/// and open-source Nouveau (`nouveau`) VA-API nodes.
fn select_vaapi_render_nodes(drm_cards: &[DrmSysfsCard]) -> Vec<String> {
    let mut render_nodes: Vec<String> = drm_cards
        .iter()
        .filter(|c| c.driver_name.as_deref() != Some("nvidia"))
        .filter_map(|c| c.render_node.clone())
        .collect();
    render_nodes.sort();
    render_nodes.dedup();
    render_nodes
}

#[allow(unsafe_code)]
fn probe_vaapi_encoders(gpus: &[GpuInfo], drm_cards: &[DrmSysfsCard]) -> Vec<EncoderCapability> {
    let mut render_nodes = select_vaapi_render_nodes(drm_cards);
    if drm_cards.is_empty() {
        if let Ok(entries) = fs::read_dir("/dev/dri") {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("renderD") {
                    render_nodes.push(format!("/dev/dri/{name}"));
                }
            }
        }
        render_nodes.sort();
        render_nodes.dedup();
    }

    if render_nodes.is_empty() {
        return Vec::new();
    }

    type VaGetDisplayDrm = unsafe extern "C" fn(fd: c_int) -> *mut c_void;
    type VaInitialize =
        unsafe extern "C" fn(dpy: *mut c_void, major: *mut c_int, minor: *mut c_int) -> c_int;
    type VaMaxNumEntrypoints = unsafe extern "C" fn(dpy: *mut c_void) -> c_int;
    type VaQueryConfigEntrypoints = unsafe extern "C" fn(
        dpy: *mut c_void,
        profile: c_int,
        entrypoints: *mut c_int,
        num_entrypoints: *mut c_int,
    ) -> c_int;
    type VaTerminate = unsafe extern "C" fn(dpy: *mut c_void) -> c_int;

    let mut capabilities = Vec::new();

    // SAFETY: Dynamically loads `libva.so.2` and `libva-drm.so.2` and calls standard libva C ABI
    // functions on valid DRM render-node FDs; every initialized VADisplay is terminated before drop.
    unsafe {
        let Ok(libva) = libloading::Library::new("libva.so.2") else {
            return capabilities;
        };
        let Ok(libva_drm) = libloading::Library::new("libva-drm.so.2") else {
            return capabilities;
        };
        let Ok(va_get_display_drm) = libva_drm.get::<VaGetDisplayDrm>(b"vaGetDisplayDRM\0") else {
            return capabilities;
        };
        let Ok(va_initialize) = libva.get::<VaInitialize>(b"vaInitialize\0") else {
            return capabilities;
        };
        let Ok(va_max_entrypoints) = libva.get::<VaMaxNumEntrypoints>(b"vaMaxNumEntrypoints\0")
        else {
            return capabilities;
        };
        let Ok(va_query_entrypoints) =
            libva.get::<VaQueryConfigEntrypoints>(b"vaQueryConfigEntrypoints\0")
        else {
            return capabilities;
        };
        let Ok(va_terminate) = libva.get::<VaTerminate>(b"vaTerminate\0") else {
            return capabilities;
        };

        for node_path in render_nodes {
            let Ok(file) = File::open(&node_path) else {
                continue;
            };
            let dpy = va_get_display_drm(file.as_raw_fd());
            if dpy.is_null() {
                continue;
            }
            let mut major: c_int = 0;
            let mut minor: c_int = 0;
            if va_initialize(dpy, &mut major, &mut minor) != VA_STATUS_SUCCESS {
                let _ = va_terminate(dpy);
                continue;
            }

            let Some(max_eps) = validated_va_max_entrypoints(va_max_entrypoints(dpy)) else {
                let _ = va_terminate(dpy);
                continue;
            };
            let mut supported = BTreeSet::new();

            let profile_checks = [
                (VideoCodec::H264, VA_PROFILE_H264_CONSTRAINED_BASELINE),
                (VideoCodec::H264, VA_PROFILE_H264_MAIN),
                (VideoCodec::H264, VA_PROFILE_H264_HIGH),
                (VideoCodec::Vp8, VA_PROFILE_VP8_VERSION_0_3),
                (VideoCodec::Vp9, VA_PROFILE_VP9_PROFILE0),
                (VideoCodec::Av1, VA_PROFILE_AV1_PROFILE0),
            ];

            for (codec, profile) in profile_checks {
                let mut eps = vec![0 as c_int; max_eps];
                let mut num_eps: c_int = 0;
                let st = va_query_entrypoints(dpy, profile, eps.as_mut_ptr(), &mut num_eps);
                if st == VA_STATUS_SUCCESS && num_eps > 0 {
                    let count = (num_eps as usize).min(eps.len());
                    if eps[..count].iter().any(|&ep| {
                        ep == VA_ENTRYPOINT_ENC_SLICE || ep == VA_ENTRYPOINT_ENC_SLICE_LP
                    }) {
                        supported.insert(codec);
                    }
                }
            }

            let _ = va_terminate(dpy);

            if !supported.is_empty() {
                let matched_gpu = gpus
                    .iter()
                    .find(|g| g.render_node.as_deref() == Some(node_path.as_str()));
                let gpu_class = matched_gpu.map(|g| g.class);
                let display_name = match matched_gpu {
                    Some(g) => format!("VA-API Hardware ({})", g.name),
                    None => format!("VA-API Hardware ({node_path})"),
                };
                capabilities.push(EncoderCapability {
                    backend: EncoderBackend::Vaapi,
                    display_name,
                    gpu_id: matched_gpu.map(|g| g.id.clone()),
                    gpu_class,
                    supported_codecs: order_codecs(&supported),
                    vram_fps_tradeoff: encoder_tradeoff_description(
                        EncoderBackend::Vaapi,
                        gpu_class,
                    )
                    .to_owned(),
                    is_hardware: true,
                    available: true,
                });
            }
        }
    }

    capabilities
}

#[allow(unsafe_code)]
fn probe_nvenc_encoder(gpus: &[GpuInfo]) -> Option<EncoderCapability> {
    let nvidia_gpu = gpus.iter().find(|g| g.vendor == GpuVendor::Nvidia)?;

    type NvEncodeApiGetMaxSupportedVersion = unsafe extern "C" fn(version: *mut c_uint) -> c_int;

    // SAFETY: Loads `libnvidia-encode.so.1` via dlopen and queries `NvEncodeAPIGetMaxSupportedVersion`
    // with a valid stack-allocated `u32` pointer.
    let api_ok = unsafe {
        let Ok(lib) = libloading::Library::new("libnvidia-encode.so.1") else {
            return None;
        };
        let Ok(get_max_ver) =
            lib.get::<NvEncodeApiGetMaxSupportedVersion>(b"NvEncodeAPIGetMaxSupportedVersion\0")
        else {
            return None;
        };
        let mut version: c_uint = 0;
        let status = get_max_ver(&mut version);
        status == 0 && version > 0
    };

    if !api_ok {
        return None;
    }

    // Guard 1: NEVER infer VideoCodec::Av1 from driver API version >= 12.0. Report H.264
    // conservatively unless actual per-GPU encode GUIDs are queried and verified.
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

/// Computes total `DEVICE_LOCAL` VRAM bytes from Vulkan memory properties, clamping
/// `memory_heap_count` to `mem_props.memory_heaps.len()` so malformed driver metadata cannot panic.
fn device_local_vram_bytes(mem_props: &vk::PhysicalDeviceMemoryProperties) -> u64 {
    let heap_count = (mem_props.memory_heap_count as usize).min(mem_props.memory_heaps.len());
    mem_props.memory_heaps[..heap_count]
        .iter()
        .filter(|h| h.flags.contains(vk::MemoryHeapFlags::DEVICE_LOCAL))
        .map(|h| h.size)
        .sum()
}

/// Validates `vaMaxNumEntrypoints(dpy)` before allocating the unsized out-buffer for
/// `vaQueryConfigEntrypoints`. Never clamps downward (which would under-allocate against libva's
/// unsized out-pointer); rejects non-positive or implausibly large values (`> 1024`) cleanly.
fn validated_va_max_entrypoints(raw: c_int) -> Option<usize> {
    if raw <= 0 || raw > MAX_VA_ENTRYPOINTS_LIMIT {
        return None;
    }
    Some(raw as usize)
}

fn order_codecs(set: &BTreeSet<VideoCodec>) -> Vec<VideoCodec> {
    [
        VideoCodec::H264,
        VideoCodec::Vp8,
        VideoCodec::Vp9,
        VideoCodec::Av1,
    ]
    .into_iter()
    .filter(|c| set.contains(c))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_hardware_probe_smoke_test() {
        let caps = LinuxHardwareProbe.probe();
        let avail = caps.available_encoders();
        assert!(
            avail.iter().any(|e| e.backend == EncoderBackend::Software),
            "Software fallback must always be present"
        );
        // Guard 1 check: NVENC (if detected) must not speculatively advertise AV1 from driver version alone.
        for enc in avail.iter().filter(|e| e.backend == EncoderBackend::Nvenc) {
            assert!(enc.supported_codecs.contains(&VideoCodec::H264));
            assert!(!enc.supported_codecs.contains(&VideoCodec::Av1));
        }
        // Prompt trigger stays strictly consistent with GPU classes.
        assert_eq!(
            caps.should_prompt_gpu_selection(),
            caps.has_integrated_gpu() && caps.has_discrete_gpu()
        );
    }

    #[test]
    fn select_vaapi_render_nodes_skips_proprietary_nvidia_and_keeps_amd_intel_nouveau() {
        let mk_card = |name: &str, driver: Option<&str>, render_node: Option<&str>| DrmSysfsCard {
            card_name: name.to_owned(),
            vendor_id: 0,
            device_id: 0,
            driver_name: driver.map(str::to_owned),
            boot_vga: false,
            render_node: render_node.map(str::to_owned),
        };

        // 1. Proprietary NVIDIA-only host -> zero VA-API render nodes probed.
        let nvidia_only = vec![mk_card(
            "card0",
            Some("nvidia"),
            Some("/dev/dri/renderD128"),
        )];
        assert!(select_vaapi_render_nodes(&nvidia_only).is_empty());

        // 2. Dual-GPU Intel + proprietary NVIDIA laptop -> Intel node kept, NVIDIA skipped.
        let dual_intel_nvidia = vec![
            mk_card("card0", Some("i915"), Some("/dev/dri/renderD128")),
            mk_card("card1", Some("nvidia"), Some("/dev/dri/renderD129")),
        ];
        assert_eq!(
            select_vaapi_render_nodes(&dual_intel_nvidia),
            vec!["/dev/dri/renderD128".to_owned()]
        );

        // 3. AMD + Intel Xe + Nouveau -> all retained, sorted, deduplicated.
        let open_drivers = vec![
            mk_card("card2", Some("nouveau"), Some("/dev/dri/renderD130")),
            mk_card("card1", Some("amdgpu"), Some("/dev/dri/renderD129")),
            mk_card("card0", Some("xe"), Some("/dev/dri/renderD128")),
            mk_card("card3", Some("amdgpu"), Some("/dev/dri/renderD129")),
        ];
        assert_eq!(
            select_vaapi_render_nodes(&open_drivers),
            vec![
                "/dev/dri/renderD128".to_owned(),
                "/dev/dri/renderD129".to_owned(),
                "/dev/dri/renderD130".to_owned(),
            ]
        );
    }

    #[test]
    fn validated_va_max_entrypoints_rejects_out_of_range_and_never_clamps_downward() {
        assert_eq!(validated_va_max_entrypoints(c_int::MIN), None);
        assert_eq!(validated_va_max_entrypoints(-1), None);
        assert_eq!(validated_va_max_entrypoints(0), None);
        assert_eq!(validated_va_max_entrypoints(1), Some(1));
        assert_eq!(validated_va_max_entrypoints(64), Some(64));
        assert_eq!(validated_va_max_entrypoints(65), Some(65));
        assert_eq!(validated_va_max_entrypoints(1024), Some(1024));
        assert_eq!(validated_va_max_entrypoints(1025), None);
        assert_eq!(validated_va_max_entrypoints(c_int::MAX), None);
    }

    #[test]
    fn device_local_vram_bytes_clamps_oversized_heap_count() {
        let mut mem_props = vk::PhysicalDeviceMemoryProperties::default();
        mem_props.memory_heaps[0] = vk::MemoryHeap {
            size: 4 * 1024 * 1024 * 1024,
            flags: vk::MemoryHeapFlags::DEVICE_LOCAL,
        };
        mem_props.memory_heaps[1] = vk::MemoryHeap {
            size: 16 * 1024 * 1024 * 1024,
            flags: vk::MemoryHeapFlags::empty(),
        };
        mem_props.memory_heaps[2] = vk::MemoryHeap {
            size: 256 * 1024 * 1024,
            flags: vk::MemoryHeapFlags::DEVICE_LOCAL,
        };

        mem_props.memory_heap_count = 2;
        assert_eq!(device_local_vram_bytes(&mem_props), 4 * 1024 * 1024 * 1024);

        // Oversized count from malformed driver metadata must clamp to array length without panic.
        mem_props.memory_heap_count = (mem_props.memory_heaps.len() as u32) + 99;
        assert_eq!(
            device_local_vram_bytes(&mem_props),
            (4 * 1024 + 256) * 1024 * 1024
        );

        mem_props.memory_heap_count = u32::MAX;
        assert_eq!(
            device_local_vram_bytes(&mem_props),
            (4 * 1024 + 256) * 1024 * 1024
        );
    }

    #[test]
    fn finalize_probed_pipewire_devices_uses_effective_default_and_metadata() {
        let nodes = vec![
            ProbedPipewireNode {
                direction: AudioDeviceDirection::Input,
                display_name: "EasyEffects Source".to_owned(),
                node_name: "easyeffects_source".to_owned(),
            },
            // Suspended hardware node remains selectable even when not the active default.
            ProbedPipewireNode {
                direction: AudioDeviceDirection::Input,
                display_name: "USB Studio Mic (Suspended)".to_owned(),
                node_name: "alsa_input.usb-studio-mic".to_owned(),
            },
            ProbedPipewireNode {
                direction: AudioDeviceDirection::Input,
                display_name: "Monitor of Built-in Audio".to_owned(),
                node_name: "alsa_output.pci.analog-stereo.monitor".to_owned(),
            },
            ProbedPipewireNode {
                direction: AudioDeviceDirection::Output,
                display_name: "Dummy Output".to_owned(),
                node_name: "auto_null".to_owned(),
            },
            ProbedPipewireNode {
                direction: AudioDeviceDirection::Output,
                display_name: "Headphones".to_owned(),
                node_name: "alsa_output.headphones".to_owned(),
            },
        ];
        let defaults = ProbedPipewireDefaults {
            effective_source: Some("easyeffects_source".to_owned()),
            configured_source: Some("alsa_input.usb-studio-mic".to_owned()),
            effective_sink: Some("alsa_output.headphones".to_owned()),
            configured_sink: Some("auto_null".to_owned()),
        };

        let (inputs, outputs) = finalize_probed_pipewire_devices(nodes, &defaults);

        assert_eq!(inputs.len(), 2, "monitor pseudo-source must be filtered");
        let ee = inputs
            .iter()
            .find(|d| d.node_name.as_deref() == Some("easyeffects_source"))
            .expect("EasyEffects Source should be kept");
        assert!(ee.is_default, "effective default.audio.source must win");
        assert!(ee.is_virtual, "EasyEffects Source must be flagged virtual");

        let usb = inputs
            .iter()
            .find(|d| d.node_name.as_deref() == Some("alsa_input.usb-studio-mic"))
            .expect("Suspended node should remain selectable");
        assert!(
            !usb.is_default,
            "default.configured.audio.source must NOT override effective default"
        );
        assert!(!usb.is_virtual);

        let dummy = outputs
            .iter()
            .find(|d| d.node_name.as_deref() == Some("auto_null"))
            .expect("Dummy Output stays in outputs for warning UI");
        assert!(dummy.is_virtual);
        assert!(!dummy.is_default);

        let hp = outputs
            .iter()
            .find(|d| d.node_name.as_deref() == Some("alsa_output.headphones"))
            .expect("Headphones should be present");
        assert!(hp.is_default, "effective default.audio.sink must win");
        assert!(!hp.is_virtual);
    }
}
