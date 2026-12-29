//! RATRIX PATCH (P02 D-2, v0.5.0 M1): hardware-first backend & adapter selection policy.
//!
//! Upstream creates every window's `wgpu::Instance` with `VULKAN | GL`. Enabling the GL
//! backend makes wgpu load and initialize EGL (on NVIDIA: `libnvidia-eglcore`, ~28 MiB RSS and
//! a GL context's worth of VRAM) even though the Vulkan adapter is the one selected.
//!
//! Strict adapter preference ordering across Wayland, X11, and Windows:
//! 1. **Hardware Vulkan** (discrete/integrated GPU; explicitly rejecting `DeviceType::Cpu` and
//!    known software names such as `llvmpipe`, `lavapipe`, and `Microsoft Basic Render Driver`).
//! 2. **Hardware GL / DX12** (non-CPU hardware adapter).
//! 3. **Software fallback** (`llvmpipe` GL preferred over `lavapipe` Vulkan on Linux Xvfb /
//!    headless, preserving the `v0.4.11` software-only fallback when zero hardware GPUs exist).
//!
//! Dependency-free on purpose: `tests/gpui_vendor_patches.rs` in the Ratrix workspace compiles
//! this exact file to run the tests below, because this vendored crate is not a workspace member.

/// The backends a `wgpu::Instance` is created with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BackendSet {
    /// `wgpu::Backends::VULKAN`: never initializes EGL.
    Vulkan,
    /// `wgpu::Backends::GL`: GL/EGL only, avoiding a conflicting Vulkan surface.
    Gl,
    /// `wgpu::Backends::DX12 | wgpu::Backends::GL`: non-Vulkan hardware backends on non-Linux.
    Dx12AndGl,
    /// `wgpu::Backends::VULKAN | wgpu::Backends::DX12 | wgpu::Backends::GL`: full software fallback set.
    VulkanDx12AndGl,
}

/// One way to create a GPU context for a window surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BackendAttempt {
    pub(crate) backends: BackendSet,
    /// Skip software adapters (`DeviceType::Cpu` or known software renderer names) for this attempt.
    pub(crate) reject_software: bool,
}

/// Dependency-free mirror of `wgpu::Backend` for deterministic sorting and display formatting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AdapterBackend {
    Vulkan,
    Dx12,
    Metal,
    Gl,
    BrowserWebGpu,
    Other,
}

impl AdapterBackend {
    #[inline]
    pub(crate) const fn display_name(self) -> &'static str {
        match self {
            Self::Vulkan => "Vulkan",
            Self::Dx12 => "DirectX 12",
            Self::Metal => "Metal",
            Self::Gl => "OpenGL",
            Self::BrowserWebGpu => "WebGPU",
            Self::Other => "Unknown",
        }
    }
}

/// Dependency-free mirror of `wgpu::DeviceType` for deterministic sorting and display formatting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AdapterDeviceType {
    DiscreteGpu,
    IntegratedGpu,
    VirtualGpu,
    Cpu,
    Other,
}

impl AdapterDeviceType {
    #[inline]
    pub(crate) const fn display_name(self) -> &'static str {
        match self {
            Self::DiscreteGpu => "Discrete GPU",
            Self::IntegratedGpu => "Integrated GPU",
            Self::VirtualGpu => "Virtual GPU",
            Self::Cpu => "CPU",
            Self::Other => "Other",
        }
    }
}

/// Metadata extracted from a `wgpu::Adapter` for deterministic hardware-first ranking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AdapterCandidate<'a> {
    pub(crate) vendor: u32,
    pub(crate) device: u32,
    pub(crate) device_type: AdapterDeviceType,
    pub(crate) backend: AdapterBackend,
    pub(crate) name: &'a str,
    pub(crate) driver: &'a str,
    pub(crate) driver_info: &'a str,
}

/// Known CPU / software renderer identifiers (case-insensitive substring match).
const SOFTWARE_ADAPTER_TOKENS: [&str; 7] = [
    "llvmpipe",
    "lavapipe",
    "microsoft basic render driver",
    "softpipe",
    "swrast",
    "swiftshader",
    "mesa offscreen",
];

