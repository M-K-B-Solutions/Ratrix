#[cfg(not(target_family = "wasm"))]
use crate::{WgpuRenderer, WgpuSurfaceConfig};
#[cfg(not(target_family = "wasm"))]
use anyhow::Context as _;
#[cfg(not(target_family = "wasm"))]
use gpui_util::ResultExt;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use wgpu::TextureFormat;

/// RATRIX PATCH (v0.5.0 M1): snapshot of a single enumerated `wgpu` adapter for startup /
/// tray-restore diagnostics.
#[cfg(not(target_family = "wasm"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumeratedGpuAdapterInfo {
    pub adapter_name: String,
    pub backend: String,
    pub device_type: String,
    pub vendor: u32,
    pub device: u32,
    pub driver_name: String,
    pub driver_info: String,
    pub is_software: bool,
}

/// RATRIX PATCH (v0.5.0 M1): snapshot of the active GPUI `wgpu` adapter selected for the window
/// renderer, plus all adapters enumerated while creating that context.
#[cfg(not(target_family = "wasm"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveGpuAdapterInfo {
    pub generation: u64,
    pub adapter_name: String,
    pub backend: String,
    pub device_type: String,
    pub vendor: u32,
    pub device: u32,
    pub driver_name: String,
    pub driver_info: String,
    pub is_software_fallback: bool,
    pub enumerated_adapters: Vec<EnumeratedGpuAdapterInfo>,
}

#[cfg(not(target_family = "wasm"))]
static ACTIVE_GPU_ADAPTER: Mutex<crate::backend_policy::ActiveAdapterTelemetry<ActiveGpuAdapterInfo>> =
    Mutex::new(crate::backend_policy::ActiveAdapterTelemetry::new());

/// RATRIX PATCH (v0.5.0 M1): returns the most recently selected active GPUI `wgpu` adapter
/// snapshot (updated on initial window creation, tray reopen, and device-loss recovery).
#[cfg(not(target_family = "wasm"))]
pub fn active_gpu_adapter_info() -> Option<ActiveGpuAdapterInfo> {
    ACTIVE_GPU_ADAPTER.lock().active_snapshot()
}

#[cfg(not(target_family = "wasm"))]
pub(crate) fn map_backend(backend: wgpu::Backend) -> crate::backend_policy::AdapterBackend {
    match backend {
        wgpu::Backend::Vulkan => crate::backend_policy::AdapterBackend::Vulkan,
        wgpu::Backend::Dx12 => crate::backend_policy::AdapterBackend::Dx12,
        wgpu::Backend::Metal => crate::backend_policy::AdapterBackend::Metal,
        wgpu::Backend::Gl => crate::backend_policy::AdapterBackend::Gl,
        wgpu::Backend::BrowserWebGpu => crate::backend_policy::AdapterBackend::BrowserWebGpu,
        _ => crate::backend_policy::AdapterBackend::Other,
    }
}

#[cfg(not(target_family = "wasm"))]
pub(crate) fn map_device_type(
    device_type: wgpu::DeviceType,
) -> crate::backend_policy::AdapterDeviceType {
    match device_type {
        wgpu::DeviceType::DiscreteGpu => crate::backend_policy::AdapterDeviceType::DiscreteGpu,
        wgpu::DeviceType::IntegratedGpu => crate::backend_policy::AdapterDeviceType::IntegratedGpu,
        wgpu::DeviceType::VirtualGpu => crate::backend_policy::AdapterDeviceType::VirtualGpu,
        wgpu::DeviceType::Cpu => crate::backend_policy::AdapterDeviceType::Cpu,
        wgpu::DeviceType::Other => crate::backend_policy::AdapterDeviceType::Other,
    }
}

#[cfg(not(target_family = "wasm"))]
pub(crate) fn is_software_wgpu_adapter_info(info: &wgpu::AdapterInfo) -> bool {
    crate::backend_policy::is_software_adapter(
        map_device_type(info.device_type),
        &info.name,
        &info.driver,
        &info.driver_info,
    )
}

#[cfg(not(target_family = "wasm"))]
fn record_active_gpu_adapter_snapshot(
    info: &wgpu::AdapterInfo,
    enumerated_adapters: Vec<EnumeratedGpuAdapterInfo>,
) -> ActiveGpuAdapterInfo {
    let backend = map_backend(info.backend);
    let device_type = map_device_type(info.device_type);
    let is_software_fallback = is_software_wgpu_adapter_info(info);
    let mut guard = ACTIVE_GPU_ADAPTER.lock();
    let generation = guard.next_generation();
    let snapshot = ActiveGpuAdapterInfo {
        generation,
        adapter_name: info.name.clone(),
        backend: backend.display_name().to_owned(),
        device_type: device_type.display_name().to_owned(),
        vendor: info.vendor,
        device: info.device,
        driver_name: info.driver.clone(),
        driver_info: info.driver_info.clone(),
        is_software_fallback,
        enumerated_adapters,
    };
    guard.record(snapshot.clone());
    snapshot
}

