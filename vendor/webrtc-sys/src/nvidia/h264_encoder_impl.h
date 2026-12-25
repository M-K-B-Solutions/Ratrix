#ifndef WEBRTC_NVIDIA_H264_ENCODER_IMPL_H_
#define WEBRTC_NVIDIA_H264_ENCODER_IMPL_H_

#include <cuda.h>

#include <memory>
#include <vector>

#include "NvEncoder/NvEncoder.h"
#include "NvEncoder/NvEncoderCuda.h"

#include "absl/container/inlined_vector.h"
#include "api/transport/rtp/dependency_descriptor.h"
#include "api/video/i420_buffer.h"
#include "api/video/video_codec_constants.h"
#include "api/video_codecs/scalability_mode.h"
#include "api/video_codecs/video_encoder.h"
#include "common_video/h264/h264_bitstream_parser.h"
#include "modules/video_coding/codecs/h264/include/h264.h"
#include "modules/video_coding/svc/scalable_video_controller.h"
#include "modules/video_coding/utility/quality_scaler.h"

namespace livekit_ffi {
class CudaContext;
}

namespace webrtc {

class NvidiaH264EncoderImpl : public VideoEncoder {
 public:
  struct LayerConfig {
    int simulcast_idx = 0;
    int width = -1;
    int height = -1;
    bool sending = true;
    bool key_frame_request = false;
    float max_frame_rate = 0;
    uint32_t target_bps = 0;
    uint32_t max_bps = 0;
    bool frame_dropping_on = false;
    int key_frame_interval = 0;
    int num_temporal_layers = 1;

    void SetStreamState(bool send_stream);
  };

 public:
  NvidiaH264EncoderImpl(const webrtc::Environment& env,
                           CUmemorytype memory_type,
                           NV_ENC_BUFFER_FORMAT nv_format,
                           const SdpVideoFormat& format);
  ~NvidiaH264EncoderImpl() override;

  int32_t InitEncode(const VideoCodec* codec_settings,
                     const Settings& settings) override;

  int32_t RegisterEncodeCompleteCallback(
      EncodedImageCallback* callback) override;

  int32_t Release() override;

  int32_t Encode(const VideoFrame& frame,
                 const std::vector<VideoFrameType>* frame_types) override;

  void SetRates(const RateControlParameters& rc_parameters) override;

  EncoderInfo GetEncoderInfo() const override;

 private:
  int32_t ProcessEncodedFrame(std::vector<uint8_t>& packet,
                              const ::webrtc::VideoFrame& inputFrame);
  // RATRIX PATCH (v0.4.6): SetRates() body. Returns false only when the live
  // NVENC session could not be reconfigured (uninitialized encoder, CUDA
  // context failure or NVENCException); a zero target bitrate pauses the
  // stream, suspends GPU/NVENC resources, and still returns true.
  bool ApplyRates(const RateControlParameters& parameters);
  // RATRIX PATCH (v0.4.9): release NVENC/CUDA resources when WebRTC keeps
  // the encoder alive at target_bps == 0 after remove_track(), and lazily
  // recreate them if bitrate becomes non-zero again.
  int32_t CreateAndConfigureEncoder();
  void SuspendGpuResources();
  bool ResumeGpuResources();
 private:
  const webrtc::Environment& env_;
  EncodedImageCallback* encoded_image_callback_ = nullptr;

  std::unique_ptr<NvEncoder> encoder_;
  livekit_ffi::CudaContext* cuda_context_ = nullptr;
  CUcontext cu_context_ = nullptr;
  CUmemorytype cu_memory_type_;
  CUarray cu_scaled_array_;
  NV_ENC_BUFFER_FORMAT nv_format_;
  NV_ENC_INITIALIZE_PARAMS nv_initialize_params_;
  NV_ENC_CONFIG nv_encode_config_;
  // RATRIX PATCH (v0.4.6): derived from profile_ in the constructor (was
  // left uninitialized and copied into NV_ENC_CONFIG::profileGUID).
  GUID nv_profile_guid_ = NV_ENC_H264_PROFILE_BASELINE_GUID;
  NV_ENC_LEVEL nv_enc_level_;

  LayerConfig configuration_;
  EncodedImage encoded_image_;
  H264PacketizationMode packetization_mode_;
  VideoCodec codec_;
  void ReportInit();
  void ReportError();
  bool has_reported_init_ = false;
  bool has_reported_error_ = false;
  bool suspended_ = false;
  webrtc::H264BitstreamParser h264_bitstream_parser_;
  const SdpVideoFormat format_;
  H264Profile profile_ = H264Profile::kProfileConstrainedBaseline;
  H264Level level_ = H264Level::kLevel1_b;
};

}  // namespace webrtc

#endif  // WEBRTC_NVIDIA_H264_ENCODER_IMPL_H_
