// RATRIX PATCH (v0.4.11): Windows Media Foundation (MFT) H.264 hardware
// VideoEncoderFactory with P08-safe lazy runtime detection.

#ifndef WEBRTC_SYS_MFT_ENCODER_FACTORY_H_
#define WEBRTC_SYS_MFT_ENCODER_FACTORY_H_

#include <memory>
#include <vector>

#include "api/environment/environment.h"
#include "api/video_codecs/sdp_video_format.h"
#include "api/video_codecs/video_encoder.h"
#include "api/video_codecs/video_encoder_factory.h"

namespace webrtc {

class MftVideoEncoderFactory : public VideoEncoderFactory {
 public:
  MftVideoEncoderFactory();
  ~MftVideoEncoderFactory() override;

  // Cheap P08-safe check: confirms mfplat.dll is on the search path and a
  // non-software DXGI adapter is present. Never calls MFStartup, MFTEnumEx,
  // ActivateObject, or D3D11CreateDevice.
  static bool IsRuntimeAvailable();

  // True once IsSupported() has completed its cached MFTEnumEx hardware probe.
  static bool IsProbeCompleted();

  // Cached (std::call_once) probe: loads mfplat.dll, runs MFStartup(LITE) ->
  // MFTEnumEx(HARDWARE | SORTANDFILTER) for H.264, verifies at least one
  // IMFActivate carries a non-empty MFT_ENUM_HARDWARE_URL_Attribute, releases
  // all activates, and calls MFShutdown() immediately.
  static bool IsSupported();

  std::unique_ptr<VideoEncoder> Create(const Environment& env,
                                       const SdpVideoFormat& format) override;

  std::vector<SdpVideoFormat> GetSupportedFormats() const override;

  std::vector<SdpVideoFormat> GetImplementations() const override;

  std::unique_ptr<EncoderSelectorInterface> GetEncoderSelector()
      const override {
    return nullptr;
  }

 private:
  std::vector<SdpVideoFormat> EffectiveSupportedFormats() const;

  std::vector<SdpVideoFormat> supported_formats_;
};

}  // namespace webrtc

#endif  // WEBRTC_SYS_MFT_ENCODER_FACTORY_H_