#[derive(Clone)]
pub struct WgpuContext {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: Arc<wgpu::Device>,
    pub queue: Arc<wgpu::Queue>,
    backend: WgpuBackend,
    dual_source_blending: bool,
    color_texture_format: wgpu::TextureFormat,
    errors: Arc<DeviceErrorState>,
}

/// Errors reported by wgpu's device-wide callbacks.
///
/// A device has exactly one lost callback and one uncaptured-error callback, so this
/// state is installed once per device and shared by every renderer using it. Renderers
/// keep their own handle so they can keep observing a loss after the context that
/// produced it has been dropped for recovery.
#[derive(Default)]
pub struct DeviceErrorState {
    lost: AtomicBool,
    last_error: Mutex<(u64, Option<String>)>,
}

impl DeviceErrorState {
    fn install(device: &wgpu::Device) -> Arc<Self> {
        let errors = Arc::new(Self::default());
        device.set_device_lost_callback({
            let errors = Arc::clone(&errors);
            move |reason, message| {
                log::error!("wgpu device lost: reason={reason:?}, message={message}");
                if reason != wgpu::DeviceLostReason::Destroyed {
                    errors.lost.store(true, Ordering::Relaxed);
                }
            }
        });
        device.on_uncaptured_error(Arc::new({
            let errors = Arc::clone(&errors);
            move |error| errors.record(error.to_string())
        }));
        errors
    }

    /// Returns true if the GPU device was lost (e.g., due to driver crash, suspend/resume).
    pub fn device_lost(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }

    fn record(&self, error: String) {
        let mut last_error = self.last_error.lock();
        last_error.0 = last_error.0.wrapping_add(1);
        last_error.1 = Some(error);
    }

    /// Returns the latest error once per observer, without consuming shared state.
    /// Start each observer at zero, including after switching devices, so errors
    /// raised during construction are observed. Multiple errors between observations
    /// coalesce into the latest error; this is not an error queue.
    pub fn observe_error(&self, generation: &mut u64) -> Option<String> {
        let last_error = self.last_error.lock();
        if *generation == last_error.0 {
            return None;
        }
        *generation = last_error.0;
        last_error.1.clone()
    }

    /// The generation an observer should start from to see only errors raised after
    /// this call, for a renderer joining a device other renderers already used.
    pub fn current_generation(&self) -> u64 {
        self.last_error.lock().0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WgpuBackend {
    BrowserWebGpu,
    Gl,
    Native(wgpu::Backend),
}

#[cfg(target_family = "wasm")]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WebBackendPreference {
    #[default]
    Auto,
    WebGpu,
    WebGl,
}

#[cfg(target_family = "wasm")]
pub struct PreparedWebGraphics {
    pub context: WgpuContext,
    pub surface: wgpu::Surface<'static>,
}

/// wgpu-core refuses to create a surface when neither the instance nor the surface
/// target carries a display handle, and `SurfaceTarget::Canvas` always passes `None`.
/// The WebGL2 backend never reads the handle (WebGPU bypasses wgpu-core entirely), so
/// a unit web display handle on the instance satisfies the check.
#[cfg(target_family = "wasm")]
#[derive(Debug)]
struct WebDisplaySource;

#[cfg(target_family = "wasm")]
impl raw_window_handle::HasDisplayHandle for WebDisplaySource {
    fn display_handle(
        &self,
    ) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        Ok(raw_window_handle::DisplayHandle::web())
    }
}

#[derive(Clone, Copy)]
pub struct CompositorGpuHint {
    pub vendor_id: u32,
    pub device_id: u32,
}

