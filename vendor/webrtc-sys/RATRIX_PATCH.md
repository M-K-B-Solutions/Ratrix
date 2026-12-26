# RATRIX PATCH: webrtc-sys — lazy CUDA/NVENC/NVDEC (Linux)

Vendored for Ratrix P08 Step D. Wired in the workspace `Cargo.toml` via `[patch.crates-io]`.

| | |
|---|---|
| Upstream crate | `webrtc-sys` `0.4.0` from crates.io |
| crates.io checksum | `18083241b90ba273fb00d16629897f0dffb5614b5cc7e0a2f9efe4e628d4799b` |
| License | `Apache-2.0`, unchanged (`NOTICE.md`). Modified files carry `RATRIX PATCH` notices. |

Everything else is byte-identical to the published crate.

## Why

Upstream runs the full hardware codec probe whenever a factory is constructed or `IsSupported()`
is queried:

- `NvidiaVideoDecoderFactory::IsSupported()` calls `CudaContext::IsAvailable()` (`cuInit(0)`) and
  the constructor calls `CudaContext::GetInstance()->Initialize()` (`cuInit` + `cuCtxCreate`).
- `NvidiaVideoEncoderFactory::IsSupported()` / `IsAv1Supported()` / the constructor call
  `CachedNvencProbe()`, which calls `cuInit(0)`, `cuCtxCreate()`, and opens/destroys an NVENC
  session just to discover whether NVENC and AV1 exist.
- `VideoEncoderFactory::InternalFactory` calls `AddNvencFactory` → `IsSupported()` while building
  the `PeerConnectionFactory`, so even a voice-only call (no video tracks) loads `libcuda`,
  creates a CUDA context (+64 MiB VRAM, +67.5 MiB `VmRSS` driver-shmem gap) and leaves the
  persistent `cuda*` thread behind.
- Hardware factories returned a `nullptr` encoder/decoder without trying the next factory, so a
  compute-only/restricted GPU that passed the capability probe but failed at `Create()` time broke
  encoding/decoding instead of falling back to software.

## Files modified

- `src/nvidia/nvidia_decoder_factory.cpp`
  - Added `HasNvidiaCudaRuntime()`, backed by the non-loading filesystem probe
    `HasSharedLibraryFile(soname)`: checks `access("/dev/nvidiactl", F_OK) == 0` and
    `access(dir + "/" + soname, R_OK) == 0` across `LD_LIBRARY_PATH` (if set) and standard
    Linux library dirs (`/usr/lib`, `/usr/lib64`, `/usr/lib/x86_64-linux-gnu`,
    `/usr/lib/aarch64-linux-gnu`, `/lib/x86_64-linux-gnu`, `/usr/local/lib`,
    `/run/opengl-driver/lib`). It never `dlopen`s `libcuda.so.1` (whose ELF constructor +
    `NODELETE` would permanently map ~41 MiB of NVIDIA libs, spawn the `cuda*` thread and
    hold device FDs even without `cuInit`). `IsNvdecRuntimeAvailable()` uses the same probe
    for `libnvcuvid.so.1`. `Create()` still does the real `dlopen` + `cuInit` lazily on the
    first video frame and falls back to software on failure.
  - `IsSupported()` now checks `!IsNvdecDisabledByEnv() && HasNvidiaCudaRuntime() &&
    IsNvdecRuntimeAvailable()`, and logs via `RTC_LOG(LS_INFO)` instead of `std::cout`.
  - Constructor leaves `cu_context_ = nullptr` and populates `supported_formats_` statically with
    the Maxwell+/CUDA 11+ list (`ConstrainedBaseline`, `Baseline`, `High`, `Main` at `kLevel5_1`
    with `packetization-mode=1`, plus `H265` and `HEVC`, tagged `implementation_name=NvCodec`).
  - `Create()` keeps the lazy `if (!cu_context_) { ctx->Initialize(); }` path, so CUDA is only
    initialized when an H.264/H.265 video track actually starts decoding.
- `src/nvidia/nvidia_encoder_factory.h` and `src/nvidia/nvidia_encoder_factory.cpp`
  - Added `IsRuntimeAvailable()`: non-loading filesystem probe (`/dev/nvidiactl` plus
    readable `libcuda.so.1` and `libnvidia-encode.so.1` via `HasSharedLibraryFile`, no
    `dlopen`, no `cuInit`).
  - Added `IsProbeCompleted()` and an atomic `g_nvenc_probe_completed` set once
    `CachedNvencProbe()` runs; `IsSupported()`/`IsAv1Supported()` remain backed by that cached
    hardware + AV1 probe (used by explicit `video_encoder_backend_list()`).
  - Constructor advertises `H264` (`42e01f`, `level-asymmetry-allowed=1`,
    `packetization-mode=1`), `H265`, `HEVC` without calling `IsAv1Supported()`.
  - `GetSupportedFormats()`/`GetImplementations()` use `EffectiveSupportedFormats()`: once the
    probe has completed, return empty when NVENC is unsupported and append `AV1Profile0` +
    `kL1T1` only when AV1 is supported.
  - `Create()` returns `nullptr` early when `!IsSupported()`, and checks `AV1` against
    `IsAv1Supported()`, before initializing `cu_context_`.