/// Returns `true` when a name or driver string identifies a CPU/software renderer.
pub(crate) fn is_software_adapter_name(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    SOFTWARE_ADAPTER_TOKENS
        .iter()
        .any(|token| lower.contains(token))
}

/// Returns `true` when an adapter is a CPU/software fallback either by `DeviceType::Cpu` or by
/// known software renderer names (`llvmpipe`, `lavapipe`, `Microsoft Basic Render Driver`, etc.).
pub(crate) fn is_software_adapter(
    device_type: AdapterDeviceType,
    name: &str,
    driver: &str,
    driver_info: &str,
) -> bool {
    device_type == AdapterDeviceType::Cpu
        || is_software_adapter_name(name)
        || is_software_adapter_name(driver)
        || is_software_adapter_name(driver_info)
}

/// Sort key enforcing strict hardware-first preference:
///
/// 1. Hardware adapters strictly before software adapters (`is_software: 0 < 1`).
/// 2. Explicit `GPUI_DEVICE_ID` match (hardware adapters with non-zero PCI device ID only).
/// 3. Tier:
///    - `0`: Hardware Vulkan
///    - `1`: Hardware GL / DX12 / Metal / Other
///    - `2`: Software fallback
/// 4. Compositor GPU match on hybrid laptops (`compositor_gpu`, hardware adapters only).
/// 5. Device type (`DiscreteGpu < IntegratedGpu < Other < VirtualGpu < Cpu`).
/// 6. Sub-backend tie-breaker:
///    - Hardware Tier 1: `Dx12`/`Metal` (`0`) before `Gl` (`1`) before `Other` (`2`).
///    - Software Tier 2: `Gl` (`llvmpipe`, `0`) before `Dx12` (`WARP`, `1`) before `Vulkan`
///      (`lavapipe`, `2`) before `Other` (`3`).
pub(crate) fn adapter_sort_key(
    candidate: &AdapterCandidate<'_>,
    device_id_filter: Option<u32>,
    compositor_gpu: Option<(u32, u32)>,
) -> (u8, u8, u8, u8, u8, u8) {
    let software = is_software_adapter(
        candidate.device_type,
        candidate.name,
        candidate.driver,
        candidate.driver_info,
    );
    let software_rank: u8 = u8::from(software);

    // Backends like OpenGL report device=0 for all adapters, so PCI ID matching is only
    // meaningful when non-zero and never elevates a software renderer ahead of hardware.
    let device_known = !software && candidate.device != 0;
    let user_override: u8 = match device_id_filter {
        Some(id) if device_known && candidate.device == id => 0,
        _ => 1,
    };
    let compositor_match: u8 = match compositor_gpu {
        Some((vendor_id, device_id))
            if device_known && candidate.vendor == vendor_id && candidate.device == device_id =>
        {
            0
        }
        _ => 1,
    };

    let tier: u8 = if software {
        2
    } else if candidate.backend == AdapterBackend::Vulkan {
        0
    } else {
        1
    };

    let type_priority: u8 = if software {
        4
    } else {
        match candidate.device_type {
            AdapterDeviceType::DiscreteGpu => 0,
            AdapterDeviceType::IntegratedGpu => 1,
            AdapterDeviceType::Other => 2,
            AdapterDeviceType::VirtualGpu => 3,
            AdapterDeviceType::Cpu => 4,
        }
    };

    let sub_backend: u8 = if software {
        match candidate.backend {
            AdapterBackend::Gl => 0,
            AdapterBackend::Dx12 => 1,
            AdapterBackend::Vulkan => 2,
            _ => 3,
        }
    } else {
        match candidate.backend {
            AdapterBackend::Vulkan | AdapterBackend::Dx12 | AdapterBackend::Metal => 0,
            AdapterBackend::Gl => 1,
            _ => 2,
        }
    };

    (
        software_rank,
        user_override,
        tier,
        compositor_match,
        type_priority,
        sub_backend,
    )
}

/// Selects the highest-priority adapter index from `candidates` using [`adapter_sort_key`],
/// optionally skipping software adapters when `reject_software` is `true`.
#[cfg(test)]
pub(crate) fn select_best_adapter_index(
    candidates: &[AdapterCandidate<'_>],
    device_id_filter: Option<u32>,
    compositor_gpu: Option<(u32, u32)>,
    reject_software: bool,
) -> Option<usize> {
    candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            !reject_software || !is_software_adapter(c.device_type, c.name, c.driver, c.driver_info)
        })
        .min_by_key(|(_, c)| adapter_sort_key(c, device_id_filter, compositor_gpu))
        .map(|(idx, _)| idx)
}

