#include "nvidia_encoder_factory.h"

#include <algorithm>
#include <atomic>
#include <cstdlib>
#include <cstring>
#include <map>
#include <memory>
#include <string>
#include <vector>

#include "absl/container/inlined_vector.h"
#include "api/video_codecs/scalability_mode.h"
#include "av1_encoder_impl.h"
#include "cuda_context.h"
#include "h264_encoder_impl.h"
#include "h265_encoder_impl.h"
#include "nvEncodeAPI.h"
#include "rtc_base/logging.h"

#if defined(_WIN32)
#include "nvidia_win_adapter.h"
#else
#include <dlfcn.h>
#include <unistd.h>
#endif

namespace webrtc {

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
#endif

// RATRIX PATCH (P08): set once the full NVENC hardware + AV1 probe has run.
std::atomic<bool> g_nvenc_probe_completed{false};

struct NvencProbeResult {
  bool encoder_supported = false;
  bool av1_supported = false;
};

bool GuidEquals(const GUID& lhs, const GUID& rhs) {
  return std::memcmp(&lhs, &rhs, sizeof(GUID)) == 0;
}

bool SupportsEncodeGuid(NV_ENCODE_API_FUNCTION_LIST& fnList,
                        void* hEncoder,
                        const GUID& encodeGuid) {
  uint32_t guid_count = 0;
  NVENCSTATUS nvStatus =
      fnList.nvEncGetEncodeGUIDCount(hEncoder, &guid_count);
  if (nvStatus != NV_ENC_SUCCESS || guid_count == 0) {
    return false;
  }

  std::vector<GUID> guids(guid_count);
  uint32_t written_guid_count = 0;
  nvStatus = fnList.nvEncGetEncodeGUIDs(hEncoder, guids.data(), guid_count,
                                        &written_guid_count);
  if (nvStatus != NV_ENC_SUCCESS || written_guid_count == 0) {
    return false;
  }

  written_guid_count = std::min(written_guid_count, guid_count);
  return std::any_of(guids.begin(), guids.begin() + written_guid_count,
                     [&](const GUID& guid) {
                       return GuidEquals(guid, encodeGuid);
                     });
}

bool SupportsInputFormat(NV_ENCODE_API_FUNCTION_LIST& fnList,
                         void* hEncoder,
                         const GUID& encodeGuid,
                         NV_ENC_BUFFER_FORMAT required_format) {
  uint32_t format_count = 0;
  NVENCSTATUS nvStatus =
      fnList.nvEncGetInputFormatCount(hEncoder, encodeGuid, &format_count);
  if (nvStatus != NV_ENC_SUCCESS || format_count == 0) {
    return false;
  }

  std::vector<NV_ENC_BUFFER_FORMAT> formats(format_count);
  uint32_t written_format_count = 0;
  nvStatus = fnList.nvEncGetInputFormats(
      hEncoder, encodeGuid, formats.data(), format_count, &written_format_count);
  if (nvStatus != NV_ENC_SUCCESS || written_format_count == 0) {
    return false;
  }

  written_format_count = std::min(written_format_count, format_count);
  return std::any_of(formats.begin(), formats.begin() + written_format_count,
                     [&](NV_ENC_BUFFER_FORMAT format) {
                       return format == required_format;
                     });
}

bool SupportsPositiveDimensionCaps(NV_ENCODE_API_FUNCTION_LIST& fnList,
                                   void* hEncoder,
                                   const GUID& encodeGuid) {
  NV_ENC_CAPS_PARAM capsParam = {NV_ENC_CAPS_PARAM_VER};

  int max_width = 0;
  capsParam.capsToQuery = NV_ENC_CAPS_WIDTH_MAX;
  if (fnList.nvEncGetEncodeCaps(hEncoder, encodeGuid, &capsParam,
                                &max_width) != NV_ENC_SUCCESS ||
      max_width <= 0) {
    return false;
  }

  int max_height = 0;
  capsParam.capsToQuery = NV_ENC_CAPS_HEIGHT_MAX;
  if (fnList.nvEncGetEncodeCaps(hEncoder, encodeGuid, &capsParam,
                                &max_height) != NV_ENC_SUCCESS ||
      max_height <= 0) {
    return false;
  }

  return true;
}

bool SupportsAv1Encoding(NV_ENCODE_API_FUNCTION_LIST& fnList,
                         void* hEncoder) {
  return SupportsEncodeGuid(fnList, hEncoder, NV_ENC_CODEC_AV1_GUID) &&
         SupportsInputFormat(fnList, hEncoder, NV_ENC_CODEC_AV1_GUID,
                             NV_ENC_BUFFER_FORMAT_IYUV) &&
         SupportsPositiveDimensionCaps(fnList, hEncoder,
                                       NV_ENC_CODEC_AV1_GUID);
}

NvencProbeResult ProbeNvencSupport() {
  NvencProbeResult result;
#if defined(_WIN32)
  if (!livekit_ffi::HasNvidiaWindowsGpuAdapter()) {
    RTC_LOG(LS_INFO) << "No NVIDIA GPU adapter detected; NVENC disabled.";
    return result;
  }
#endif
  if (!livekit_ffi::CudaContext::IsAvailable()) {
    RTC_LOG(LS_WARNING) << "CUDA is not available, NVENC disabled.";
    return result;
  }

  // CUDA being available does NOT imply NVENC is present. Compute-only GPUs
  // (H100, A100, etc.) have full CUDA support but no encode hardware.
  // Probe the NVENC library and try to open a session to be sure.
#if defined(_WIN32)
#if defined(_WIN64)
  HMODULE hModule = LoadLibraryA("nvEncodeAPI64.dll");
  const char* kNvencDllName = "nvEncodeAPI64.dll";
#else
  HMODULE hModule = LoadLibraryA("nvEncodeAPI.dll");
  const char* kNvencDllName = "nvEncodeAPI.dll";
#endif
  if (!hModule) {
    RTC_LOG(LS_WARNING) << "NVENC library (" << kNvencDllName
                        << ") not found, hardware encoding unavailable.";
    return result;
  }

  auto NvEncodeAPIGetMaxSupportedVersion =
      (NVENCSTATUS(NVENCAPI*)(uint32_t*))GetProcAddress(
          hModule, "NvEncodeAPIGetMaxSupportedVersion");
  auto NvEncodeAPICreateInstance =
      (NVENCSTATUS(NVENCAPI*)(NV_ENCODE_API_FUNCTION_LIST*))GetProcAddress(
          hModule, "NvEncodeAPICreateInstance");
#else
  void* hModule = dlopen("libnvidia-encode.so.1", RTLD_LAZY);
  if (!hModule) {
    RTC_LOG(LS_WARNING) << "NVENC library (libnvidia-encode.so.1) not found, "
                           "hardware encoding unavailable.";
    return result;
  }

  auto NvEncodeAPIGetMaxSupportedVersion =
      (NVENCSTATUS(NVENCAPI*)(uint32_t*))dlsym(
          hModule, "NvEncodeAPIGetMaxSupportedVersion");
  auto NvEncodeAPICreateInstance =
      (NVENCSTATUS(NVENCAPI*)(NV_ENCODE_API_FUNCTION_LIST*))dlsym(
          hModule, "NvEncodeAPICreateInstance");
#endif

  NV_ENCODE_API_FUNCTION_LIST fnList = {NV_ENCODE_API_FUNCTION_LIST_VER};
  CUcontext cuCtx = nullptr;
  void* hEncoder = nullptr;

  do {
    if (!NvEncodeAPIGetMaxSupportedVersion || !NvEncodeAPICreateInstance) {
      RTC_LOG(LS_WARNING) << "NVENC API entry points not found in library.";
      break;
    }

    uint32_t maxVersion = 0;
    if (NvEncodeAPIGetMaxSupportedVersion(&maxVersion) != NV_ENC_SUCCESS) {
      RTC_LOG(LS_WARNING) << "NvEncodeAPIGetMaxSupportedVersion failed.";
      break;
    }

    uint32_t currentVersion =
        (NVENCAPI_MAJOR_VERSION << 4) | NVENCAPI_MINOR_VERSION;
    if (currentVersion > maxVersion) {
      RTC_LOG(LS_WARNING) << "NVENC driver version too old: driver supports "
                          << maxVersion << ", SDK requires " << currentVersion;
      break;
    }

    if (NvEncodeAPICreateInstance(&fnList) != NV_ENC_SUCCESS) {
      RTC_LOG(LS_WARNING) << "NvEncodeAPICreateInstance failed.";
      break;
    }

    CUresult cuRes = cuInit(0);
    if (cuRes != CUDA_SUCCESS) {
      RTC_LOG(LS_WARNING) << "cuInit failed during NVENC probe.";
      break;
    }

    CUdevice cuDevice;
    cuRes = cuDeviceGet(&cuDevice, 0);
    if (cuRes != CUDA_SUCCESS) {
      RTC_LOG(LS_WARNING) << "cuDeviceGet failed during NVENC probe.";
      break;
    }

#if CUDA_VERSION >= 13000
    cuRes = cuCtxCreate(&cuCtx, nullptr, 0, cuDevice);
#else
    cuRes = cuCtxCreate(&cuCtx, 0, cuDevice);
#endif
    if (cuRes != CUDA_SUCCESS || !cuCtx) {
      RTC_LOG(LS_WARNING) << "cuCtxCreate failed during NVENC probe.";
      break;
    }

    NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS sessionParams = {
        NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER};
    sessionParams.device = cuCtx;
    sessionParams.deviceType = NV_ENC_DEVICE_TYPE_CUDA;
    sessionParams.apiVersion = NVENCAPI_VERSION;

    NVENCSTATUS nvStatus =
        fnList.nvEncOpenEncodeSessionEx(&sessionParams, &hEncoder);
    if (nvStatus != NV_ENC_SUCCESS || !hEncoder) {
      char deviceName[80] = {};
      cuDeviceGetName(deviceName, sizeof(deviceName), cuDevice);
      RTC_LOG(LS_WARNING) << "NVENC not available on GPU \"" << deviceName
                          << "\" (status=" << nvStatus
                          << "). This GPU likely lacks encode hardware.";
      break;
    }

    result.encoder_supported = true;
    result.av1_supported = SupportsAv1Encoding(fnList, hEncoder);
  } while (false);

  if (hEncoder) {
    fnList.nvEncDestroyEncoder(hEncoder);
  }
  if (cuCtx) {
    cuCtxDestroy(cuCtx);
  }
#if defined(_WIN32)
  FreeLibrary(hModule);
#else
  dlclose(hModule);
#endif

  return result;
}

}  // namespace

