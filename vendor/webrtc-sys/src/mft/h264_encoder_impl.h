// RATRIX PATCH (v0.4.11): Windows Media Foundation (MFT) H.264 hardware
// VideoEncoder implementation header.

#ifndef WEBRTC_SYS_MFT_H264_ENCODER_IMPL_H_
#define WEBRTC_SYS_MFT_H264_ENCODER_IMPL_H_

#include <cstdint>
#include <deque>
#include <optional>
#include <vector>

#include "api/video/color_space.h"
#include "api/video/encoded_image.h"
#include "api/video/video_frame.h"
#include "api/video/video_rotation.h"
#include "api/video_codecs/h264_profile_level_id.h"
#include "api/video_codecs/sdp_video_format.h"
#include "api/video_codecs/video_codec.h"
#include "api/video_codecs/video_encoder.h"
#include "common_video/h264/h264_bitstream_parser.h"
#include "mft_annexb_helper.h"
#include "mft_dynload.h"
#include "modules/video_coding/codecs/h264/include/h264.h"

namespace webrtc {

class MftH264EncoderImpl : public VideoEncoder {
 public:
  explicit MftH264EncoderImpl(const SdpVideoFormat& format);
  ~MftH264EncoderImpl() override;

  int32_t InitEncode(const VideoCodec* codec_settings,
                     const Settings& settings) override;

  int32_t RegisterEncodeCompleteCallback(
      EncodedImageCallback* callback) override;

  int32_t Release() override;

  int32_t Encode(const VideoFrame& frame,
                 const std::vector<VideoFrameType>* frame_types) override;

  void SetRates(const RateControlParameters& parameters) override;

  EncoderInfo GetEncoderInfo() const override;

 private:
  struct PendingFrameMeta {
    int64_t sample_time_hns = 0;
    uint32_t rtp_timestamp = 0;
    int64_t ntp_time_ms = 0;
    int64_t capture_time_ms = 0;
    VideoRotation rotation = kVideoRotation_0;
    std::optional<ColorSpace> color_space;
  };

  enum class DrainStatus {
    kProducedOutput,
    kNeedMoreInput,
    kFatalError,
  };

  bool TryInitializeActivate(IMFActivate* activate);
  bool SetupD3D11Manager(IMFTransform* transform);
  bool ConfigureMediaTypes(IMFTransform* transform);
  void ConfigureCodecApi(ICodecAPI* codec_api);
  void CacheSequenceHeaderFromOutputType();

  int32_t EncodeAsync(IMFSample* input_sample, const PendingFrameMeta& meta);
  int32_t EncodeSync(IMFSample* input_sample, const PendingFrameMeta& meta);
  DrainStatus DrainOneOutput(const PendingFrameMeta& fallback_meta,
                             bool* more_output_available = nullptr);
  bool HandleOutputStreamChange();
  void DeliverEncodedPacket(std::vector<uint8_t>& packet,
                            const PendingFrameMeta& meta,
                            bool clean_point_hint);
  PendingFrameMeta PopMetaForTimestamp(int64_t sample_time_hns,
                                       bool has_sample_time,
                                       const PendingFrameMeta& fallback);

  void ReleaseMftCandidateState();

  const SdpVideoFormat format_;
  H264PacketizationMode packetization_mode_ =
      H264PacketizationMode::NonInterleaved;
  H264Profile profile_ = H264Profile::kProfileConstrainedBaseline;
  H264Level level_ = H264Level::kLevel3_1;

  EncodedImageCallback* encoded_image_callback_ = nullptr;
  EncodedImage encoded_image_;
  H264BitstreamParser h264_bitstream_parser_;
  mft_detail::MftAnnexBSpsPpsCache annexb_cache_;

  mft_detail::MfPlatFunctions mf_;
  bool mf_started_ = false;

  HMODULE d3d11_module_ = nullptr;
  mft_detail::ScopedComPtr<ID3D11Device> d3d11_device_;
  mft_detail::ScopedComPtr<ID3D11DeviceContext> d3d11_context_;
  mft_detail::ScopedComPtr<IMFDXGIDeviceManager> dxgi_device_manager_;

  mft_detail::ScopedComPtr<IMFActivate> active_activate_;
  mft_detail::ScopedComPtr<IMFTransform> transform_;
  mft_detail::ScopedComPtr<IMFMediaEventGenerator> event_gen_;
  mft_detail::ScopedComPtr<ICodecAPI> codec_api_;

  DWORD input_stream_id_ = 0;
  DWORD output_stream_id_ = 0;
  MFT_OUTPUT_STREAM_INFO output_stream_info_ = {};
  bool is_async_ = false;
  int pending_need_input_ = 0;

  uint32_t width_ = 0;
  uint32_t height_ = 0;
  uint32_t fps_ = 30;
  uint32_t target_bps_ = 1000000;
  bool sending_ = true;
  bool key_frame_request_ = false;
  int64_t next_sample_time_hns_ = 0;
  std::deque<PendingFrameMeta> pending_frames_;
};

}  // namespace webrtc

#endif  // WEBRTC_SYS_MFT_H264_ENCODER_IMPL_H_