impl WgpuContext {
    #[cfg(not(target_family = "wasm"))]
    pub fn new(
        instance: wgpu::Instance,
        surface: &wgpu::Surface<'_>,
        config: &WgpuSurfaceConfig,
        compositor_gpu: Option<CompositorGpuHint>,
    ) -> anyhow::Result<Self> {
        Self::new_with_options(instance, surface, config, compositor_gpu, false)
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn new_rejecting_software(
        instance: wgpu::Instance,
        surface: &wgpu::Surface<'_>,
        config: &WgpuSurfaceConfig,
        compositor_gpu: Option<CompositorGpuHint>,
    ) -> anyhow::Result<Self> {
        Self::new_with_options(instance, surface, config, compositor_gpu, true)
    }

    // RATRIX PATCH (P02 D-2, v0.5.0 M1): crate-visible so `WgpuRenderer` can pick
    // `reject_software` per backend attempt and accumulate enumerated adapters across attempts.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn new_with_options(
        instance: wgpu::Instance,
        surface: &wgpu::Surface<'_>,
        config: &WgpuSurfaceConfig,
        compositor_gpu: Option<CompositorGpuHint>,
        reject_software: bool,
    ) -> anyhow::Result<Self> {
        let mut enumerated = Vec::new();
        Self::new_with_options_and_log(
            instance,
            surface,
            config,
            compositor_gpu,
            reject_software,
            &mut enumerated,
        )
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn new_with_options_and_log(
        instance: wgpu::Instance,
        surface: &wgpu::Surface<'_>,
        config: &WgpuSurfaceConfig,
        compositor_gpu: Option<CompositorGpuHint>,
        reject_software: bool,
        enumerated_out: &mut Vec<EnumeratedGpuAdapterInfo>,
    ) -> anyhow::Result<Self> {
        let device_id_filter = Self::device_id_filter();

        // Select an adapter by actually testing surface configuration with the real device.
        // This is the only reliable way to determine compatibility on hybrid GPU systems.
        let (adapter, device, queue, dual_source_blending, color_texture_format) =
            gpui::block_on(Self::select_adapter_and_device(
                &instance,
                device_id_filter,
                surface,
                config,
                compositor_gpu.as_ref(),
                reject_software,
                enumerated_out,
            ))?;

        Ok(Self::from_native_adapter_and_device(
            instance,
            adapter,
            device,
            queue,
            dual_source_blending,
            color_texture_format,
            Some(std::mem::take(enumerated_out)),
        ))
    }

    #[cfg(all(
        not(target_family = "wasm"),
        any(test, feature = "bench-support", feature = "test-support")
    ))]
    pub(crate) fn new_headless() -> anyhow::Result<(Self, wgpu::TextureFormat)> {
        // Creating a device takes tens of milliseconds, and benchmarks create a headless
        // renderer for every window they open, so the process shares one device until it
        // is lost. A static rather than a thread-local: the cached device is never dropped,
        // because wgpu's queue reads its own thread-locals on drop and would panic if
        // dropped while a thread's thread-locals are being destroyed.
        static HEADLESS: Mutex<Option<(WgpuContext, wgpu::TextureFormat)>> = Mutex::new(None);
        let mut headless = HEADLESS.lock();
        if let Some((context, format)) = headless.as_ref()
            && !context.device_lost()
        {
            return Ok((context.clone(), *format));
        }
        let created = Self::create_headless()?;
        *headless = Some(created.clone());
        Ok(created)
    }

    #[cfg(all(
        not(target_family = "wasm"),
        any(test, feature = "bench-support", feature = "test-support")
    ))]
    fn create_headless() -> anyhow::Result<(Self, wgpu::TextureFormat)> {
        let instance = Self::instance(None);
        let device_id_filter = Self::device_id_filter();
        let (adapter, device, queue, dual_source_blending, color_texture_format, target_format) =
            gpui::block_on(async {
                let mut adapters = instance.enumerate_adapters(wgpu::Backends::all()).await;
                Self::sort_adapters(&mut adapters, device_id_filter, None);

                for adapter in adapters {
                    let adapter_info = adapter.get_info();
                    let Some(target_format) = Self::headless_target_format(&adapter) else {
                        log::warn!(
                            "Adapter {:?} has no supported headless render target format",
                            adapter_info.name
                        );
                        continue;
                    };

                    match Self::create_device(&adapter).await {
                        Ok((device, queue, dual_source_blending, color_texture_format)) => {
                            #[cfg(feature = "bench-support")]
                            if adapter_info.device_type == wgpu::DeviceType::Cpu {
                                log::error!(
                                    "Headless renderer selected software adapter {:?}; \
                                     benchmark results measure CPU software rendering, not hardware GPU rendering",
                                    adapter_info.name
                                );
                            }
                            return Ok((
                                adapter,
                                device,
                                queue,
                                dual_source_blending,
                                color_texture_format,
                                target_format,
                            ));
                        }
                        Err(error) => {
                            log::warn!(
                                "Failed to create a headless device for adapter {:?}: {error:#}",
                                adapter_info.name
                            );
                        }
                    }
                }

                anyhow::bail!("No usable headless GPU adapter found")
            })?;

        Ok((
            Self::from_native_adapter_and_device(
                instance,
                adapter,
                device,
                queue,
                dual_source_blending,
                color_texture_format,
                None,
            ),
            target_format,
        ))
    }

    #[cfg(all(
        not(target_family = "wasm"),
        any(test, feature = "bench-support", feature = "test-support")
    ))]
    /// Both candidates are 8-bit RGBA-ordered or BGRA-ordered formats: headless readback
    /// copies rows as 4 bytes per pixel and only swizzles, so no other formats may be added
    /// here without updating it.
    fn headless_target_format(adapter: &wgpu::Adapter) -> Option<wgpu::TextureFormat> {
        let required_usages =
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC;
        [
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureFormat::Bgra8Unorm,
        ]
        .into_iter()
        .find(|format| {
            adapter
                .get_texture_format_features(*format)
                .allowed_usages
                .contains(required_usages)
        })
    }

    #[cfg(not(target_family = "wasm"))]
    fn from_native_adapter_and_device(
        instance: wgpu::Instance,
        adapter: wgpu::Adapter,
        device: wgpu::Device,
        queue: wgpu::Queue,
        dual_source_blending: bool,
        color_texture_format: TextureFormat,
        enumerated_adapters: Option<Vec<EnumeratedGpuAdapterInfo>>,
    ) -> Self {
        let errors = DeviceErrorState::install(&device);
        let info = adapter.get_info();
        let is_software = is_software_wgpu_adapter_info(&info);

        log::info!(
            "Selected GPU adapter: name={:?}, type={:?}, backend={:?}, vendor={:#06x}, device={:#06x}, driver={:?}, driver_info={:?}, software_fallback={}",
            info.name,
            info.device_type,
            info.backend,
            info.vendor,
            info.device,
            info.driver,
            info.driver_info,
            is_software,
        );
        if is_software {
            log::warn!(
                "GPUI is running on a CPU software renderer fallback: name={:?}, backend={:?}, driver={:?}",
                info.name,
                info.backend,
                info.driver,
            );
        }
        if let Some(enumerated) = enumerated_adapters {
            record_active_gpu_adapter_snapshot(&info, enumerated);
        }
        let backend = WgpuBackend::Native(info.backend);

        Self {
            instance,
            adapter,
            device: Arc::new(device),
            queue: Arc::new(queue),
            backend,
            dual_source_blending,
            color_texture_format,
            errors,
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn device_id_filter() -> Option<u32> {
        match std::env::var("GPUI_DEVICE_ID") {
            Ok(value) => parse_pci_id(&value)
                .context("Failed to parse device ID from `GPUI_DEVICE_ID` environment variable")
                .log_err(),
            Err(std::env::VarError::NotPresent) => None,
            error => {
                error
                    .context("Failed to read value of `GPUI_DEVICE_ID` environment variable")
                    .log_err();
                None
            }
        }
    }

    pub fn supports_transient_attachments(&self) -> bool {
        #[cfg(target_family = "wasm")]
        if self.backend == WgpuBackend::BrowserWebGpu {
            // wgpu passes usage bits straight to the browser without knowing
            // whether it recognizes this one.
            return js_sys::Reflect::get(&js_sys::global(), &"GPUTextureUsage".into())
                .and_then(|usage| js_sys::Reflect::has(&usage, &"TRANSIENT_ATTACHMENT".into()))
                .unwrap_or(false);
        }
        true
    }

    #[cfg(target_family = "wasm")]
    pub async fn new_web(
        canvas: &web_sys::HtmlCanvasElement,
        preference: WebBackendPreference,
    ) -> anyhow::Result<PreparedWebGraphics> {
        Self::new_web_with_backend(canvas, preference).await
    }

    #[cfg(target_family = "wasm")]
    #[allow(clippy::arc_with_non_send_sync)]
    async fn new_web_with_backend(
        canvas: &web_sys::HtmlCanvasElement,
        preference: WebBackendPreference,
    ) -> anyhow::Result<PreparedWebGraphics> {
        let backends = match preference {
            WebBackendPreference::Auto => wgpu::Backends::BROWSER_WEBGPU | wgpu::Backends::GL,
            WebBackendPreference::WebGpu => wgpu::Backends::BROWSER_WEBGPU,
            WebBackendPreference::WebGl => wgpu::Backends::GL,
        };
        let descriptor = wgpu::InstanceDescriptor {
            backends,
            flags: wgpu::InstanceFlags::default(),
            backend_options: wgpu::BackendOptions::default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            display: Some(Box::new(WebDisplaySource)),
        };
        let instance = if preference == WebBackendPreference::Auto {
            wgpu::util::new_instance_with_webgpu_detection(descriptor).await
        } else {
            wgpu::Instance::new(descriptor)
        };
        let surface = instance
            .create_surface(wgpu::SurfaceTarget::Canvas(canvas.clone()))
            .map_err(|error| {
                anyhow::anyhow!("Failed to create browser graphics surface: {error}")
            })?;

        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
                apply_limit_buckets: false,
            })
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "Failed to request a {preference:?} adapter compatible with the canvas: {error}"
                )
            })?;
        let adapter_info = adapter.get_info();
        let backend = match adapter_info.backend {
            wgpu::Backend::BrowserWebGpu => WgpuBackend::BrowserWebGpu,
            wgpu::Backend::Gl => WgpuBackend::Gl,
            backend => {
                anyhow::bail!(
                    "Browser graphics initialization selected unexpected backend {backend:?}"
                )
            }
        };

        let (device, queue, dual_source_blending, color_texture_format) =
            Self::create_device(&adapter).await?;
        let errors = DeviceErrorState::install(&device);
        log::info!(
            "Browser graphics initialized: requested={preference:?}, selected={backend:?}, \
             adapter={:?}, limits={:?}, dual_source_blending={dual_source_blending}",
            adapter_info.name,
            device.limits(),
        );

        let context = Self {
            instance,
            adapter,
            device: Arc::new(device),
            queue: Arc::new(queue),
            backend,
            dual_source_blending,
            color_texture_format,
            errors,
        };
        Ok(PreparedWebGraphics { context, surface })
    }

    async fn create_device(
        adapter: &wgpu::Adapter,
    ) -> anyhow::Result<(wgpu::Device, wgpu::Queue, bool, TextureFormat)> {
        let dual_source_blending = adapter
            .features()
            .contains(wgpu::Features::DUAL_SOURCE_BLENDING);

        let mut required_features = wgpu::Features::empty();
        // Lets benchmarks measure frames on the GPU when the adapter supports it.
        #[cfg(feature = "bench-support")]
        {
            required_features |= adapter.features()
                & (wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::PIPELINE_STATISTICS_QUERY);
        }
        if dual_source_blending {
            required_features |= wgpu::Features::DUAL_SOURCE_BLENDING;
        } else {
            log::warn!(
                "Dual-source blending not available on this GPU. \
                Subpixel text antialiasing will be disabled."
            );
        }

        let color_atlas_texture_format = Self::select_color_texture_format(adapter)?;
        let base_limits = if Self::requires_texture_instance_data(adapter) {
            wgpu::Limits::downlevel_webgl2_defaults()
        } else {
            wgpu::Limits::downlevel_defaults()
        };
        let required_limits = base_limits
            .using_resolution(adapter.limits())
            .using_alignment(adapter.limits());

        // RATRIX PATCH (v0.4.14): cap gpu-allocator suballocated device/host blocks to 4 MiB on
        // native backends so large video textures (> 4 MiB, e.g. 720p/1080p/1440p) and their
        // write_texture staging buffers receive personal VkDeviceMemory blocks that return to the
        // OS immediately on drop instead of ratcheting retained general blocks 8->16 MB (+8 MB)
        // and transient host staging blocks 4->8 MB (+4 MB).
        #[cfg(not(target_family = "wasm"))]
        let memory_hints = {
            const FOUR_MIB: u64 = 4 * 1024 * 1024;
            wgpu::MemoryHints::Manual {
                suballocated_device_memory_block_size: FOUR_MIB..FOUR_MIB,
            }
        };
        #[cfg(target_family = "wasm")]
        let memory_hints = wgpu::MemoryHints::MemoryUsage;

        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("gpui_device"),
                required_features,
                required_limits,
                memory_hints,
                trace: wgpu::Trace::Off,
                experimental_features: wgpu::ExperimentalFeatures::disabled(),
                default_queue: wgpu::QueueDescriptor::default(),
            })
            .await
            .map_err(|e| anyhow::anyhow!("Failed to create wgpu device: {e}"))?;

        Ok((
            device,
            queue,
            dual_source_blending,
            color_atlas_texture_format,
        ))
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn instance(display: Option<Box<dyn wgpu::wgt::WgpuHasDisplayHandle>>) -> wgpu::Instance {
        wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN | wgpu::Backends::GL,
            flags: wgpu::InstanceFlags::default(),
            backend_options: wgpu::BackendOptions::default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            display,
        })
    }

    /// RATRIX PATCH (P02 D-2, v0.5.0 M1): `instance` with an explicit backend set.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn instance_with_backends(
        backends: crate::backend_policy::BackendSet,
        display: Option<Box<dyn wgpu::wgt::WgpuHasDisplayHandle>>,
    ) -> wgpu::Instance {
        let backends = match backends {
            crate::backend_policy::BackendSet::Vulkan => wgpu::Backends::VULKAN,
            crate::backend_policy::BackendSet::Gl => wgpu::Backends::GL,
            crate::backend_policy::BackendSet::Dx12AndGl => {
                wgpu::Backends::DX12 | wgpu::Backends::GL
            }
            crate::backend_policy::BackendSet::VulkanDx12AndGl => {
                wgpu::Backends::VULKAN | wgpu::Backends::DX12 | wgpu::Backends::GL
            }
        };
        wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            flags: wgpu::InstanceFlags::default(),
            backend_options: wgpu::BackendOptions::default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            display,
        })
    }

    pub fn check_compatible_with_surface(&self, surface: &wgpu::Surface<'_>) -> anyhow::Result<()> {
        let caps = surface.get_capabilities(&self.adapter);
        if caps.formats.is_empty() {
            let info = self.adapter.get_info();
            anyhow::bail!(
                "Adapter {:?} (backend={:?}, device={:#06x}) is not compatible with the \
                 display surface for this window.",
                info.name,
                info.backend,
                info.device,
            );
        }
        Ok(())
    }

    /// Select an adapter and create a device, testing that the surface can actually be configured.
    /// This is the only reliable way to determine compatibility on hybrid GPU systems, where
    /// adapters may report surface compatibility via get_capabilities() but fail when actually
    /// configuring (e.g., NVIDIA reporting Vulkan Wayland support but failing because the
    /// Wayland compositor runs on the Intel GPU).
    #[cfg(not(target_family = "wasm"))]
    async fn select_adapter_and_device(
        instance: &wgpu::Instance,
        device_id_filter: Option<u32>,
        surface: &wgpu::Surface<'_>,
        config: &WgpuSurfaceConfig,
        compositor_gpu: Option<&CompositorGpuHint>,
        reject_software: bool,
        enumerated_out: &mut Vec<EnumeratedGpuAdapterInfo>,
    ) -> anyhow::Result<(
        wgpu::Adapter,
        wgpu::Device,
        wgpu::Queue,
        bool,
        TextureFormat,
    )> {
        let mut adapters: Vec<_> = instance.enumerate_adapters(wgpu::Backends::all()).await;

        if adapters.is_empty() {
            anyhow::bail!("No GPU adapters found");
        }

        if let Some(device_id) = device_id_filter {
            log::info!("GPUI_DEVICE_ID filter: {:#06x}", device_id);
        }

        Self::sort_adapters(&mut adapters, device_id_filter, compositor_gpu);

        // Log all available adapters (in sorted order) with full driver metadata.
        log::info!(
            "Found {} GPU adapter(s) (reject_software={}):",
            adapters.len(),
            reject_software
        );
        for adapter in &adapters {
            let info = adapter.get_info();
            let is_software = is_software_wgpu_adapter_info(&info);
            log::info!(
                "  - {} (vendor={:#06x}, device={:#06x}, backend={:?}, type={:?}, driver={:?}, driver_info={:?}, software={})",
                info.name,
                info.vendor,
                info.device,
                info.backend,
                info.device_type,
                info.driver,
                info.driver_info,
                is_software,
            );
            let entry = EnumeratedGpuAdapterInfo {
                adapter_name: info.name,
                backend: map_backend(info.backend).display_name().to_owned(),
                device_type: map_device_type(info.device_type).display_name().to_owned(),
                vendor: info.vendor,
                device: info.device,
                driver_name: info.driver,
                driver_info: info.driver_info,
                is_software,
            };
            if !enumerated_out.contains(&entry) {
                enumerated_out.push(entry);
            }
        }

        // Test each adapter by creating a device and configuring the surface
        for adapter in adapters {
            let info = adapter.get_info();
            let is_software = is_software_wgpu_adapter_info(&info);

            if reject_software && is_software {
                log::info!(
                    "Skipping software renderer: {} (type={:?}, backend={:?}, driver={:?})",
                    info.name,
                    info.device_type,
                    info.backend,
                    info.driver,
                );
                continue;
            }

            log::info!(
                "Testing adapter: {} (type={:?}, backend={:?})...",
                info.name,
                info.device_type,
                info.backend
            );

            match Self::try_adapter_with_surface(&adapter, surface, config).await {
                Ok((device, queue, dual_source_blending, color_atlas_texture_format)) => {
                    log::info!(
                        "Selected GPU (passed configuration test): {} (type={:?}, backend={:?}, driver={:?}, driver_info={:?}, software={})",
                        info.name,
                        info.device_type,
                        info.backend,
                        info.driver,
                        info.driver_info,
                        is_software,
                    );
                    return Ok((
                        adapter,
                        device,
                        queue,
                        dual_source_blending,
                        color_atlas_texture_format,
                    ));
                }
                Err(e) => {
                    log::info!(
                        "  Adapter {} ({:?}) failed: {}, trying next...",
                        info.name,
                        info.backend,
                        e
                    );
                }
            }
        }

        anyhow::bail!("No GPU adapter found that can configure the display surface")
    }

    /// RATRIX PATCH (v0.5.0 M1): delegates adapter ranking to `backend_policy::adapter_sort_key`
    /// so hardware Vulkan strictly beats hardware GL/DX12, which strictly beats software fallback,
    /// while preserving `GPUI_DEVICE_ID` and hybrid-laptop `compositor_gpu` priority.
    #[cfg(not(target_family = "wasm"))]
    fn sort_adapters(
        adapters: &mut [wgpu::Adapter],
        device_id_filter: Option<u32>,
        compositor_gpu: Option<&CompositorGpuHint>,
    ) {
        let compositor_hint = compositor_gpu.map(|hint| (hint.vendor_id, hint.device_id));
        adapters.sort_by_key(|adapter| {
            let info = adapter.get_info();
            let candidate = crate::backend_policy::AdapterCandidate {
                vendor: info.vendor,
                device: info.device,
                device_type: map_device_type(info.device_type),
                backend: map_backend(info.backend),
                name: &info.name,
                driver: &info.driver,
                driver_info: &info.driver_info,
            };
            crate::backend_policy::adapter_sort_key(&candidate, device_id_filter, compositor_hint)
        });
    }

    /// Try to use an adapter with a surface by creating a device and testing configuration.
    /// Returns the device and queue if successful, allowing them to be reused.
    #[cfg(not(target_family = "wasm"))]
    async fn try_adapter_with_surface(
        adapter: &wgpu::Adapter,
        surface: &wgpu::Surface<'_>,
        config: &WgpuSurfaceConfig,
    ) -> anyhow::Result<(wgpu::Device, wgpu::Queue, bool, TextureFormat)> {
        let caps = surface.get_capabilities(adapter);
        if caps.formats.is_empty() {
            anyhow::bail!("no compatible surface formats");
        }
        if caps.alpha_modes.is_empty() {
            anyhow::bail!("no compatible alpha modes");
        }

        let (device, queue, dual_source_blending, color_atlas_texture_format) =
            Self::create_device(adapter).await?;
        // Test with the configuration the renderer will use, so that it doesn't need to
        // configure the surface a second time.
        let (surface_config, _, _) =
            WgpuRenderer::surface_configuration(surface, adapter, &device, config)?;
        let error_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let out_of_memory_scope = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);

        surface.configure(&device, &surface_config);

        let out_of_memory_error = out_of_memory_scope.pop().await;
        let error = error_scope.pop().await.or(out_of_memory_error);
        if let Some(e) = error {
            anyhow::bail!("surface configuration failed: {e}");
        }

        Ok((
            device,
            queue,
            dual_source_blending,
            color_atlas_texture_format,
        ))
    }

    fn select_color_texture_format(adapter: &wgpu::Adapter) -> anyhow::Result<wgpu::TextureFormat> {
        let required_usages = wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST;
        let bgra_features = adapter.get_texture_format_features(wgpu::TextureFormat::Bgra8Unorm);
        let rgba_features = adapter.get_texture_format_features(wgpu::TextureFormat::Rgba8Unorm);
        #[cfg(target_family = "wasm")]
        if adapter.get_info().backend == wgpu::Backend::Gl
            && rgba_features.allowed_usages.contains(required_usages)
        {
            return Ok(wgpu::TextureFormat::Rgba8Unorm);
        }
        if bgra_features.allowed_usages.contains(required_usages) {
            return Ok(wgpu::TextureFormat::Bgra8Unorm);
        }
        if rgba_features.allowed_usages.contains(required_usages) {
            let info = adapter.get_info();
            log::warn!(
                "Adapter {} ({:?}) does not support Bgra8Unorm atlas textures with usages {:?}; \
                 falling back to Rgba8Unorm atlas textures.",
                info.name,
                info.backend,
                required_usages,
            );
            return Ok(wgpu::TextureFormat::Rgba8Unorm);
        }

        let info = adapter.get_info();
        Err(anyhow::anyhow!(
            "Adapter {} ({:?}, device={:#06x}) does not support a usable color atlas texture \
             format with usages {:?}. Bgra8Unorm allowed usages: {:?}; \
             Rgba8Unorm allowed usages: {:?}.",
            info.name,
            info.backend,
            info.device,
            required_usages,
            bgra_features.allowed_usages,
            rgba_features.allowed_usages,
        ))
    }
    pub fn backend(&self) -> WgpuBackend {
        self.backend
    }

    pub fn uses_texture_instance_data(&self) -> bool {
        Self::requires_texture_instance_data(&self.adapter)
    }

    fn requires_texture_instance_data(adapter: &wgpu::Adapter) -> bool {
        if adapter.get_info().backend != wgpu::Backend::Gl {
            return false;
        }
        !adapter
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::VERTEX_STORAGE | wgpu::DownlevelFlags::FRAGMENT_STORAGE)
    }

    pub fn supports_dual_source_blending(&self) -> bool {
        self.dual_source_blending
    }

    pub fn color_texture_format(&self) -> wgpu::TextureFormat {
        self.color_texture_format
    }

    /// Returns true if the GPU device was lost (e.g., due to driver crash, suspend/resume).
    /// When this returns true, the context should be recreated.
    pub fn device_lost(&self) -> bool {
        self.errors.device_lost()
    }

    /// The device-wide error state, shared with renderers on this device.
    pub fn errors(&self) -> &Arc<DeviceErrorState> {
        &self.errors
    }
}