NvidiaVideoEncoderFactory::NvidiaVideoEncoderFactory() {
  std::map<std::string, std::string> baselineParameters = {
      {"profile-level-id", "42e01f"},
      {"level-asymmetry-allowed", "1"},
      {"packetization-mode", "1"},
  };
  supported_formats_.push_back(SdpVideoFormat("H264", baselineParameters));

  // Advertise HEVC/H265 with default parameters.
  supported_formats_.push_back(SdpVideoFormat("H265"));
  // Some stacks use 'HEVC' name.
  supported_formats_.push_back(SdpVideoFormat("HEVC"));

  // RATRIX PATCH (P08): advertise only the statically known codecs here. AV1
  // is appended by GetSupportedFormats()/GetImplementations() only after the
  // explicit hardware probe has completed, so constructing the factory never
  // calls cuInit() or ProbeNvencSupport().
}

NvidiaVideoEncoderFactory::~NvidiaVideoEncoderFactory() = default;

namespace {

const NvencProbeResult& CachedNvencProbe() {
  static const NvencProbeResult probe = [] {
    NvencProbeResult result = ProbeNvencSupport();
    g_nvenc_probe_completed.store(true, std::memory_order_release);
    RTC_LOG(LS_INFO) << "NVIDIA NVENC hardware encoder "
                     << (result.encoder_supported ? "is available."
                                                  : "is not available.");
    return result;
  }();
  return probe;
}

}  // namespace