/// The attempts to make, in order. `reject_software` is the caller's own requirement (set
/// during device-loss recovery) and applies to every attempt.
///
/// On Linux (`vulkan_first = true`):
/// 1. Hardware Vulkan (`Vulkan`, `reject_software: true`) — avoids initializing EGL when a
///    hardware Vulkan GPU is available.
/// 2. Hardware GL (`Gl`, `reject_software: true`) — prefers hardware GL over any CPU fallback.
/// 3. Software GL (`Gl`, `reject_software: false`) — prefers `llvmpipe` over `lavapipe` on
///    software-only Xvfb/headless hosts (when `!reject_software`).
/// 4. Software Vulkan (`Vulkan`, `reject_software: false`) — last resort when `!reject_software`.
///
/// On non-Linux (`vulkan_first = false`, e.g. Windows):
/// 1. Hardware Vulkan (`Vulkan`, `reject_software: true`).
/// 2. Hardware DX12 / GL (`Dx12AndGl`, `reject_software: true`).
/// 3. Software fallback (`VulkanDx12AndGl`, `reject_software: false`) when `!reject_software`.
pub(crate) fn surface_backend_attempts(
    vulkan_first: bool,
    reject_software: bool,
) -> Vec<BackendAttempt> {
    if vulkan_first {
        let mut attempts = vec![
            BackendAttempt {
                backends: BackendSet::Vulkan,
                reject_software: true,
            },
            BackendAttempt {
                backends: BackendSet::Gl,
                reject_software: true,
            },
        ];
        if !reject_software {
            attempts.push(BackendAttempt {
                backends: BackendSet::Gl,
                reject_software: false,
            });
            attempts.push(BackendAttempt {
                backends: BackendSet::Vulkan,
                reject_software: false,
            });
        }
        attempts
    } else {
        let mut attempts = vec![
            BackendAttempt {
                backends: BackendSet::Vulkan,
                reject_software: true,
            },
            BackendAttempt {
                backends: BackendSet::Dx12AndGl,
                reject_software: true,
            },
        ];
        if !reject_software {
            attempts.push(BackendAttempt {
                backends: BackendSet::VulkanDx12AndGl,
                reject_software: false,
            });
        }
        attempts
    }
}

/// Dependency-free state tracker for active GPUI adapter telemetry across startup,
/// tray window recreation (`WgpuContext` drop -> recreate), and device-loss recovery.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ActiveAdapterTelemetry<T> {
    generation: u64,
    active: Option<T>,
}

impl<T: Clone> ActiveAdapterTelemetry<T> {
    pub(crate) const fn new() -> Self {
        Self {
            generation: 0,
            active: None,
        }
    }

    #[allow(dead_code)]
    pub(crate) fn next_generation(&self) -> u64 {
        self.generation.wrapping_add(1)
    }

    pub(crate) fn record(&mut self, value: T) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.active = Some(value);
        self.generation
    }

    #[allow(dead_code)]
    pub(crate) fn active_snapshot(&self) -> Option<T> {
        self.active.clone()
    }

    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Option<(u64, T)> {
        self.active.clone().map(|v| (self.generation, v))
    }
}