- `src/video_encoder_factory.cpp`
  - `AddNvencFactory()` gates on `IsRuntimeAvailable()` (and skips when a completed probe already
    proved NVENC unsupported) instead of `IsSupported()`, so `PeerConnectionFactory` construction
    never runs `ProbeNvencSupport()`. `video_encoder_backend_list()` still calls `IsSupported()`.
  - The automatic fallback loop in `InternalFactory::Create()` only returns when
    `backend_factory.factory->Create(...)` is non-null, falling through to software encoders.
- `src/nvidia/NvCodec/NvCodec/NvDecoder/NvDecoder.cpp`
  - `~NvDecoder()` now destroys the constructor-created CUDA stream with
    `cuStreamDestroy(m_cuvidStream)` (inside the existing `cuCtxPushCurrent`/`cuCtxPopCurrent`
    guard) and clears `m_cuvidStream`, fixing one leaked `CUstream` per decoder instance.
- `src/nvidia/h264_decoder_impl.cpp` and `src/nvidia/h265_decoder_impl.cpp`
  - `Release()` now calls `decoder_.reset()` after `buffer_pool_.Release()` (and clears
    `is_configured_decoder_`) so NVDEC decoder surfaces and the CUDA stream are freed
    immediately on track detach instead of waiting for destructor teardown.
- `src/video_decoder_factory.cpp`
  - Both decode loops in `VideoDecoderFactory::Create()` only return when
    `factory->Create(...)` is non-null, so a runtime NVDEC/CUDA init failure falls through cleanly
    to software decoding.

## v0.4.1 Slice 2A: per-instance `CudaContext` ownership + dynamic NVDEC surface sizing

### Per-instance `CudaContext` reference counting

- `src/nvidia/nvidia_encoder_factory.{h,cpp}` and `src/nvidia/nvidia_decoder_factory.{h,cpp}`
  - Removed the persistent `cu_context_` member and the factory destructor's `Shutdown()` call.
    Factories no longer pin a CUDA context for the lifetime of the `PeerConnectionFactory` /
    call; capability and format-support checks are unchanged (still non-loading probes / cached
    NVENC probe).
  - `Create()` constructs encoder/decoder instances without touching `CudaContext`.
- `src/nvidia/h264_encoder_impl.{h,cpp}`, `src/nvidia/h265_encoder_impl.{h,cpp}`,
  `src/nvidia/av1_encoder_impl.{h,cpp}`
  - Constructors no longer take a `CUcontext`; each instance holds
    `livekit_ffi::CudaContext* cuda_context_` + `CUcontext cu_context_` (both null until init).
  - `InitEncode()` calls `Release()` first, then acquires its own reference via
    `CudaContext::GetInstance()->Initialize()` and caches `GetContext()`. Every failure path after
    acquisition calls `Release()`, so a failed init never leaks a reference.
  - `Release()` (also called from `~Impl()`) destroys `encoder_` and `cu_scaled_array_` first,
    then logs `RTC_LOG(LS_INFO)` and calls `cuda_context_->Shutdown()`, nulling both pointers.
    This makes double-`Shutdown()` (explicit `Release()` followed by destructor) a no-op and lets a
    reused instance re-acquire a fresh reference on the next `InitEncode()`.
- `src/nvidia/h264_decoder_impl.{h,cpp}` and `src/nvidia/h265_decoder_impl.{h,cpp}`
  - Same ownership model: no-arg constructors, acquire in `Configure()` (after an initial
    `Release()`), release in `Release()` (also called from `~Impl()`) only after
    `buffer_pool_.Release()` and `decoder_.reset()` have destroyed all CUDA objects.
  - `Decode()` makes the held context current (`cuCtxSetCurrent`) instead of requiring it to
    already be current on the calling thread, and returns `UNINITIALIZED` when not configured.
- `src/nvidia/cuda_context.cpp`
  - Logs `RTC_LOG(LS_INFO)` when the refcount reaches 0 and `cuCtxDestroy()` is about to run, and
    keeps the existing log on successful destruction, so context teardown timing is visible in
    live logs.

### Dynamic `NvDecoder` surface pool sizing

- `src/nvidia/nvdec_surface_size.h` (new)
  - `ComputeNvdecMaxDimensions(settings, &w, &h)` derives the NVDEC max surface dimensions from
    `VideoDecoder::Settings::max_render_resolution()`, aligned up to a multiple of 16 and clamped
    to `[640, 4096] x [360, 4096]`. When the hint is unset it returns `0x0`, letting NVDEC size
    the surface pool to the incoming stream on the first sequence header instead of always
    allocating a 4096x4096 pool (~25 MB per surface).