bool NvidiaVideoEncoderFactory::IsRuntimeAvailable() {
#if defined(_WIN32)
  if (!livekit_ffi::HasNvidiaWindowsGpuAdapter()) {
    return false;
  }
#if defined(_WIN64)
  constexpr char kNvencDll[] = "nvEncodeAPI64.dll";
#else
  constexpr char kNvencDll[] = "nvEncodeAPI.dll";
#endif
  return CanLoadWindowsLibrary("nvcuda.dll", "cuInit") &&
         CanLoadWindowsLibrary(kNvencDll, "NvEncodeAPICreateInstance");
#else
  // RATRIX PATCH (P08): non-loading runtime presence check only; no cuInit()
  // and no dlopen() of libcuda/libnvidia-encode.
  return HasSharedLibraryFile("libcuda.so.1") &&
         HasSharedLibraryFile("libnvidia-encode.so.1");
#endif
}

bool NvidiaVideoEncoderFactory::IsProbeCompleted() {
  return g_nvenc_probe_completed.load(std::memory_order_acquire);
}

bool NvidiaVideoEncoderFactory::IsSupported() {
#if defined(_WIN32)
  if (!livekit_ffi::HasNvidiaWindowsGpuAdapter()) {
    return false;
  }
#endif
  return CachedNvencProbe().encoder_supported;
}

