#ifndef WEBRTC_NVIDIA_H265_ENCODER_IMPL_H_
#define WEBRTC_NVIDIA_H265_ENCODER_IMPL_H_

#include <cuda.h>

#include <memory>
#include <vector>

#include "NvEncoder/NvEncoder.h"
#include "NvEncoder/NvEncoderCuda.h"

#include "absl/container/inlined_vector.h"
#include "api/environment/environment.h"
#include "api/video_codecs/sdp_video_format.h"
#include "api/transport/rtp/dependency_descriptor.h"
#include "api/video/i420_buffer.h"
#include "api/video/video_codec_constants.h"
#include "api/video_codecs/scalability_mode.h"
#include "api/video_codecs/video_encoder.h"

namespace livekit_ffi {
class CudaContext;
}

namespace webrtc {

class NvidiaH265EncoderImpl : public VideoEncoder {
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
  NvidiaH265EncoderImpl(const webrtc::Environment& env,
                        CUmemorytype memory_type,
                        NV_ENC_BUFFER_FORMAT nv_format,
                        const SdpVideoFormat& format);
  ~NvidiaH265EncoderImpl() override;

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

  LayerConfig configuration_;
  EncodedImage encoded_image_;
  VideoCodec codec_;
  void ReportInit();
  void ReportError();
  bool has_reported_init_ = false;
  bool has_reported_error_ = false;
  bool suspended_ = false;
  const SdpVideoFormat format_;
  bool current_encoding_is_keyframe_ = false;
};

}  // namespace webrtc

#endif  // WEBRTC_NVIDIA_H265_ENCODER_IMPL_H_


