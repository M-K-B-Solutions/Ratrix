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

## Windows / non-CUDA builds

All modified `src/nvidia/*` files are compiled only under `USE_NVIDIA_VIDEO_CODEC` (Linux with
`cuda.h` present). The two factory `.cpp` changes are inside the existing `USE_NVIDIA_VIDEO_CODEC`
guards or generic null-check fallback logic, leaving MSVC/`webrtc.lib` and `env -u CUDA_HOME`
builds unchanged.
