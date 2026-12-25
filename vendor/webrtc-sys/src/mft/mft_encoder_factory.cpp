// RATRIX PATCH (v0.4.11): Windows Media Foundation (MFT) H.264 hardware
// VideoEncoderFactory implementation.

#include "mft_encoder_factory.h"

#include <atomic>
#include <map>
#include <memory>
#include <mutex>
#include <string>
#include <vector>

#include "h264_encoder_impl.h"
#include "mft_dynload.h"
#include "rtc_base/logging.h"

namespace webrtc {

namespace {

std::atomic<bool> g_mft_probe_completed{false};
std::once_flag g_mft_probe_once;
bool g_mft_supported = false;

bool ProbeMftH264HardwareSupport() {
  if (!MftVideoEncoderFactory::IsRuntimeAvailable()) {
    return false;
  }

  mft_detail::ScopedComInit com;
  if (!com.ok()) {
    RTC_LOG(LS_WARNING) << "MFT probe: CoInitializeEx failed.";
    return false;
  }

  mft_detail::MfPlatFunctions mf;
  if (!mft_detail::LoadMfPlatFunctions(&mf)) {
    RTC_LOG(LS_INFO) << "MFT probe: mfplat.dll unavailable.";
    return false;
  }

  bool found_hw_h264 = false;
  const HRESULT startup_hr = mf.MFStartup(MF_VERSION, MFSTARTUP_LITE);
  if (SUCCEEDED(startup_hr)) {
    MFT_REGISTER_TYPE_INFO output_h264 = {
        mft_detail::kMfMediaTypeVideo,
        mft_detail::kMfVideoFormatH264,
    };
    IMFActivate** activates = nullptr;
    UINT32 count = 0;
    const HRESULT enum_hr = mf.MFTEnumEx(
        mft_detail::kMftCategoryVideoEncoder,
        MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
        nullptr,
        &output_h264,
        &activates,
        &count);

    if (SUCCEEDED(enum_hr) && activates) {
      for (UINT32 i = 0; i < count; ++i) {
        if (activates[i]) {
          if (!found_hw_h264 &&
              mft_detail::HasNonEmptyHardwareUrl(activates[i])) {
            found_hw_h264 = true;
          }
          activates[i]->Release();
        }
      }
      CoTaskMemFree(activates);
    }

    mf.MFShutdown();
  } else {
    RTC_LOG(LS_WARNING) << "MFT probe: MFStartup failed hr=0x" << std::hex
                        << static_cast<unsigned long>(startup_hr) << std::dec;
  }

  mft_detail::UnloadMfPlatFunctions(&mf);
  RTC_LOG(LS_INFO) << "Windows Media Foundation H.264 hardware encoder "
                   << (found_hw_h264 ? "is available." : "is not available.");
  return found_hw_h264;
}

}  // namespace

MftVideoEncoderFactory::MftVideoEncoderFactory() {
  std::map<std::string, std::string> baseline_params = {
      {"profile-level-id", "42e01f"},
      {"level-asymmetry-allowed", "1"},
      {"packetization-mode", "1"},
  };
  supported_formats_.push_back(SdpVideoFormat("H264", baseline_params));
}

MftVideoEncoderFactory::~MftVideoEncoderFactory() = default;

bool MftVideoEncoderFactory::IsRuntimeAvailable() {
  if (SearchPathW(nullptr, L"mfplat.dll", nullptr, 0, nullptr, nullptr) == 0) {
    return false;
  }
  return mft_detail::HasNonSoftwareDxgiAdapter();
}

bool MftVideoEncoderFactory::IsProbeCompleted() {
  return g_mft_probe_completed.load(std::memory_order_acquire);
}

bool MftVideoEncoderFactory::IsSupported() {
  std::call_once(g_mft_probe_once, [] {
    g_mft_supported = ProbeMftH264HardwareSupport();
    g_mft_probe_completed.store(true, std::memory_order_release);
  });
  return g_mft_supported;
}

std::vector<SdpVideoFormat>
MftVideoEncoderFactory::EffectiveSupportedFormats() const {
  if (!g_mft_probe_completed.load(std::memory_order_acquire)) {
    return supported_formats_;
  }
  if (!g_mft_supported) {
    return {};
  }
  return supported_formats_;
}

std::vector<SdpVideoFormat> MftVideoEncoderFactory::GetSupportedFormats()
    const {
  return EffectiveSupportedFormats();
}

std::vector<SdpVideoFormat> MftVideoEncoderFactory::GetImplementations() const {
  return EffectiveSupportedFormats();
}

std::unique_ptr<VideoEncoder> MftVideoEncoderFactory::Create(
    const Environment& /*env*/,
    const SdpVideoFormat& format) {
  if (!IsSupported()) {
    return nullptr;
  }

  for (const auto& supported_format : EffectiveSupportedFormats()) {
    if (format.IsSameCodec(supported_format)) {
      RTC_LOG(LS_INFO) << "Using Windows Media Foundation HW encoder for H264";
      return std::make_unique<MftH264EncoderImpl>(format);
    }
  }
  return nullptr;
}

}  // namespace webrtc