/// Runs `attempt` for each entry until one succeeds, reporting each failure that is followed
/// by another attempt to `on_fallback`. Returns the last error if every attempt fails.
///
/// # Panics
/// If `attempts` is empty.
pub(crate) fn first_usable<T, E>(
    attempts: &[BackendAttempt],
    mut attempt: impl FnMut(BackendAttempt) -> Result<T, E>,
    mut on_fallback: impl FnMut(BackendAttempt, &E),
) -> Result<T, E> {
    let (last, earlier) = attempts.split_last().expect("at least one backend attempt");
    for &candidate in earlier {
        match attempt(candidate) {
            Ok(value) => return Ok(value),
            Err(error) => on_fallback(candidate, &error),
        }
    }
    attempt(*last)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VULKAN_HW_ONLY: BackendAttempt = BackendAttempt {
        backends: BackendSet::Vulkan,
        reject_software: true,
    };
    const VULKAN_ANY: BackendAttempt = BackendAttempt {
        backends: BackendSet::Vulkan,
        reject_software: false,
    };
    const GL_HW_ONLY: BackendAttempt = BackendAttempt {
        backends: BackendSet::Gl,
        reject_software: true,
    };
    const GL_ANY: BackendAttempt = BackendAttempt {
        backends: BackendSet::Gl,
        reject_software: false,
    };
    const DX12_GL_HW_ONLY: BackendAttempt = BackendAttempt {
        backends: BackendSet::Dx12AndGl,
        reject_software: true,
    };
    const ALL_ANY: BackendAttempt = BackendAttempt {
        backends: BackendSet::VulkanDx12AndGl,
        reject_software: false,
    };

    fn cand<'a>(
        name: &'a str,
        backend: AdapterBackend,
        device_type: AdapterDeviceType,
        vendor: u32,
        device: u32,
        driver: &'a str,
    ) -> AdapterCandidate<'a> {
        AdapterCandidate {
            vendor,
            device,
            device_type,
            backend,
            name,
            driver,
            driver_info: "",
        }
    }

    #[test]
    fn vulkan_first_tries_hardware_vulkan_then_hardware_gl_then_software_gl_then_software_vulkan() {
        assert_eq!(
            surface_backend_attempts(true, false),
            [VULKAN_HW_ONLY, GL_HW_ONLY, GL_ANY, VULKAN_ANY]
        );
    }

    #[test]
    fn recovery_rejects_software_on_every_attempt() {
        assert_eq!(
            surface_backend_attempts(true, true),
            [VULKAN_HW_ONLY, GL_HW_ONLY]
        );
        assert_eq!(
            surface_backend_attempts(false, true),
            [VULKAN_HW_ONLY, DX12_GL_HW_ONLY]
        );
    }

    #[test]
    fn non_linux_enforces_hardware_vulkan_then_dx12_gl_then_software_fallback() {
        assert_eq!(
            surface_backend_attempts(false, false),
            [VULKAN_HW_ONLY, DX12_GL_HW_ONLY, ALL_ANY]
        );
    }

    #[test]
    fn working_vulkan_never_creates_a_gl_instance() {
        let mut tried = Vec::new();
        let mut fallbacks = 0;
        let result: Result<&str, &str> = first_usable(
            &surface_backend_attempts(true, false),
            |a| {
                tried.push(a.backends);
                Ok("vulkan")
            },
            |_, _| fallbacks += 1,
        );
        assert_eq!(result, Ok("vulkan"));
        assert_eq!(tried, [BackendSet::Vulkan]);
        assert_eq!(fallbacks, 0);
    }

    #[test]
    fn hardware_gl_beats_software_vulkan_and_software_gl() {
        let mut tried = Vec::new();
        let result: Result<&str, &str> = first_usable(
            &surface_backend_attempts(true, false),
            |a| {
                tried.push(a);
                match a {
                    VULKAN_HW_ONLY => Err("no hardware Vulkan adapter"),
                    GL_HW_ONLY => Ok("hw-gl"),
                    GL_ANY => Ok("llvmpipe"),
                    VULKAN_ANY => Ok("lavapipe"),
                    other => panic!("unexpected attempt: {other:?}"),
                }
            },
            |_, _| {},
        );
        assert_eq!(result, Ok("hw-gl"));
        assert_eq!(tried, [VULKAN_HW_ONLY, GL_HW_ONLY]);

        // Also verify adapter_sort_key directly when GL + software adapters are enumerated together
        // in any order, including when llvmpipe misreports DeviceType::Other.
        let lavapipe = cand(
            "llvmpipe (LLVM 19.1.0, 256 bits)",
            AdapterBackend::Vulkan,
            AdapterDeviceType::Cpu,
            0x10005,
            0,
            "llvmpipe",
        );
        let llvmpipe_other = cand(
            "llvmpipe (LLVM 19.1.0, 256 bits)",
            AdapterBackend::Gl,
            AdapterDeviceType::Other,
            0,
            0,
            "Mesa",
        );
        let hw_gl = cand(
            "AMD Radeon Graphics (radeonsi, renoir)",
            AdapterBackend::Gl,
            AdapterDeviceType::Other,
            0,
            0,
            "Mesa",
        );

        for order in [
            [lavapipe.clone(), llvmpipe_other.clone(), hw_gl.clone()],
            [llvmpipe_other.clone(), lavapipe.clone(), hw_gl.clone()],
            [hw_gl.clone(), llvmpipe_other.clone(), lavapipe.clone()],
        ] {
            let best_hw_only = select_best_adapter_index(&order, None, None, true)
                .expect("hardware GL must be selected even with reject_software=true");
            assert_eq!(order[best_hw_only].name, hw_gl.name);
            let best_any = select_best_adapter_index(&order, None, None, false)
                .expect("hardware GL must beat lavapipe and llvmpipe");
            assert_eq!(order[best_any].name, hw_gl.name);
        }
    }

    #[test]
    fn hardware_vulkan_beats_software_adapters_regardless_of_enumeration_order() {
        let discrete_vk = cand(
            "NVIDIA GeForce RTX 4070",
            AdapterBackend::Vulkan,
            AdapterDeviceType::DiscreteGpu,
            0x10de,
            0x2786,
            "NVIDIA",
        );
        let integrated_vk = cand(
            "Intel(R) Iris(R) Xe Graphics (ADL GT2)",
            AdapterBackend::Vulkan,
            AdapterDeviceType::IntegratedGpu,
            0x8086,
            0x46a6,
            "Intel open-source Mesa driver",
        );
        let llvmpipe_gl = cand(
            "llvmpipe (LLVM 18.1.8, 256 bits)",
            AdapterBackend::Gl,
            AdapterDeviceType::Cpu,
            0,
            0,
            "Mesa",
        );
        let lavapipe_vk = cand(
            "llvmpipe (LLVM 18.1.8, 256 bits)",
            AdapterBackend::Vulkan,
            AdapterDeviceType::Cpu,
            0x10005,
            0,
            "llvmpipe",
        );
        let warp_dx12 = cand(
            "Microsoft Basic Render Driver",
            AdapterBackend::Dx12,
            AdapterDeviceType::Other,
            0x1414,
            0x008c,
            "Microsoft",
        );

        // Discrete Vulkan beats llvmpipe, lavapipe, and WARP in every order.
        for order in [
            [
                llvmpipe_gl.clone(),
                lavapipe_vk.clone(),
                warp_dx12.clone(),
                discrete_vk.clone(),
            ],
            [
                lavapipe_vk.clone(),
                discrete_vk.clone(),
                llvmpipe_gl.clone(),
                warp_dx12.clone(),
            ],
        ] {
            let idx = select_best_adapter_index(&order, None, None, false).unwrap();
            assert_eq!(order[idx].name, discrete_vk.name);
            assert!(!is_software_adapter(
                order[idx].device_type,
                order[idx].name,
                order[idx].driver,
                order[idx].driver_info
            ));
        }

        // Integrated Vulkan beats llvmpipe, lavapipe, and WARP in every order.
        for order in [
            [
                lavapipe_vk.clone(),
                llvmpipe_gl.clone(),
                warp_dx12.clone(),
                integrated_vk.clone(),
            ],
            [
                warp_dx12.clone(),
                integrated_vk.clone(),
                lavapipe_vk.clone(),
                llvmpipe_gl.clone(),
            ],
        ] {
            let idx = select_best_adapter_index(&order, None, None, false).unwrap();
            assert_eq!(order[idx].name, integrated_vk.name);
        }

        // Software names with DeviceType::Other are explicitly rejected when reject_software=true.
        let sw_only = [warp_dx12, llvmpipe_gl, lavapipe_vk];
        assert_eq!(select_best_adapter_index(&sw_only, None, None, true), None);
    }

    #[test]
    fn software_only_host_falls_back_to_llvmpipe_gl_before_lavapipe_and_flags_software() {
        let mut tried = Vec::new();
        let mut fallbacks = Vec::new();
        let result = first_usable(
            &surface_backend_attempts(true, false),
            |a| {
                tried.push(a);
                match a {
                    VULKAN_HW_ONLY => Err("no hardware Vulkan adapter"),
                    GL_HW_ONLY => Err("no hardware GL adapter"),
                    GL_ANY => Ok("llvmpipe"),
                    VULKAN_ANY => Ok("lavapipe"),
                    other => panic!("unexpected attempt: {other:?}"),
                }
            },
            |a, e: &&str| fallbacks.push((a, *e)),
        );
        assert_eq!(result, Ok("llvmpipe"));
        assert_eq!(tried, [VULKAN_HW_ONLY, GL_HW_ONLY, GL_ANY]);
        assert_eq!(
            fallbacks,
            [
                (VULKAN_HW_ONLY, "no hardware Vulkan adapter"),
                (GL_HW_ONLY, "no hardware GL adapter"),
            ]
        );

        let lavapipe = cand(
            "llvmpipe (LLVM 19.1.0, 256 bits)",
            AdapterBackend::Vulkan,
            AdapterDeviceType::Cpu,
            0x10005,
            0,
            "llvmpipe",
        );
        let llvmpipe = cand(
            "llvmpipe (LLVM 19.1.0, 256 bits)",
            AdapterBackend::Gl,
            AdapterDeviceType::Cpu,
            0,
            0,
            "Mesa",
        );
        let list = [lavapipe, llvmpipe];
        assert_eq!(select_best_adapter_index(&list, None, None, true), None);
        let chosen = select_best_adapter_index(&list, None, None, false)
            .expect("software-only host must still select llvmpipe GL");
        assert_eq!(list[chosen].backend, AdapterBackend::Gl);
        assert!(is_software_adapter(
            list[chosen].device_type,
            list[chosen].name,
            list[chosen].driver,
            list[chosen].driver_info
        ));
    }

    #[test]
    fn missing_hardware_vulkan_and_gl_falls_back_to_software_vulkan() {
        let mut tried = Vec::new();
        let mut fallbacks = Vec::new();
        let result = first_usable(
            &surface_backend_attempts(true, false),
            |a| {
                tried.push(a);
                match a {
                    VULKAN_HW_ONLY => Err("no hardware Vulkan adapter"),
                    GL_HW_ONLY => Err("no hardware GL adapter"),
                    GL_ANY => Err("no GL/EGL adapter"),
                    VULKAN_ANY => Ok("lavapipe"),
                    other => panic!("unexpected attempt: {other:?}"),
                }
            },
            |a, e: &&str| fallbacks.push((a, *e)),
        );
        assert_eq!(result, Ok("lavapipe"));
        assert_eq!(tried, [VULKAN_HW_ONLY, GL_HW_ONLY, GL_ANY, VULKAN_ANY]);
        assert_eq!(
            fallbacks,
            [
                (VULKAN_HW_ONLY, "no hardware Vulkan adapter"),
                (GL_HW_ONLY, "no hardware GL adapter"),
                (GL_ANY, "no GL/EGL adapter"),
            ]
        );
    }

    #[test]
    fn hybrid_laptop_preserves_compositor_gpu_across_startup_and_tray_recreate() {
        let intel_igpu = cand(
            "Intel(R) Xe Graphics",
            AdapterBackend::Vulkan,
            AdapterDeviceType::IntegratedGpu,
            0x8086,
            0x46a6,
            "Intel open-source Mesa driver",
        );
        let nvidia_dgpu = cand(
            "NVIDIA GeForce RTX 4060 Laptop GPU",
            AdapterBackend::Vulkan,
            AdapterDeviceType::DiscreteGpu,
            0x10de,
            0x28e0,
            "NVIDIA",
        );
        let llvmpipe = cand(
            "llvmpipe (LLVM 18.1.8, 256 bits)",
            AdapterBackend::Gl,
            AdapterDeviceType::Cpu,
            0,
            0,
            "Mesa",
        );

        let compositor_hint = Some((0x8086, 0x46a6));
        let candidates = [llvmpipe, nvidia_dgpu, intel_igpu];

        // Startup selection + simulated tray close -> tray reopen with preserved compositor_gpu
        // must both select the compositor iGPU (and never fall back to llvmpipe) while bumping
        // active adapter telemetry generation on recreation.
        let mut telemetry = ActiveAdapterTelemetry::new();
        let startup_idx = select_best_adapter_index(&candidates, None, compositor_hint, true)
            .expect("startup selects compositor iGPU");
        let startup_gen = telemetry.record((
            candidates[startup_idx].name.to_owned(),
            candidates[startup_idx].backend.display_name(),
            is_software_adapter(
                candidates[startup_idx].device_type,
                candidates[startup_idx].name,
                candidates[startup_idx].driver,
                candidates[startup_idx].driver_info,
            ),
        ));
        assert_eq!(startup_gen, 1);

        // Simulated tray recreate after WgpuContext release re-selects the hardware adapter and
        // updates active adapter telemetry cleanly.
        let tray_reopen_idx = select_best_adapter_index(&candidates, None, compositor_hint, true)
            .expect("tray reopen selects compositor iGPU identically");
        let reopen_gen = telemetry.record((
            candidates[tray_reopen_idx].name.to_owned(),
            candidates[tray_reopen_idx].backend.display_name(),
            is_software_adapter(
                candidates[tray_reopen_idx].device_type,
                candidates[tray_reopen_idx].name,
                candidates[tray_reopen_idx].driver,
                candidates[tray_reopen_idx].driver_info,
            ),
        ));
        assert_eq!(startup_idx, tray_reopen_idx);
        assert_eq!(reopen_gen, 2);
        assert_eq!(
            telemetry.snapshot(),
            Some((2, ("Intel(R) Xe Graphics".to_owned(), "Vulkan", false)))
        );

        // Explicit GPUI_DEVICE_ID override still wins over compositor_gpu.
        let override_idx =
            select_best_adapter_index(&candidates, Some(0x28e0), compositor_hint, true)
                .expect("GPUI_DEVICE_ID selects RTX 4060");
        assert_eq!(
            candidates[override_idx].name,
            "NVIDIA GeForce RTX 4060 Laptop GPU"
        );
    }

    #[test]
    fn every_attempt_failing_returns_the_last_error() {
        let mut fallbacks = 0;
        let result: Result<(), String> = first_usable(
            &surface_backend_attempts(true, false),
            |a| {
                Err(format!(
                    "{:?}(reject_software={}) failed",
                    a.backends, a.reject_software
                ))
            },
            |_, _| fallbacks += 1,
        );
        assert_eq!(
            result,
            Err("Vulkan(reject_software=false) failed".to_owned())
        );
        assert_eq!(fallbacks, 3, "the final failure is returned, not reported");
    }

    #[test]
    fn virtual_gpu_beats_software_other_and_display_names_cover_all_variants() {
        let virtio = cand(
            "Virtio-GPU Venus",
            AdapterBackend::Vulkan,
            AdapterDeviceType::VirtualGpu,
            0x1af4,
            0x1050,
            "venus",
        );
        let llvmpipe_other = cand(
            "llvmpipe (LLVM 19.1.0, 256 bits)",
            AdapterBackend::Gl,
            AdapterDeviceType::Other,
            0,
            0,
            "Mesa",
        );
        let list = [llvmpipe_other, virtio];
        let best = select_best_adapter_index(&list, None, None, false)
            .expect("VirtualGpu must beat software llvmpipe even if llvmpipe reports Other");
        assert_eq!(list[best].name, "Virtio-GPU Venus");

        assert_eq!(AdapterBackend::Vulkan.display_name(), "Vulkan");
        assert_eq!(AdapterBackend::Dx12.display_name(), "DirectX 12");
        assert_eq!(AdapterBackend::Metal.display_name(), "Metal");
        assert_eq!(AdapterBackend::Gl.display_name(), "OpenGL");
        assert_eq!(AdapterBackend::BrowserWebGpu.display_name(), "WebGPU");
        assert_eq!(AdapterBackend::Other.display_name(), "Unknown");

        assert_eq!(
            AdapterDeviceType::DiscreteGpu.display_name(),
            "Discrete GPU"
        );
        assert_eq!(
            AdapterDeviceType::IntegratedGpu.display_name(),
            "Integrated GPU"
        );
        assert_eq!(AdapterDeviceType::VirtualGpu.display_name(), "Virtual GPU");
        assert_eq!(AdapterDeviceType::Cpu.display_name(), "CPU");
        assert_eq!(AdapterDeviceType::Other.display_name(), "Other");
    }
}
