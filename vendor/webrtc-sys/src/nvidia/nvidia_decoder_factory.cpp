#include "nvidia_decoder_factory.h"

#include <modules/video_coding/codecs/h264/include/h264.h>

#include <algorithm>
#include <cctype>
#include <cstdlib>
#if defined(_WIN32)
#include "nvidia_win_adapter.h"
#else
#include <dlfcn.h>
#include <unistd.h>
#endif
#include <memory>
#include <mutex>
#include <string>
#include <string_view>

#include "cuda_context.h"
#include "h264_decoder_impl.h"
#include "h265_decoder_impl.h"
#include "nvcuvid.h"
#include "rtc_base/logging.h"

namespace webrtc {

namespace {

constexpr char kDisableNvdecEnvVar[] = "LK_DISABLE_NVDEC";

bool IsNvdecDisabledByEnv() {
  return std::getenv(kDisableNvdecEnvVar) != nullptr;
}

void LogNvdecDisabledByEnv() {
  static std::once_flag log_once;
  std::call_once(log_once, [] {
    RTC_LOG(LS_INFO) << "NVIDIA NVDEC disabled because " << kDisableNvdecEnvVar
                     << " is set.";
  });
}

}  // namespace

constexpr char kSdpKeyNameCodecImpl[] = "implementation_name";
constexpr char kCodecName[] = "NvCodec";
#if defined(_WIN32)
constexpr char kNvdecRuntimeLibrary[] = "nvcuvid.dll";
#else
constexpr char kNvdecRuntimeLibrary[] = "libnvcuvid.so.1";
#endif

namespace {

#if defined(_WIN32)
bool CanLoadWindowsLibrary(const char* dll_name, const char* required_symbol) {
  HMODULE module = LoadLibraryA(dll_name);
  if (!module) {
    return false;
  }
  const bool ok =
      !required_symbol || GetProcAddress(module, required_symbol) != nullptr;
  FreeLibrary(module);
  return ok;
}

bool HasNvidiaCudaRuntime() {
  return CanLoadWindowsLibrary("nvcuda.dll", "cuInit");
}

bool IsNvdecRuntimeAvailable() {
  if (!CanLoadWindowsLibrary(kNvdecRuntimeLibrary, "cuvidGetDecoderCaps")) {
    RTC_LOG(LS_WARNING) << "NVDEC runtime library (" << kNvdecRuntimeLibrary
                        << ") not found, hardware decoding unavailable.";
    return false;
  }
  return true;
}
#else
// RATRIX PATCH (P08): non-loading filesystem probe. Checks that the NVIDIA
// control device exists and that `soname` is readable in LD_LIBRARY_PATH or a
// standard Linux library directory. Never dlopen()s libcuda: its ELF
// constructor + NODELETE flag would permanently map ~41 MiB of NVIDIA
// libraries and spawn the cuda thread even without calling cuInit().
bool HasSharedLibraryFile(const char* soname) {
  if (access("/dev/nvidiactl", F_OK) != 0) {
    return false;
  }
  auto dir_has_library = [soname](const std::string& dir) {
    if (dir.empty()) {
      return false;
    }
    std::string path = dir;
    if (path.back() != '/') {
      path.push_back('/');
    }
    path += soname;
    return access(path.c_str(), R_OK) == 0;
  };

  const char* ld_library_path = std::getenv("LD_LIBRARY_PATH");
  if (ld_library_path) {
    std::string dirs(ld_library_path);
    size_t start = 0;
    while (start <= dirs.size()) {
      size_t end = dirs.find(':', start);
      if (end == std::string::npos) {
        end = dirs.size();
      }
      if (end > start && dir_has_library(dirs.substr(start, end - start))) {
        return true;
      }
      start = end + 1;
    }
  }

  static constexpr const char* kStandardDirs[] = {
      "/usr/lib",
      "/usr/lib64",
      "/usr/lib/x86_64-linux-gnu",
      "/usr/lib/aarch64-linux-gnu",
      "/lib/x86_64-linux-gnu",
      "/usr/local/lib",
      "/run/opengl-driver/lib",
  };
  for (const char* dir : kStandardDirs) {
    if (dir_has_library(dir)) {
      return true;
    }
  }
  return false;
}

bool HasNvidiaCudaRuntime() {
  return HasSharedLibraryFile("libcuda.so.1");
}

bool IsNvdecRuntimeAvailable() {
  if (!HasSharedLibraryFile(kNvdecRuntimeLibrary)) {
    RTC_LOG(LS_WARNING) << "NVDEC runtime library (" << kNvdecRuntimeLibrary
                        << ") not found, hardware decoding unavailable.";
    return false;
  }
  return true;
}
#endif

bool EqualsIgnoreAsciiCase(std::string_view a, std::string_view b) {
  return a.size() == b.size() &&
         std::equal(a.begin(), a.end(), b.begin(), [](char x, char y) {
           return std::tolower(static_cast<unsigned char>(x)) ==
                  std::tolower(static_cast<unsigned char>(y));
         });
}

struct NvdecProbeResult {
  bool cuda_available = false;
  bool h264_supported = false;
  bool h265_supported = false;
};

NvdecProbeResult ProbeNvdecSupport() {
  NvdecProbeResult result;
  if (IsNvdecDisabledByEnv()) {
    LogNvdecDisabledByEnv();
    return result;
  }

#if defined(_WIN32)
  if (!livekit_ffi::HasNvidiaWindowsGpuAdapter()) {
    RTC_LOG(LS_INFO) << "No NVIDIA GPU adapter detected; NVDEC disabled.";
    return result;
  }
#endif

  if (!livekit_ffi::CudaContext::IsAvailable()) {
    RTC_LOG(LS_WARNING) << "CUDA is not available, NVDEC disabled.";
    return result;
  }
  result.cuda_available = true;

  using CuvidGetDecoderCapsFn = CUresult(CUDAAPI*)(CUVIDDECODECAPS*);
#if defined(_WIN32)
  HMODULE hModule = LoadLibraryA(kNvdecRuntimeLibrary);
  if (!hModule) {
    RTC_LOG(LS_WARNING) << "NVDEC runtime library (" << kNvdecRuntimeLibrary
                        << ") not found, hardware decoding unavailable.";
    return result;
  }
  auto get_decoder_caps = reinterpret_cast<CuvidGetDecoderCapsFn>(
      GetProcAddress(hModule, "cuvidGetDecoderCaps"));
#else
  void* hModule = dlopen(kNvdecRuntimeLibrary, RTLD_LAZY);
  if (!hModule) {
    RTC_LOG(LS_WARNING) << "NVDEC runtime library (" << kNvdecRuntimeLibrary
                        << ") failed to load, hardware decoding unavailable.";
    return result;
  }
  auto get_decoder_caps = reinterpret_cast<CuvidGetDecoderCapsFn>(
      dlsym(hModule, "cuvidGetDecoderCaps"));
#endif

  CUcontext cuCtx = nullptr;
  do {
    if (!get_decoder_caps) {
      RTC_LOG(LS_WARNING) << "cuvidGetDecoderCaps not found in "
                          << kNvdecRuntimeLibrary << ".";
      break;
    }

    if (cuInit(0) != CUDA_SUCCESS) {
      RTC_LOG(LS_WARNING) << "cuInit failed during NVDEC probe.";
      break;
    }

    CUdevice cuDevice = 0;
    if (cuDeviceGet(&cuDevice, 0) != CUDA_SUCCESS) {
      RTC_LOG(LS_WARNING) << "cuDeviceGet failed during NVDEC probe.";
      break;
    }

#if CUDA_VERSION >= 13000
    CUresult cuRes = cuCtxCreate(&cuCtx, nullptr, 0, cuDevice);
#else
    CUresult cuRes = cuCtxCreate(&cuCtx, 0, cuDevice);
#endif
    if (cuRes != CUDA_SUCCESS || !cuCtx) {
      RTC_LOG(LS_WARNING) << "cuCtxCreate failed during NVDEC probe.";
      break;
    }

    auto query_codec = [&](cudaVideoCodec codec) {
      CUVIDDECODECAPS caps = {};
      caps.eCodecType = codec;
      caps.eChromaFormat = cudaVideoChromaFormat_420;
      caps.nBitDepthMinus8 = 0;
      return get_decoder_caps(&caps) == CUDA_SUCCESS && caps.bIsSupported != 0;
    };

    result.h264_supported = query_codec(cudaVideoCodec_H264);
    result.h265_supported = query_codec(cudaVideoCodec_HEVC);
  } while (false);

  if (cuCtx) {
    CUcontext popped = nullptr;
    cuCtxPopCurrent(&popped);
    cuCtxDestroy(cuCtx);
  }
#if defined(_WIN32)
  FreeLibrary(hModule);
#else
  dlclose(hModule);
#endif

  return result;
}

const NvdecProbeResult& CachedNvdecProbe() {
  static const NvdecProbeResult probe = [] {
    NvdecProbeResult result = ProbeNvdecSupport();
    RTC_LOG(LS_INFO) << "NVIDIA NVDEC runtime probe: cuda="
                     << result.cuda_available
                     << " h264=" << result.h264_supported
                     << " h265=" << result.h265_supported;
    return result;
  }();
  return probe;
}

// RATRIX PATCH (P08): static Maxwell+/CUDA 11+ decoder format list. Used by
// the constructor so constructing the factory never initializes CUDA.
std::vector<SdpVideoFormat> StaticSupportedNvDecoderCodecs() {
  std::vector<SdpVideoFormat> supportedFormats = {
      // Constrained Baseline Profile does not support NvDecoder, but WebRTC
      // uses this profile by default, so it must be returned in this method.
      CreateH264Format(webrtc::H264Profile::kProfileConstrainedBaseline,
                       webrtc::H264Level::kLevel5_1, "1"),
      CreateH264Format(webrtc::H264Profile::kProfileBaseline,
                       webrtc::H264Level::kLevel5_1, "1"),
      CreateH264Format(webrtc::H264Profile::kProfileHigh,
                       webrtc::H264Level::kLevel5_1, "1"),
      CreateH264Format(webrtc::H264Profile::kProfileMain,
                       webrtc::H264Level::kLevel5_1, "1"),
      SdpVideoFormat("H265"),
      SdpVideoFormat("HEVC"),
  };
  for (auto& format : supportedFormats) {
    format.parameters.emplace(kSdpKeyNameCodecImpl, kCodecName);
  }
  return supportedFormats;
}

}  // namespace

static int GetCudaDeviceCapabilityMajorVersion(CUcontext context) {
  cuCtxSetCurrent(context);

  CUdevice device;
  cuCtxGetDevice(&device);

  int major;
  cuDeviceGetAttribute(&major, CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR,
                       device);

  return major;
}

std::vector<SdpVideoFormat> SupportedNvDecoderCodecs(CUcontext context) {
  std::vector<SdpVideoFormat> supportedFormats;

  // HardwareGeneration Kepler is 3.x
  // https://docs.nvidia.com/deploy/cuda-compatibility/index.html#faq
  // Kepler support h264 profile Main, Highprofile up to Level4.1
  // https://docs.nvidia.com/video-technologies/video-codec-sdk/nvdec-video-decoder-api-prog-guide/index.html#video-decoder-capabilities__table_o3x_fms_3lb
  if (GetCudaDeviceCapabilityMajorVersion(context) <= 3) {
    supportedFormats = {
        CreateH264Format(webrtc::H264Profile::kProfileHigh,
                         webrtc::H264Level::kLevel4_1, "1"),
        CreateH264Format(webrtc::H264Profile::kProfileMain,
                         webrtc::H264Level::kLevel4_1, "1"),
    };
  } else {
    supportedFormats = {
        // Constrained Baseline Profile does not support NvDecoder, but WebRTC
        // uses this profile by default,
        // so it must be returned in this method.
        CreateH264Format(webrtc::H264Profile::kProfileConstrainedBaseline,
                         webrtc::H264Level::kLevel5_1, "1"),
        CreateH264Format(webrtc::H264Profile::kProfileBaseline,
                         webrtc::H264Level::kLevel5_1, "1"),
        CreateH264Format(webrtc::H264Profile::kProfileHigh,
                         webrtc::H264Level::kLevel5_1, "1"),
        CreateH264Format(webrtc::H264Profile::kProfileMain,
                         webrtc::H264Level::kLevel5_1, "1"),
        SdpVideoFormat("H265"),
        SdpVideoFormat("HEVC"),
    };
  }

  for (auto& format : supportedFormats) {
    format.parameters.emplace(kSdpKeyNameCodecImpl, kCodecName);
  }

  return supportedFormats;
}

NvidiaVideoDecoderFactory::NvidiaVideoDecoderFactory() {
  if (IsNvdecDisabledByEnv()) {
    LogNvdecDisabledByEnv();
    return;
  }

#if defined(_WIN32)
  if (!livekit_ffi::HasNvidiaWindowsGpuAdapter()) {
    RTC_LOG(LS_INFO) << "NvidiaVideoDecoderFactory created without NVDEC "
                        "support because no NVIDIA GPU adapter was detected.";
    return;
  }
#endif

  if (!IsNvdecRuntimeAvailable()) {
    RTC_LOG(LS_INFO) << "NvidiaVideoDecoderFactory created without NVDEC "
                        "support because the runtime library is unavailable.";
    return;
  }

  // RATRIX PATCH (P08): do not create or initialize a CUDA context while
  // constructing the factory. Advertise the standard Maxwell+/CUDA 11+
  // formats statically; Create() initializes CUDA lazily only when an
  // incoming H.264/H.265 video track actually starts decoding.
  supported_formats_ = StaticSupportedNvDecoderCodecs();
  RTC_LOG(LS_INFO) << "NvidiaVideoDecoderFactory created with "
                   << supported_formats_.size() << " supported formats.";
}

NvidiaVideoDecoderFactory::~NvidiaVideoDecoderFactory() = default;

bool NvidiaVideoDecoderFactory::IsSupported() {
  if (IsNvdecDisabledByEnv()) {
    LogNvdecDisabledByEnv();
    return false;
  }

#if defined(_WIN32)
  if (!livekit_ffi::HasNvidiaWindowsGpuAdapter()) {
    RTC_LOG(LS_INFO) << "No NVIDIA GPU adapter detected; NVDEC disabled.";
    return false;
  }
#endif

  // RATRIX PATCH (P08): lightweight runtime check only; no cuInit() here.
  if (!HasNvidiaCudaRuntime()) {
    RTC_LOG(LS_WARNING) << "CUDA runtime is not available.";
    return false;
  }

  if (!IsNvdecRuntimeAvailable()) {
    return false;
  }

  RTC_LOG(LS_INFO) << "Nvidia Decoder is supported.";
  return true;
}

std::unique_ptr<VideoDecoder> NvidiaVideoDecoderFactory::Create(
    const Environment& env,
    const SdpVideoFormat& format) {
  // Check if the requested format is supported before running the lazy CUDA
  // probe so unsupported codecs (VP8/VP9/AV1) never initialize CUDA.
  for (const auto& supported_format : supported_formats_) {
    if (format.IsSameCodec(supported_format)) {
      // RATRIX PATCH: gate hardware decoder creation on a cached lazy CUDA +
      // NVDEC availability check so unavailable devices/drivers return nullptr
      // and VideoDecoderFactory::Create() falls through to software decoding.
      const NvdecProbeResult& probe = CachedNvdecProbe();
      // RATRIX PATCH (v0.4.1): the factory no longer pins a CUDA context.
      // Each decoder instance owns its own CudaContext reference from
      // Configure() until Release().
      if (EqualsIgnoreAsciiCase(format.name, "H264")) {
        if (!probe.h264_supported) {
          RTC_LOG(LS_WARNING)
              << "NVIDIA HW decoder (NVDEC) unavailable for H264; falling "
                 "back.";
          return nullptr;
        }
        RTC_LOG(LS_INFO) << "Using NVIDIA HW decoder (NVDEC) for H264";
        return std::make_unique<NvidiaH264DecoderImpl>();
      }
      if (EqualsIgnoreAsciiCase(format.name, "H265") ||
          EqualsIgnoreAsciiCase(format.name, "HEVC")) {
        if (!probe.h265_supported) {
          RTC_LOG(LS_WARNING)
              << "NVIDIA HW decoder (NVDEC) unavailable for H265/HEVC; "
                 "falling back.";
          return nullptr;
        }
        RTC_LOG(LS_INFO) << "Using NVIDIA HW decoder (NVDEC) for H265/HEVC";
        return std::make_unique<NvidiaH265DecoderImpl>();
      }
    }
  }
  return nullptr;
}

std::vector<SdpVideoFormat> NvidiaVideoDecoderFactory::GetSupportedFormats()
    const {
  return supported_formats_;
}

}  // namespace webrtc