#[cfg(not(target_family = "wasm"))]
fn parse_pci_id(id: &str) -> anyhow::Result<u32> {
    let mut id = id.trim();

    if id.starts_with("0x") || id.starts_with("0X") {
        id = &id[2..];
    }
    let is_hex_string = id.chars().all(|c| c.is_ascii_hexdigit());
    let is_4_chars = id.len() == 4;
    anyhow::ensure!(
        is_4_chars && is_hex_string,
        "Expected a 4 digit PCI ID in hexadecimal format"
    );

    u32::from_str_radix(id, 16).context("parsing PCI ID as hex")
}

#[cfg(test)]
mod tests {
    use super::{DeviceErrorState, parse_pci_id};

    #[test]
    fn device_errors_are_observed_independently() {
        let errors = DeviceErrorState::default();
        let mut first = 0;
        let mut second = 0;
        assert_eq!(errors.observe_error(&mut first), None);
        errors.record("first".into());
        assert_eq!(errors.observe_error(&mut first).as_deref(), Some("first"));
        assert_eq!(errors.observe_error(&mut first), None);
        assert_eq!(errors.observe_error(&mut second).as_deref(), Some("first"));
        assert_eq!(errors.observe_error(&mut second), None);

        errors.record("second".into());
        assert_eq!(errors.observe_error(&mut second).as_deref(), Some("second"));
        assert_eq!(errors.observe_error(&mut first).as_deref(), Some("second"));
        assert_eq!(errors.observe_error(&mut first), None);
        assert_eq!(errors.observe_error(&mut second), None);
    }

