#include "nvidia_decoder_factory.h"

#include <modules/video_coding/codecs/h264/include/h264.h>

#include <cstdlib>
#if defined(_WIN32)
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#else
#include <dlfcn.h>
#include <unistd.h>
#endif
#include <memory>
#include <mutex>
#include <string>

#include "cuda_context.h"
#include "h264_decoder_impl.h"
#include "h265_decoder_impl.h"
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
  // Check if the requested format is supported.
  for (const auto& supported_format : supported_formats_) {
    if (format.IsSameCodec(supported_format)) {
      // RATRIX PATCH (v0.4.1): the factory no longer pins a CUDA context.
      // Each decoder instance owns its own CudaContext reference from
      // Configure() until Release().
      if (format.name == "H264") {
        RTC_LOG(LS_INFO) << "Using NVIDIA HW decoder (NVDEC) for H264";
        return std::make_unique<NvidiaH264DecoderImpl>();
      }
      if (format.name == "H265" || format.name == "HEVC") {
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