- `src/nvidia/h264_decoder_impl.cpp` and `src/nvidia/h265_decoder_impl.cpp`
  - `Configure()` uses `ComputeNvdecMaxDimensions()` instead of the hardcoded `4096x4096`; the
    previous `max_render_resolution().Valid()` rejection was removed since `0x0` (auto) is now
    valid.

### Mid-stream upscale handling in `NvDecoder`

- `src/nvidia/NvCodec/NvCodec/NvDecoder/NvDecoder.cpp`
  - `HandleVideoSequence()`: when the decoder already exists and the incoming coded width/height
    exceeds `m_nMaxWidth` / `m_nMaxHeight` (where `ReconfigureDecoder()` would throw
    `NVDECException`), the old decoder and its output buffers are destroyed inside the CUDA
    context, `m_nMaxWidth` / `m_nMaxHeight` are grown to the aligned incoming size (capped at
    4096), and the function falls through to `cuvidCreateDecoder()` to recreate the decoder at
    the larger dimensions. Same-or-smaller changes still go through `ReconfigureDecoder()`.
  - `setReconfigParams()`: host output buffers allocated with `new uint8_t[]` are now freed with
    `delete[]` (previously `delete`, a mismatched deallocation).

## v0.4.6 Slice B: NVENC rate adaptation + NVDEC spin-loop/crash/PLI fixes (`rust-sdks#1428`)

### NVENC H.264 encoder