    #[test]
    fn device_errors_coalesce_and_new_observers_see_latest() {
        let errors = DeviceErrorState::default();
        errors.record("older".into());
        errors.record("latest".into());
        let mut generation = 0;
        assert_eq!(
            errors.observe_error(&mut generation).as_deref(),
            Some("latest")
        );
        assert_eq!(errors.observe_error(&mut generation), None);

        let replacement = DeviceErrorState::default();
        replacement.record("replacement".into());
        generation = 0;
        assert_eq!(
            replacement.observe_error(&mut generation).as_deref(),
            Some("replacement")
        );
        assert_eq!(replacement.observe_error(&mut generation), None);
    }

    #[test]
    fn test_parse_device_id() {
        assert!(parse_pci_id("0xABCD").is_ok());
        assert!(parse_pci_id("ABCD").is_ok());
        assert!(parse_pci_id("abcd").is_ok());
        assert!(parse_pci_id("1234").is_ok());
        assert!(parse_pci_id("123").is_err());
        assert_eq!(
            parse_pci_id(&format!("{:x}", 0x1234)).unwrap(),
            parse_pci_id(&format!("{:X}", 0x1234)).unwrap(),
        );

        assert_eq!(
            parse_pci_id(&format!("{:#x}", 0x1234)).unwrap(),
            parse_pci_id(&format!("{:#X}", 0x1234)).unwrap(),
        );
    }
}