bool NvidiaVideoEncoderFactory::IsAv1Supported() {
  return CachedNvencProbe().av1_supported;
}

std::vector<SdpVideoFormat>
NvidiaVideoEncoderFactory::EffectiveSupportedFormats() const {
  // RATRIX PATCH (P08): before the explicit probe has completed, report the
  // static H.264/H.265/HEVC list. Afterwards, honor the probe result: empty
  // when NVENC is unsupported, AV1 appended only when the GPU supports it.
  if (!g_nvenc_probe_completed.load(std::memory_order_acquire)) {
    return supported_formats_;
  }
  const NvencProbeResult& probe = CachedNvencProbe();
  if (!probe.encoder_supported) {
    return {};
  }
  std::vector<SdpVideoFormat> formats = supported_formats_;
  if (probe.av1_supported) {
    absl::InlinedVector<ScalabilityMode, kScalabilityModeCount>
        scalability_modes;
    scalability_modes.push_back(ScalabilityMode::kL1T1);
    formats.push_back(
        SdpVideoFormat(SdpVideoFormat::AV1Profile0(), scalability_modes));
  }
  return formats;
}

std::unique_ptr<VideoEncoder> NvidiaVideoEncoderFactory::Create(
    const Environment& env,
    const SdpVideoFormat& format) {
  // RATRIX PATCH (P08): refuse hardware creation when NVENC is unsupported
  // before touching the CUDA context, so callers can fall back to software.
  if (!IsSupported()) {
    return nullptr;
  }
  // Check if the requested format is supported.
  for (const auto& supported_format : EffectiveSupportedFormats()) {
    if (format.IsSameCodec(supported_format)) {
      if (format.name == "AV1" && !IsAv1Supported()) {
        return nullptr;
      }
      // RATRIX PATCH (v0.4.1): the factory no longer pins a CUDA context.
      // Each encoder instance owns its own CudaContext reference from
      // InitEncode() until Release(). Probe for availability without keeping
      // the context alive; if initialization succeeds, hand the reference to
      // the new encoder instance (which will release it on Release()).
      if (format.name == "H264") {
        RTC_LOG(LS_INFO) << "Using NVIDIA HW encoder (NVENC) for H264";
        return std::make_unique<NvidiaH264EncoderImpl>(
            env, CU_MEMORYTYPE_DEVICE, NV_ENC_BUFFER_FORMAT_IYUV, format);
      }

      if (format.name == "H265" || format.name == "HEVC") {
        RTC_LOG(LS_INFO) << "Using NVIDIA HW encoder (NVENC) for H265/HEVC";
        return std::make_unique<NvidiaH265EncoderImpl>(
            env, CU_MEMORYTYPE_DEVICE, NV_ENC_BUFFER_FORMAT_IYUV, format);
      }

      if (format.name == "AV1") {
        RTC_LOG(LS_INFO) << "Using NVIDIA HW encoder (NVENC) for AV1";
        return std::make_unique<NvidiaAV1EncoderImpl>(
            env, CU_MEMORYTYPE_DEVICE, NV_ENC_BUFFER_FORMAT_IYUV, format);
      }
    }
  }
  return nullptr;
}
std::vector<SdpVideoFormat> NvidiaVideoEncoderFactory::GetSupportedFormats()
    const {
  return EffectiveSupportedFormats();
}

std::vector<SdpVideoFormat> NvidiaVideoEncoderFactory::GetImplementations()
    const {
  return EffectiveSupportedFormats();
}

}  // namespace webrtc