- `src/nvidia/h264_encoder_impl.{h,cpp}`
  - `nv_profile_guid_` (previously never assigned, so `profileGUID` got an indeterminate GUID) is
    set in the constructor from `profile_`: `ConstrainedBaseline`/`Baseline` ->
    `NV_ENC_H264_PROFILE_BASELINE_GUID`, `Main` -> `NV_ENC_H264_PROFILE_MAIN_GUID`,
    `ConstrainedHigh`/`High` -> `NV_ENC_H264_PROFILE_HIGH_GUID`, anything else (High 4:4:4
    Predictive) -> Baseline. The member also defaults to Baseline in the header.
  - `profile-level-id` is read with `parameters.find(...) != end()` instead of `.at()`, which threw
    `std::out_of_range` when the parameter was absent.
  - `Encode()` only indexes `(*frame_types)[0]` when `frame_types != nullptr && !empty()`.
  - CBR VBV is 2 frames (`averageBitRate * 2 / frameRate`, 64-bit math, `frameRate >= 1`,
    clamped to `uint32_t`) instead of 5, in `InitEncode()` and in every `SetRates()`
    reconfigure, so bursts are absorbed by QP instead of WebRTC's frame dropper collapsing FPS.
  - `rcParams.zeroReorderDelay = 1` and `rcParams.enableAQ = 1` (both `NV_ENC_RC_PARAMS`
    bitfields, valid with `NV_ENC_PARAMS_RC_CBR`; `frameIntervalP = 1`, so no B-frames).
  - `SetRates()` delegates to the new private `ApplyRates()`, which makes `cu_context_` current
    (`cuCtxSetCurrent`) before reconfiguring, falls back to `codec_.maxFramerate` (clamped
    `>= 1`) when `framerate_fps` is non-finite or `<= 0` instead of discarding the whole update,
    and returns `false` on a real reconfigure failure.
  - `InitEncode()` returns `WEBRTC_VIDEO_CODEC_ERROR` (after `Release()`) when the initial rate
    configuration fails, instead of succeeding with `sending == false` forever.
  - `GetEncoderInfo()`: `scaling_settings = ScalingSettings(24, 37)` (standard WebRTC H.264 QP
    thresholds; `encoded_image_.qp_` is parsed per frame), `requested_resolution_alignment = 2`,
    and `has_trusted_rate_controller = false` stated explicitly (NVENC can still overshoot on
    IDR/scene cuts; keep WebRTC's media-opt frame dropper until overshoot is measured).
  - An `NVENCException` from `EncodeFrame()` now drops only that frame
    (`WEBRTC_VIDEO_CODEC_ERROR` instead of `ENCODER_FAILURE`) and forces an IDR on the next frame.
- `src/nvidia/NvCodec/NvCodec/NvEncoder/NvEncoder.{h,cpp}`
  - `SetRates(frameRate, averageBitrate, vbvBufferFrames = 5)`: VBV depth is a parameter
    (clamped `>= 1`); H.264 passes 2, H.265/AV1 keep the previous 5 by default.
  - New protected `UnmapResources(bfrIdx)` (best effort, never throws). `EncodeFrame()` calls it
    when `nvEncEncodePicture()` fails, and for the frame at `m_iGot` (then skips it) when
    `GetEncodedPacket()` throws, before rethrowing. Previously the input stayed mapped and every
    later `MapResources()` on that slot failed, wedging the session.

### NVDEC H.264 / H.265 decoders

- `src/nvidia/NvCodec/NvCodec/NvDecoder/NvDecoder.{h,cpp}`
  - New `HasDecodeError()` (`m_bDecodeError`, reset by every `Decode()`), set when
    `cuvidDecodePicture()` does not return `CUDA_SUCCESS` (result was ignored) or when
    `cuvidGetDecodeStatus()` reports `cuvidDecodeStatus_Error` / `cuvidDecodeStatus_Error_Concealed`.
    A failed picture skips the zero-latency display path; the flag is set instead of throwing so
    `cuCtxPopCurrent()` still runs.
- `src/nvidia/h264_decoder_impl.{h,cpp}` and `src/nvidia/h265_decoder_impl.{h,cpp}`
  - The `do { Decode(...) } while (frames == 0)` loop is gone: one `NvDecoder::Decode()` per
    access unit. The loop re-fed the same packet forever when NVDEC could not output a picture
    (delta frame before the first IDR, lost reference), hanging the decode thread.
  - `NvDecoder::Decode()` is wrapped in `try { } catch (const NVDECException&)`, which logs and
    returns `WEBRTC_VIDEO_CODEC_ERROR` instead of letting the exception reach WebRTC's decode
    thread (`std::terminate()`).
  - `WEBRTC_VIDEO_CODEC_ERROR` (WebRTC then requests a key frame / PLI) is returned for
    `HasDecodeError()` and for `missing_frames && !IsKey()`. (It was also returned for every access
    unit that produced no picture; corrected in Slice B2 below.) `missing_frames` is the deprecated `Decode()` parameter in this
    libwebrtc (`EncodedImage` has no such field; the two-argument `Decode()` forwards `false`).
  - Failure logging is rate-limited (first failure of a run, then every 100th).
  - H.264 called `setReconfigParams(nullptr, nullptr)` ahead of `Decode()` when the access unit
    carried an SPS of a different size. Removed in Slice B2 below.

## v0.4.6 Slice B2: NVDEC resolution-change heap corruption + startup PLI storm

### Heap corruption on `1280x720 -> 1920x1080` (`corrupted double-linked list`)

Root cause, traced on real NVDEC (H.264, 720p -> 1080p at access unit 12):

| `Decode()` | parser callbacks | output buffer pool (`m_vpFrame`) |
|---|---|---|
| before AU 12 | `h264_decoder_impl.cpp` sees the 1080p SPS, calls `setReconfigParams()` | freed, now empty |
| AU 12 | displays the pending 720p pictures 10 and 11 | refilled with two 1,382,400-byte buffers |
| AU 13 | sequence callback, `ReconfigureDecoder()` sets 1920x1080 | **not touched** |
| AU 14 | displays picture 12, first 1080p picture | 3,110,400 bytes copied into a 1,382,400-byte buffer |

NVDEC activates an SPS one `Decode()` after the one that carries it, so no caller can free the
buffers at the right moment, and `HandlePictureDisplay()` only checked how many buffers there were,
never how large. The same missing check also overflowed on a display-area-only change
(1920x1080 -> 1920x1088), and H.265, which never called `setReconfigParams()`, stayed scaled to
its first resolution.

- `src/nvidia/NvCodec/NvCodec/NvDecoder/NvDecoder.{h,cpp}`
  - `SetOutputSize()` is the only place that changes the output size of a live decoder. When width
    or height differs it calls `ReleaseFramePool()`, which frees all buffers (`delete[]` host,
    `cuMemFree` device) and resets the frame/timestamp/pitch state. It compares dimensions, not
    byte size: 1280x720 and 720x1280 need the same number of bytes.
  - Pictures of the old size that were displayed earlier in the same `Decode()` are dropped, so
    every returned frame matches `GetWidth()` / `GetHeight()` / `GetDeviceFramePitch()`. WebRTC
    streams without reordering have none pending; a B-frame stream loses the few it held back.
  - `m_mFrameCapacity` records the allocated bytes of each buffer. `HandlePictureDisplay()`
    replaces a buffer smaller than the picture before copying, whatever path it came from.
  - `ReconfigureDecoder()` always outputs the new sequence at its native size, commits the new
    geometry only after `cuvidReconfigureDecoder()` succeeded, and pops the CUDA context on
    failure. Display-area-only changes update the stored format, so changing back is detected.
  - `setReconfigParams()` only records crop/resize parameters; it no longer frees buffers.
  - `HandleVideoSequence()`: growing beyond `ulMaxWidth` / `ulMaxHeight` still recreates the
    decoder (v0.4.1), now through `ReleaseFramePool()`. It previously left `m_nDecodedFrame`
    counting freed buffers, so a later display or `GetFrame()` indexed past the empty pool. A
    failed `cuvidCreateDecoder()` is retried on the next sequence instead of reconfiguring a NULL
    decoder.
- `src/nvidia/h264_decoder_impl.{h,cpp}`: removed the `setReconfigParams()` call and the SPS scan
  and `is_configured_decoder_` flag that only served it.

### Startup PLI storm

- `src/nvidia/h264_decoder_impl.{h,cpp}` and `src/nvidia/h265_decoder_impl.{h,cpp}`
  - An access unit accepted without error but without output returns `WEBRTC_VIDEO_CODEC_OK`.
    NVDEC outputs nothing for the first access unit(s) of a stream (1 for H.265, 2 for raw NVENC
    H.264 Baseline), so Slice B's `ERROR` requested a key frame at every start and after decoder
    recreation. Exceptions, `HasDecodeError()` and `missing_frames` on a delta frame still return
    `ERROR`.
  - Stall guard: `kMaxFramesWithoutPicture` (30) consecutive access units without a picture since
    the last key frame return `ERROR` once and restart the count. 30 is above the longest legal
    delay (16 reordered pictures plus one for the parser).
  - `ulMaxDisplayDelay` is unchanged (already 0 via `bLowLatency`).

### Regression test

`src/nvidia/tests/nv_decoder_reconfigure_test.cpp` runs the real `NvDecoder.cpp` against a fake
CUDA / cuvid layer that checks every copy against its target buffer. It needs `cuda.h` but no GPU,
is not part of the crate build, and carries its build command in the header comment.

## Windows Non-NVIDIA Guard, CUDA Error Fix & H.264 Software Fallback

Fixes black-screen video decoding (`dec=0 impl=-`) on Windows AMD/Intel hosts with leftover
NVIDIA DLLs (`nvcuda.dll` / `nvcuvid.dll` / `nvEncodeAPI64.dll`) and recovers from runtime
hardware H.264 decoder failures on both Linux and Windows:

- `src/nvidia/cuda_context.cpp`
  - Fixed `CUCTX_CUDA_CALL_ERROR(call)` to expand to `__CUCTX_CUDA_CALL(call, false)` instead of
    returning `err__` (a non-zero `CUresult` that silently converted to `bool true` in
    `check_cuda_device()` and `CudaContext::Initialize()`).
  - Hardened `__CUCTX_CUDA_CALL` against null `cuGetErrorName` output, changed zero-device checks
    to `<= 0`, and rolled back newly loaded Windows `nvcuda.dll` handles on `IsAvailable()` /
    `Initialize()` failure so no partial/poisoned state remains.
- `src/nvidia/nvidia_win_adapter.h`, `src/nvidia/nvidia_decoder_factory.cpp`, and
  `src/nvidia/nvidia_encoder_factory.cpp`
  - Added `livekit_ffi::HasNvidiaWindowsGpuAdapter()` (Windows only): lazily loads `dxgi.dll`
    via `LoadLibraryA` + `CreateDXGIFactory1` (inline `IID_IDXGIFactory1`, zero extra link
    libraries and zero `cuInit()` calls) and verifies at least one non-software adapter with
    PCI vendor ID `0x10DE` is present.
  - Gated `NvidiaVideoDecoderFactory::IsSupported()`, `NvidiaVideoDecoderFactory()` constructor,
    `NvidiaVideoEncoderFactory::IsRuntimeAvailable()`, `NvidiaVideoEncoderFactory::IsSupported()`,
    and `ProbeNvencSupport()` on `HasNvidiaWindowsGpuAdapter()` so non-NVIDIA Windows hosts with
    stale NVIDIA DLLs do not advertise NVDEC/H.265 or NVENC in SDP.
- `src/nvidia/nvidia_decoder_factory.cpp`
  - Gated `NvidiaVideoDecoderFactory::Create()` on a cached lazy `CachedNvdecProbe()` check
    (`CudaContext::IsAvailable()` + `cuvidGetDecoderCaps` for H.264/HEVC via dynamically loaded
    `nvcuvid.dll` / `libnvcuvid.so.1` and a temporary CUDA context that is popped and destroyed).
    Returns `nullptr` when CUDA/NVDEC is unavailable so `VideoDecoderFactory::Create()` falls
    through cleanly to software decoding while preserving P08 lazy CUDA init at
    `PeerConnectionFactory` startup.
- `src/video_decoder_factory.cpp`
  - Included `"api/video_codecs/video_decoder_software_fallback_wrapper.h"` and wrapped hardware
    H.264 decoders returned by `factories_` (both strict and relaxed `packetization-mode` paths)
    with `webrtc::CreateVideoDecoderSoftwareFallbackWrapper(env, webrtc::H264Decoder::Create(), std::move(hw_decoder))`
    whenever `internal_h264_decoder_works_` is true, so runtime `Configure()`/`Decode()` failures
    automatically recover to FFmpeg.
- `src/nvidia/tests/nv_cuda_fallback_test.cpp` (and test-only `src/nvidia/tests/shims/cuda.h`)
  - Regression suite covering `CUCTX_CUDA_CALL_ERROR` returning `false` on `CUDA_ERROR_NO_DEVICE`
    and 0 devices, `NvidiaVideoDecoderFactory::Create()` returning `nullptr` with 0 CUDA devices
    (plus P08 zero-`cuInit` check and `VideoDecoderFactory` fallthrough), and
    `CreateVideoDecoderSoftwareFallbackWrapper` recovering to FFmpeg when hardware `Configure()`
    or `Decode()` fails.

## v0.4.11 Slice 1: Windows MFT H.264 HW Encoder, Encoder SW Fallback, VA-API Mid-GOP RC & APM 48 kHz

### Windows Media Foundation (MFT) H.264 hardware encoder

- `build.rs`
  - Under `target_os == "windows"`, unconditionally compiles `src/mft/mft_encoder_factory.cpp` and
    `src/mft/h264_encoder_impl.cpp` with `-DUSE_MFT_VIDEO_CODEC=1` (works both with and without
    `CUDA_HOME`, with zero new `.lib` links — never links `mfplat.lib`, `mfuuid.lib`, or `mf.lib`).
- `src/mft/mft_dynload.h` and `src/mft/mft_annexb_helper.h` (new)
  - Lazily loads `mfplat.dll` via `LoadLibraryA` + `GetProcAddress` (`MFStartup`, `MFShutdown`,
    `MFTEnumEx`, `MFCreateMediaType`, `MFCreateSample`, `MFCreateMemoryBuffer`, and optional
    `MFCreateDXGIDeviceManager`) with inline SDK GUIDs so Windows N/KN editions without the Media
    Feature Pack never crash at process startup.
  - Provides per-entry `ScopedComInit` RAII (`COINIT_MULTITHREADED`, tolerating
    `RPC_E_CHANGED_MODE`, calling `CoUninitialize()` only if `SUCCEEDED(hr)` on that thread) and
    portable `MftAnnexBSpsPpsCache` (extracts/caches SPS/PPS Annex-B NALUs and injects missing
    parameter sets onto subsequent IDR frames in `SPS -> PPS -> IDR` order).
- `src/mft/mft_encoder_factory.{h,cpp}` (new)
  - P08-safe `IsRuntimeAvailable()`: checks `SearchPathW(L"mfplat.dll")` and at least one
    non-software DXGI adapter with zero `MFStartup` / `MFTEnumEx` / `ActivateObject` /
    `D3D11CreateDevice` calls.
  - Statically advertises H.264 Constrained Baseline (`42e01f`, `level-asymmetry-allowed=1`,
    `packetization-mode=1`) in the constructor.
  - `IsSupported()`: `std::call_once`-cached probe running `MFStartup(MF_VERSION, MFSTARTUP_LITE)`
    -> `MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER)`
    for H.264, verifying a non-empty `MFT_ENUM_HARDWARE_URL_Attribute` (excluding software
    `CMSH264EncoderMFT`), releasing all activates, and calling `MFShutdown()` immediately.
- `src/mft/h264_encoder_impl.{h,cpp}` (new)
  - Encode-only hardware MFT H.264 implementation: unlocks async MFTs (`MF_TRANSFORM_ASYNC_UNLOCK`
    + `IMFMediaEventGenerator`), lazily attaches an optional headless D3D11 device +
    `IMFDXGIDeviceManager` when `MF_SA_D3D11_AWARE != 0`, configures output `MFVideoFormat_H264`
    before input `MFVideoFormat_NV12`, applies best-effort `ICodecAPI` controls (CBR, low latency,
    zero B-frames, 5s GOP, CABAC per profile, `QualityVsSpeed = 33`, live bitrate updates in
    `SetRates()`, keyframe forcing via `AVEncVideoForceKeyFrame`), converts `I420 -> NV12` via
    `libyuv::I420ToNV12`, pumps async/sync outputs with bounded non-blocking waits returning
    `WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE` on driver stalls, handles `MF_E_TRANSFORM_STREAM_CHANGE`
    and `MFT_OUTPUT_STREAM_PROVIDES_SAMPLES`, caches/prepends Annex-B SPS/PPS, and parses QP via
    `H264BitstreamParser` (`ScalingSettings(24, 37)`).

### Factory priority, `Hardware` disambiguation & encoder HW -> SW fallback wrapper

- `include/livekit/video_encoder_factory.h` and `src/video_encoder_factory.cpp`
  - Registers `NvidiaVideoEncoderFactory` first, then `MftVideoEncoderFactory`
    (`VideoEncoderBackend::Hardware`, P08-gated on `IsRuntimeAvailable()`) under
    `USE_MFT_VIDEO_CODEC`.
  - On `_WIN32`, `video_encoder_backend_list()` emits `VideoEncoderBackend::Hardware` only when
    `MftVideoEncoderFactory::IsSupported()` is true (never purely because NVENC is supported).
  - `InternalFactory::Create()`, `QueryCodecSupport()`, and `BackendCodecs()` prefer an exact
    `requested == backend_factory.backend` match before falling back to `BackendMatches()`, so
    explicitly selecting `MediaFoundation` (`Hardware`) on dual-GPU laptops chooses MFT over NVENC
    while `Auto` tries `Nvenc -> Mft -> Software`.
  - Wraps every returned hardware H.264 / VP8 / VP9 encoder (both explicit and automatic loops;
    strictly excluding `PreEncoded` and AV1) with
    `webrtc::CreateVideoEncoderSoftwareFallbackWrapper(env, sw, hw, /*prefer_temporal_support=*/false)`,
    allowing runtime `InitEncode()`/`Encode()` failures on NVENC, VA-API, or MFT to recover to
    software without triggering `FixedVideoEncoderSelector::OnEncoderBroken()` loops.

### VA-API mid-GOP rate control & `time_scale` fix

- `src/vaapi/vaapi_rc_helper.h` (new), `src/vaapi/vaapi_h264_encoder_wrapper.{h,cpp}`, and
  `src/vaapi/h264_encoder_impl.cpp`
  - Added `VA264Context::rc_params_dirty`, set on `Initialize()` and whenever `UpdateRates()`
    changes clamped `frame_rate >= 1` or `bitrate >= 1`.
  - Added `render_rate_control_misc()` submitted on IDR frames and on mid-GOP P-frames when
    `rc_params_dirty` is true (tracked via `track_frame_param_buf()`): submits zero-initialized
    `VAEncMiscParameterRateControl` (`target_percentage = 100` for CBR / `80` otherwise,
    `window_size = 1000`, `max_qp = 51`, `disable_frame_skip = 1`, `reset = 0` mid-GOP to avoid
    Intel iHD / AMD Mesa stalls), `VAEncMiscParameterFrameRate`, and IDR-only 1s CPB
    `VAEncMiscParameterHRD`, then clears `rc_params_dirty`. Removed the duplicate inline RC block
    and dead `CreateVAEncRateControlParams()`.
  - Fixed `seq_param.time_scale = frame_rate * 2; num_units_in_tick = 1;` (replacing hardcoded
    `900 / 15`), and guarded `frame_types && !frame_types->empty()` in `vaapi/h264_encoder_impl.cpp`.

### WebRTC APM 48 kHz internal processing & buffer bounds guards

- `include/livekit/apm.h` and `src/apm.cpp`
  - Set `config.pipeline.maximum_internal_processing_rate = webrtc::AudioProcessing::kSampleRate48kHz`
    (`48000`) in `AudioProcessingConfig::ToWebrtcConfig()`.
  - Added `ValidateApmStreamArgs()` for `process_stream()` and `process_reverse_stream()` (null
    APM/pointer checks, `8000 <= sample_rate <= 384000`, `1 <= num_channels <= 8`, and
    `src_len >= required && dst_len >= required`) and guarded `set_stream_delay_ms()` against `!apm_`.

### Regression tests

- `src/tests/slice1_media_regression_test.cpp` (with test shims under `src/tests/shims/`)
  - Verifies `VideoEncoderFactory` HW -> OpenH264 software fallback recovery (both `InitEncode()`
    and runtime `Encode()` failures), `prefer_temporal_support = false`, dual-GPU exact-match
    routing (`Hardware` -> MFT, `Auto` -> NVENC -> MFT), AV1/`PreEncoded` non-wrapping, `apm.cpp`
    48 kHz processing and error-code guards, `MftAnnexBSpsPpsCache`, and VA-API RC helper math.

## NVENC suspension at `target_bps == 0`, stopped video send transceivers & direct NVDEC `NV12Buffer` output

### NVENC H.264 / H.265 / AV1 suspend & resume

- `livekit`'s `unpublish_track()` removes the sender via `PeerConnection::remove_track()`, which in
  WebRTC Unified Plan keeps the `VideoEncoder` instance alive and calls `SetRates(target_bps = 0)`
  until `PeerConnection::Close()` on `LeaveCall`. Previously that left `NvEncoderCuda`,
  `encoded_image_` buffers, and the encoder's `CudaContext` reference pinned for the rest of the
  call (~367 MiB VRAM, ~180 MiB RSS, +19 `/dev/nvidia*` FDs, +17 CUDA threads).
- `src/nvidia/h264_encoder_impl.{h,cpp}`, `src/nvidia/h265_encoder_impl.{h,cpp}`,
  `src/nvidia/av1_encoder_impl.{h,cpp}`:
  - Extracted `CreateAndConfigureEncoder()` (shared by `InitEncode()` and `ResumeGpuResources()`).
  - Added `SuspendGpuResources()` called on `target_bps == 0` (checked before `cuCtxSetCurrent`
    so repeated pauses on an already-suspended encoder are idempotent). Destroys `encoder_`,
    `cu_scaled_array_`, clears `encoded_image_` buffer, releases `cuda_context_->Shutdown()`, marks
    `suspended_ = true`, and sets `configuration_.key_frame_request = true` (AV1 also resets
    `sent_decodable_keyframe_`, `cached_sequence_header_obu_`, and `svc_controller_`).
  - Added `ResumeGpuResources()` called lazily on `SetRates(target_bps > 0)` while `suspended_`,
    updating `codec_` / `configuration_` rate/fps first and forcing a keyframe on resume.
  - `Encode()` returns `WEBRTC_VIDEO_CODEC_NO_OUTPUT` when `!encoder_ && suspended_ &&
    !configuration_.sending` so trailing queued frames never look like an uninitialized failure.
  - H.265 `Encode()` now guards `!frame_types->empty()` before indexing `(*frame_types)[0]`; H.265
    and AV1 `SetRates()` now call `cuCtxSetCurrent(cu_context_)` before live reconfiguration and
    fall back to `codec_.maxFramerate` for non-positive/non-finite frame rates, matching H.264.
  - `Release()` resets `suspended_ = false` and clears `encoded_image_` data (plus AV1's keyframe
    state and cached sequence header OBU).

### Stop removed `kSendOnly` video transceivers immediately on unpublish

- `src/peer_connection.cpp` (`PeerConnection::remove_track`):
  - LiveKit's `create_sender_for_pc()` allocates a fresh `kSendOnly` video transceiver on every
    `publish_track()` and never reuses removed video senders, while `finish_unpublish()` only calls
    `RemoveTrackOrError()`. In Unified Plan, leaving that transceiver non-stopped kept
    `VideoSendStream`, `VideoStreamEncoder`, `VideoEncoderQueue`, and the encoder's GPU context
    alive until `PeerConnection::Close()` (~371 MiB VRAM, ~173 MiB RSS, +19 `/dev/nvidia*` FDs,
    +9 threads pinned after `StopScreenshare`).
  - After `RemoveTrackOrError()` succeeds for a video sender, `remove_track()` now calls
    `StopStandard()` on the matching non-stopped `kSendOnly` video transceiver (audio and
    `RecvOnly`/`SendRecv` transceivers are untouched). Applies across both Linux/CUDA and
    Windows/non-CUDA builds so NVENC, VA-API, MediaFoundation, and software encoders release
    immediately on `StopScreenshare`.

### NVDEC direct `NV12Buffer` output

- `src/nvidia/h264_decoder_impl.cpp` and `src/nvidia/h265_decoder_impl.cpp`:
  - Emits pooled `webrtc::NV12Buffer` via `buffer_pool_.CreateNV12Buffer(width, height)` and
    `libyuv::NV12Copy(...)` instead of converting every frame on CPU via `libyuv::NV12ToI420`.
    Both `livekit_transport.rs` (`as_nv12()`) and `VideoViewport` (`yuv_nv12_to_bgra`) already
    consume NV12 natively end-to-end.
  - Guards null `nv12_buffer` allocation and non-zero `libyuv::NV12Copy` return values by logging
    and skipping the frame instead of dereferencing or forwarding corrupted pixels.
- `src/video_frame_buffer.cpp`:
  - Fixed an upstream discriminant mismatch in `VideoFrameBuffer::buffer_type()`: WebRTC defines
    `kI210` (6) and `kI410` (7) before `kNV12` (8), while `livekit_ffi::VideoFrameBufferType`
    omits those two and places `NV12` at 6. Replaced the raw `static_cast` with an explicit
    `switch` (falling back to `Native` for unmapped formats so Rust safely calls `ToI420()`).
    This also protects non-CUDA builds whenever WebRTC delivers NV12 buffers.

## Windows / non-CUDA builds

All modified `src/nvidia/*` files are compiled only under `USE_NVIDIA_VIDEO_CODEC` (Linux and
Windows `x86_64` when `cuda.h` is present; NVIDIA DLLs/`.so` are never linked at link time).
`src/mft/*` compiles unconditionally on Windows (`USE_MFT_VIDEO_CODEC=1`) with dynamic `mfplat.dll`
loading and zero new `.lib` links. The `video_encoder_factory.cpp` / `video_decoder_factory.cpp`
fallback wrappers and `apm.cpp` guards compile cleanly in both CUDA and `env -u CUDA_HOME` builds.
