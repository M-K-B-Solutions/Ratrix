#include "h264_encoder_impl.h"

#include <algorithm>
#include <cmath>
#include <limits>
#include <string>

#include "i420_buffer_cuda.h"
#include "cuda_context.h"
#include "absl/strings/match.h"
#include "absl/types/optional.h"
#include "api/video/video_codec_constants.h"
#include "api/video_codecs/scalability_mode.h"
#include <common_video/h264/h264_common.h>
#include "common_video/libyuv/include/webrtc_libyuv.h"
#include "modules/video_coding/include/video_codec_interface.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "modules/video_coding/svc/create_scalability_structure.h"
#include "modules/video_coding/utility/simulcast_rate_allocator.h"
#include "modules/video_coding/utility/simulcast_utility.h"
#include "rtc_base/checks.h"
#include "rtc_base/logging.h"
#include "rtc_base/time_utils.h"
#include "system_wrappers/include/metrics.h"
#include "third_party/libyuv/include/libyuv/convert.h"
#include "third_party/libyuv/include/libyuv/scale.h"

namespace webrtc {

// Used by histograms. Values of entries should not be changed.
enum H264EncoderImplEvent {
  kH264EncoderEventInit = 0,
  kH264EncoderEventError = 1,
  kH264EncoderEventMax = 16,
};


NV_ENC_LEVEL H264LevelToNvEncLevel(webrtc::H264Level level) {
  switch (level) {
    case H264Level::kLevel1_b:
      return NV_ENC_LEVEL_H264_1b;
    case H264Level::kLevel1:
      return NV_ENC_LEVEL_H264_1;
    case H264Level::kLevel1_1:
      return NV_ENC_LEVEL_H264_11;
    case H264Level::kLevel1_2:
      return NV_ENC_LEVEL_H264_12;
    case H264Level::kLevel1_3:
      return NV_ENC_LEVEL_H264_13;
    case H264Level::kLevel2:
      return NV_ENC_LEVEL_H264_2;
    case H264Level::kLevel2_1:
      return NV_ENC_LEVEL_H264_21;
    case H264Level::kLevel2_2:
      return NV_ENC_LEVEL_H264_22;
    case H264Level::kLevel3:
      return NV_ENC_LEVEL_H264_3;
    case H264Level::kLevel3_1:
      return NV_ENC_LEVEL_H264_31;
    case H264Level::kLevel3_2:
      return NV_ENC_LEVEL_H264_32;
    case H264Level::kLevel4:
      return NV_ENC_LEVEL_H264_4;
    case H264Level::kLevel4_1:
      return NV_ENC_LEVEL_H264_41;
    case H264Level::kLevel4_2:
      return NV_ENC_LEVEL_H264_42;
    case H264Level::kLevel5:
      return NV_ENC_LEVEL_H264_5;
    case H264Level::kLevel5_1:
      return NV_ENC_LEVEL_H264_51;
    case H264Level::kLevel5_2:
      return NV_ENC_LEVEL_H264_52;
  }
  return NV_ENC_LEVEL_AUTOSELECT;  // Default value.
}

namespace {

// RATRIX PATCH (v0.4.6): CBR VBV depth in frames. 5 frames let a single
// complex frame (IDR, scene cut, scrolling screenshare) burst to several
// times the per-frame budget; WebRTC's media-opt frame dropper then reacted
// to the overshoot by dropping input frames (FPS collapse). A 2-frame VBV
// forces NVENC to absorb the spike through QP instead.
constexpr uint32_t kNvencVbvBufferFrames = 2;

// RATRIX PATCH (v0.4.6): standard WebRTC H.264 QP thresholds (same values as
// the OpenH264 H264EncoderImpl) for QualityScaler-driven resolution
// adaptation. `encoded_image_.qp_` is parsed from every slice in
// ProcessEncodedFrame().
constexpr int kLowH264QpThreshold = 24;
constexpr int kHighH264QpThreshold = 37;

// RATRIX PATCH (v0.4.6): VBV size in bits for `vbv_frames` frames at
// `average_bitrate_bps` / `frame_rate`, in 64-bit math, clamped to uint32_t
// and with `frame_rate >= 1`.
uint32_t ComputeVbvBufferSizeBits(uint32_t average_bitrate_bps,
                                  uint32_t frame_rate,
                                  uint32_t vbv_frames) {
  const uint64_t fps = std::max<uint32_t>(frame_rate, 1);
  const uint64_t vbv_bits =
      static_cast<uint64_t>(average_bitrate_bps) * vbv_frames / fps;
  return static_cast<uint32_t>(std::min<uint64_t>(
      vbv_bits, std::numeric_limits<uint32_t>::max()));
}

// RATRIX PATCH (v0.4.6): NVENC profile for the negotiated H.264 profile.
// Unknown/unsupported profiles (High 4:4:4 Predictive cannot be produced from
// the 4:2:0 input buffers) fall back to Baseline, the profile this factory
// advertises (42e01f).
GUID H264ProfileToNvEncProfileGuid(H264Profile profile) {
  switch (profile) {
    case H264Profile::kProfileConstrainedBaseline:
    case H264Profile::kProfileBaseline:
      return NV_ENC_H264_PROFILE_BASELINE_GUID;
    case H264Profile::kProfileMain:
      return NV_ENC_H264_PROFILE_MAIN_GUID;
    case H264Profile::kProfileConstrainedHigh:
    case H264Profile::kProfileHigh:
      return NV_ENC_H264_PROFILE_HIGH_GUID;
    case H264Profile::kProfilePredictiveHigh444:
      break;
  }
  return NV_ENC_H264_PROFILE_BASELINE_GUID;
}

}  // namespace


NvidiaH264EncoderImpl::NvidiaH264EncoderImpl(
    const webrtc::Environment& env,
    CUmemorytype memory_type,
    NV_ENC_BUFFER_FORMAT nv_format,
    const SdpVideoFormat& format)
    : env_(env),
      encoder_(nullptr),
      cuda_context_(nullptr),
      cu_context_(nullptr),
      cu_memory_type_(memory_type),
      cu_scaled_array_(nullptr),
      nv_format_(nv_format),
      packetization_mode_(
          H264EncoderSettings::Parse(format).packetization_mode),
      format_(format) {
  // RATRIX PATCH (v0.4.6): `profile-level-id` is optional in an
  // SdpVideoFormat; `.at()` threw std::out_of_range when it was absent.
  // Missing or unparsable values keep the ConstrainedBaseline defaults.
  const auto profile_level_id_it = format_.parameters.find("profile-level-id");
  if (profile_level_id_it != format_.parameters.end()) {
    std::optional<webrtc::H264ProfileLevelId> profile_level_id =
        webrtc::ParseH264ProfileLevelId(profile_level_id_it->second.c_str());
    if (profile_level_id.has_value()) {
      profile_ = profile_level_id->profile;
      level_ = profile_level_id->level;
    }
  }

  // RATRIX PATCH (v0.4.6): nv_profile_guid_ was never assigned, so
  // InitEncode() copied an indeterminate GUID into profileGUID.
  nv_profile_guid_ = H264ProfileToNvEncProfileGuid(profile_);

  nv_enc_level_ = NV_ENC_LEVEL_AUTOSELECT;
  if (level_ != H264Level::kLevel1_b) {
    // Convert H264Level to NV_ENC_LEVEL.
    nv_enc_level_ = webrtc::H264LevelToNvEncLevel(level_);
  }

  RTC_CHECK_NE(cu_memory_type_, CU_MEMORYTYPE_HOST);
}

NvidiaH264EncoderImpl::~NvidiaH264EncoderImpl() {
  Release();
}

void NvidiaH264EncoderImpl::ReportInit() {
  if (has_reported_init_)
    return;
  RTC_HISTOGRAM_ENUMERATION("WebRTC.Video.H264EncoderImpl.Event",
                            kH264EncoderEventInit, kH264EncoderEventMax);
  has_reported_init_ = true;
}

void NvidiaH264EncoderImpl::ReportError() {
  if (has_reported_error_)
    return;
  RTC_HISTOGRAM_ENUMERATION("WebRTC.Video.H264EncoderImpl.Event",
                            kH264EncoderEventError, kH264EncoderEventMax);
  has_reported_error_ = true;
}

int32_t NvidiaH264EncoderImpl::InitEncode(
    const VideoCodec* inst,
    const VideoEncoder::Settings& settings) {
  if (!inst || inst->codecType != kVideoCodecH264) {
    ReportError();
    return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
  }
  if (inst->maxFramerate == 0) {
    ReportError();
    return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
  }
  if (inst->width < 1 || inst->height < 1) {
    ReportError();
    return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
  }

  int32_t release_ret = Release();
  if (release_ret != WEBRTC_VIDEO_CODEC_OK) {
    ReportError();
    return release_ret;
  }

  // RATRIX PATCH (v0.4.1): each encoder instance owns a CudaContext
  // reference from InitEncode() until Release() (or SuspendGpuResources()).
  codec_ = *inst;

  // Code expects simulcastStream resolutions to be correct, make sure they are
  // filled even when there are no simulcast layers.
  if (codec_.numberOfSimulcastStreams == 0) {
    codec_.simulcastStream[0].width = codec_.width;
    codec_.simulcastStream[0].height = codec_.height;
  }

  configuration_.sending = false;
  configuration_.frame_dropping_on = codec_.GetFrameDropEnabled();
  configuration_.key_frame_interval = codec_.H264()->keyFrameInterval;

  configuration_.width = codec_.width;
  configuration_.height = codec_.height;

  configuration_.max_frame_rate = codec_.maxFramerate;
  configuration_.target_bps = codec_.startBitrate * 1000;
  configuration_.max_bps = codec_.maxBitrate * 1000;

  int32_t create_ret = CreateAndConfigureEncoder();
  if (create_ret != WEBRTC_VIDEO_CODEC_OK) {
    ReportError();
    Release();
    return create_ret;
  }

  RTC_LOG(LS_INFO) << "NVIDIA H264 NVENC initialized: "
                   << codec_.width << "x" << codec_.height
                   << " @ " << codec_.maxFramerate << "fps, target_bps="
                   << configuration_.target_bps;

  SimulcastRateAllocator init_allocator(env_, codec_);
  VideoBitrateAllocation allocation =
      init_allocator.Allocate(VideoBitrateAllocationParameters(
          DataRate::KilobitsPerSec(codec_.startBitrate), codec_.maxFramerate));
  // RATRIX PATCH (v0.4.6): a failed initial rate configuration used to leave
  // configuration_.sending == false with InitEncode() reporting success, so
  // every Encode() returned NO_OUTPUT until a later SetRates() happened to
  // succeed. Fail the init instead so WebRTC sees the failure and can switch
  // encoders, rather than keeping a silently non-sending one.
  if (!ApplyRates(RateControlParameters(allocation, codec_.maxFramerate))) {
    RTC_LOG(LS_ERROR) << "NVIDIA H264 NVENC: initial rate configuration "
                         "failed.";
    ReportError();
    Release();
    return WEBRTC_VIDEO_CODEC_ERROR;
  }
  return WEBRTC_VIDEO_CODEC_OK;
}

int32_t NvidiaH264EncoderImpl::CreateAndConfigureEncoder() {
  if (!cuda_context_) {
    auto* ctx = livekit_ffi::CudaContext::GetInstance();
    if (!ctx->Initialize()) {
      RTC_LOG(LS_ERROR) << "Failed to initialize CUDA context.";
      return WEBRTC_VIDEO_CODEC_ENCODER_FAILURE;
    }
    cuda_context_ = ctx;
    cu_context_ = cuda_context_->GetContext();
  }

  // Initialize encoded image. Default buffer size: size of unencoded data.
  const size_t new_capacity =
      CalcBufferSize(VideoType::kI420, codec_.width, codec_.height);
  encoded_image_.SetEncodedData(EncodedImageBuffer::Create(new_capacity));
  encoded_image_._encodedWidth = codec_.width;
  encoded_image_._encodedHeight = codec_.height;
  encoded_image_.set_size(0);

  const CUresult result = cuCtxSetCurrent(cu_context_);
  if (result != CUDA_SUCCESS) {
    return WEBRTC_VIDEO_CODEC_ENCODER_FAILURE;
  }

  // Some NVIDIA GPUs have a limited Encode Session count.
  // We can't get the Session count, so catching NvEncThrow to avoid the crash.
  // refer:
  // https://developer.nvidia.com/video-encode-and-decode-gpu-support-matrix-new
  try {
    if (cu_memory_type_ == CU_MEMORYTYPE_DEVICE) {
      encoder_ = std::make_unique<NvEncoderCuda>(cu_context_, codec_.width,
                                                 codec_.height, nv_format_, 0);
    } else {
      RTC_DCHECK_NOTREACHED();
    }
  } catch (const NVENCException& e) {
    // todo: If Encoder initialization fails, need to notify for Managed side.
    RTC_LOG(LS_ERROR) << "Failed Initialize NvEncoder " << e.what();
    return WEBRTC_VIDEO_CODEC_ERROR;
  }

  nv_initialize_params_.version = NV_ENC_INITIALIZE_PARAMS_VER;
  nv_encode_config_.version = NV_ENC_CONFIG_VER;
  nv_initialize_params_.encodeConfig = &nv_encode_config_;

  GUID encodeGuid = NV_ENC_CODEC_H264_GUID;
  GUID presetGuid = NV_ENC_PRESET_P4_GUID;

  encoder_->CreateDefaultEncoderParams(&nv_initialize_params_, encodeGuid,
                                       presetGuid,
                                       NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY);

  nv_initialize_params_.frameRateNum = std::max<uint32_t>(
      1, static_cast<uint32_t>(std::round(configuration_.max_frame_rate)));
  nv_initialize_params_.frameRateDen = 1;
  nv_initialize_params_.bufferFormat = nv_format_;

  nv_encode_config_.profileGUID = nv_profile_guid_;
  nv_encode_config_.gopLength = NVENC_INFINITE_GOPLENGTH;
  nv_encode_config_.frameIntervalP = 1;
  nv_encode_config_.encodeCodecConfig.h264Config.level = nv_enc_level_;
  nv_encode_config_.encodeCodecConfig.h264Config.idrPeriod =
      NVENC_INFINITE_GOPLENGTH;
  nv_encode_config_.rcParams.version = NV_ENC_RC_PARAMS_VER;
  nv_encode_config_.rcParams.rateControlMode = NV_ENC_PARAMS_RC_CBR;
  nv_encode_config_.rcParams.averageBitRate = configuration_.target_bps;
  // RATRIX PATCH (v0.4.6): 2-frame CBR VBV (was 5 frames, computed in
  // 32-bit math) so bitrate spikes are absorbed by QP rather than by WebRTC
  // dropping whole frames. frameRateDen is 1, frameRateNum is >= 1.
  nv_encode_config_.rcParams.vbvBufferSize = ComputeVbvBufferSizeBits(
      nv_encode_config_.rcParams.averageBitRate,
      nv_initialize_params_.frameRateNum /
          std::max<uint32_t>(nv_initialize_params_.frameRateDen, 1),
      kNvencVbvBufferFrames);
  nv_encode_config_.rcParams.vbvInitialDelay =
      nv_encode_config_.rcParams.vbvBufferSize;
  // RATRIX PATCH (v0.4.6): no reordering delay (num_reorder_frames=0, valid
  // with frameIntervalP=1 / no B-frames) and spatial AQ so CBR redistributes
  // bits inside the frame instead of overshooting on detailed content. Both
  // are NV_ENC_RC_PARAMS bitfields usable with NV_ENC_PARAMS_RC_CBR.
  nv_encode_config_.rcParams.zeroReorderDelay = 1;
  nv_encode_config_.rcParams.enableAQ = 1;

  try {
    encoder_->CreateEncoder(&nv_initialize_params_);
  } catch (const NVENCException& e) {
    RTC_LOG(LS_ERROR) << "Failed Initialize NvEncoder " << e.what();
    return WEBRTC_VIDEO_CODEC_ERROR;
  }
  return WEBRTC_VIDEO_CODEC_OK;
}

void NvidiaH264EncoderImpl::SuspendGpuResources() {
  if (!encoder_ && !cu_scaled_array_ && !cuda_context_) {
    suspended_ = true;
    return;
  }
  if (cu_context_ != nullptr) {
    cuCtxSetCurrent(cu_context_);
  }
  if (encoder_) {
    encoder_->DestroyEncoder();
    encoder_.reset();
  }
  if (cu_scaled_array_) {
    cuArrayDestroy(cu_scaled_array_);
    cu_scaled_array_ = nullptr;
  }
  encoded_image_.ClearEncodedData();
  if (cuda_context_) {
    RTC_LOG(LS_INFO) << "NvidiaH264EncoderImpl::SuspendGpuResources: releasing "
                        "NVENC session and CUDA context ref at target_bps=0.";
    cuda_context_->Shutdown();
    cuda_context_ = nullptr;
    cu_context_ = nullptr;
  }
  suspended_ = true;
  configuration_.key_frame_request = true;
}

bool NvidiaH264EncoderImpl::ResumeGpuResources() {
  if (CreateAndConfigureEncoder() != WEBRTC_VIDEO_CODEC_OK) {
    ReportError();
    Release();
    return false;
  }
  suspended_ = false;
  configuration_.key_frame_request = true;
  RTC_LOG(LS_INFO) << "NvidiaH264EncoderImpl::ResumeGpuResources: recreated "
                      "NVENC session "
                   << codec_.width << "x" << codec_.height
                   << " @ " << configuration_.max_frame_rate
                   << "fps, target_bps=" << configuration_.target_bps;
  return true;
}

int32_t NvidiaH264EncoderImpl::RegisterEncodeCompleteCallback(
    EncodedImageCallback* callback) {
  encoded_image_callback_ = callback;
  return WEBRTC_VIDEO_CODEC_OK;
}

int32_t NvidiaH264EncoderImpl::Release() {
  // RATRIX PATCH (v0.4.1): destroy every CUDA/NVENC object while the CUDA
  // context is still alive, then release this instance's CudaContext ref.
  suspended_ = false;
  if (cu_context_ != nullptr) {
    cuCtxSetCurrent(cu_context_);
  }
  if (encoder_) {
    encoder_->DestroyEncoder();
    encoder_ = nullptr;
  }
  if (cu_scaled_array_) {
    cuArrayDestroy(cu_scaled_array_);
    cu_scaled_array_ = nullptr;
  }
  encoded_image_.ClearEncodedData();
  if (cuda_context_) {
    RTC_LOG(LS_INFO) << "NvidiaH264EncoderImpl::Release: releasing CUDA "
                        "context ref.";
    cuda_context_->Shutdown();
    cuda_context_ = nullptr;
    cu_context_ = nullptr;
  }
  return WEBRTC_VIDEO_CODEC_OK;
}

int32_t NvidiaH264EncoderImpl::Encode(
    const VideoFrame& input_frame,
    const std::vector<VideoFrameType>* frame_types) {
  if (!encoder_) {
    if (suspended_ && !configuration_.sending) {
      return WEBRTC_VIDEO_CODEC_NO_OUTPUT;
    }
    ReportError();
    return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
  }
  if (!encoded_image_callback_) {
    RTC_LOG(LS_WARNING)
        << "InitEncode() has been called, but a callback function "
           "has not been set with RegisterEncodeCompleteCallback()";
    ReportError();
    return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
  }

  webrtc::scoped_refptr<I420BufferInterface> frame_buffer =
      input_frame.video_frame_buffer()->ToI420();
  if (!frame_buffer) {
    RTC_LOG(LS_ERROR) << "Failed to convert "
                      << VideoFrameBufferTypeToString(
                             input_frame.video_frame_buffer()->type())
                      << " image to I420. Can't encode frame.";
    return WEBRTC_VIDEO_CODEC_ENCODER_FAILURE;
  }
  RTC_CHECK(frame_buffer->type() == VideoFrameBuffer::Type::kI420);

  bool is_keyframe_needed = false;
  if (configuration_.key_frame_request && configuration_.sending) {
    is_keyframe_needed = true;
  }

  // RATRIX PATCH (v0.4.6): an empty frame_types vector was indexed with [0].
  const bool has_frame_types = frame_types != nullptr && !frame_types->empty();
  bool send_key_frame =
      is_keyframe_needed ||
      (has_frame_types && (*frame_types)[0] == VideoFrameType::kVideoFrameKey);
  if (send_key_frame) {
    is_keyframe_needed = true;
    configuration_.key_frame_request = false;
  }

  RTC_DCHECK_EQ(configuration_.width, frame_buffer->width());
  RTC_DCHECK_EQ(configuration_.height, frame_buffer->height());

  if (!configuration_.sending) {
    return WEBRTC_VIDEO_CODEC_NO_OUTPUT;
  }

  if (has_frame_types) {
    // Skip frame?
    if ((*frame_types)[0] == VideoFrameType::kEmptyFrame) {
      return WEBRTC_VIDEO_CODEC_NO_OUTPUT;
    }
  }

  try {
    const NvEncInputFrame* nv_enc_input_frame = encoder_->GetNextInputFrame();

    if (cu_memory_type_ == CU_MEMORYTYPE_DEVICE) {
      CopyI420BufferToDeviceFrame(cu_context_, *frame_buffer,
                                  *nv_enc_input_frame);
    }

    NV_ENC_PIC_PARAMS pic_params = NV_ENC_PIC_PARAMS();
    pic_params.version = NV_ENC_PIC_PARAMS_VER;
    pic_params.encodePicFlags = 0;
    if (is_keyframe_needed) {
      pic_params.encodePicFlags = NV_ENC_PIC_FLAG_FORCEINTRA |
                                  NV_ENC_PIC_FLAG_FORCEIDR |
                                  NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
      configuration_.key_frame_request = false;
    }

    std::vector<std::vector<uint8_t>> bit_stream;
    encoder_->EncodeFrame(bit_stream, &pic_params);

    for (std::vector<uint8_t>& packet : bit_stream) {
      int32_t result = ProcessEncodedFrame(packet, input_frame);
      if (result != WEBRTC_VIDEO_CODEC_OK) {
        return result;
      }
    }
  } catch (const NVENCException& e) {
    // RATRIX PATCH (v0.4.6): NvEncoder::EncodeFrame() now unmaps the input
    // buffer(s) it mapped before rethrowing, so the session stays usable.
    // Drop only this frame (ERROR instead of ENCODER_FAILURE, on which
    // WebRTC's VideoStreamEncoder requests an encoder switch away from NVENC)
    // and force an IDR on the next frame in case NVENC advanced its
    // reference state for a frame we never sent.
    RTC_LOG(LS_ERROR) << "Failed EncodeFrame NvEncoder " << e.what();
    configuration_.key_frame_request = true;
    return WEBRTC_VIDEO_CODEC_ERROR;
  }

  return WEBRTC_VIDEO_CODEC_OK;
}

int32_t NvidiaH264EncoderImpl::ProcessEncodedFrame(
    std::vector<uint8_t>& packet,
    const ::webrtc::VideoFrame& inputFrame) {
  encoded_image_._encodedWidth = encoder_->GetEncodeWidth();
  encoded_image_._encodedHeight = encoder_->GetEncodeHeight();
  encoded_image_.SetRtpTimestamp(inputFrame.rtp_timestamp());
  encoded_image_.SetSimulcastIndex(0);
  encoded_image_.ntp_time_ms_ = inputFrame.ntp_time_ms();
  encoded_image_.capture_time_ms_ = inputFrame.render_time_ms();
  encoded_image_.rotation_ = inputFrame.rotation();
  encoded_image_.content_type_ = VideoContentType::UNSPECIFIED;
  encoded_image_.timing_.flags = VideoSendTiming::kInvalid;
  encoded_image_._frameType = VideoFrameType::kVideoFrameDelta;
  encoded_image_.SetColorSpace(inputFrame.color_space());
  std::vector<H264::NaluIndex> naluIndices = H264::FindNaluIndices(packet);
  for (uint32_t i = 0; i < naluIndices.size(); i++) {
    const H264::NaluType naluType =
        H264::ParseNaluType(packet[naluIndices[i].payload_start_offset]);
    if (naluType == H264::kIdr) {
      encoded_image_._frameType = VideoFrameType::kVideoFrameKey;
      break;
    }
  }

  encoded_image_.SetEncodedData(
      EncodedImageBuffer::Create(packet.data(), packet.size()));
  encoded_image_.set_size(packet.size());

  h264_bitstream_parser_.ParseBitstream(encoded_image_);
  encoded_image_.qp_ = h264_bitstream_parser_.GetLastSliceQp().value_or(-1);

  CodecSpecificInfo codecInfo;
  codecInfo.codecType = kVideoCodecH264;
  codecInfo.codecSpecific.H264.packetization_mode =
      H264PacketizationMode::NonInterleaved;

  const auto result =
      encoded_image_callback_->OnEncodedImage(encoded_image_, &codecInfo);
  // The frame has already been delivered, so a failed send (for example, a
  // simulcast layer paused by dynacast) must not be reported as an encode
  // error: SimulcastEncoderAdapter would drop an RTP timestamp that its
  // callback has already consumed.
  if (result.error != EncodedImageCallback::Result::OK) {
    RTC_LOG(LS_WARNING) << "Encode m_encodedCompleteCallback failed "
                        << result.error;
  }
  return WEBRTC_VIDEO_CODEC_OK;
}

VideoEncoder::EncoderInfo NvidiaH264EncoderImpl::GetEncoderInfo() const {
  EncoderInfo info;
  info.supports_native_handle = false;
  info.implementation_name = "NVIDIA H264 Encoder";
  // RATRIX PATCH (v0.4.6): enable QP-based quality scaling (was kOff, which
  // left frame dropping as WebRTC's only lever under congestion) and keep
  // every downscaled resolution even, as required by the 4:2:0 NVENC input.
  info.scaling_settings = VideoEncoder::ScalingSettings(kLowH264QpThreshold,
                                                        kHighH264QpThreshold);
  info.requested_resolution_alignment = 2;
  // RATRIX PATCH (v0.4.6): stays false (explicitly). Even with a 2-frame CBR
  // VBV, NVENC can overshoot on forced IDRs and scene cuts, and this flag
  // would disable WebRTC's media-opt frame dropper that guards against delay
  // build-up. Only flip it after measuring overshoot-free output.
  info.has_trusted_rate_controller = false;
  info.is_hardware_accelerated = true;
  info.supports_simulcast = false;
  info.preferred_pixel_formats = {VideoFrameBuffer::Type::kI420};
  return info;
}

void NvidiaH264EncoderImpl::SetRates(
    const RateControlParameters& parameters) {
  ApplyRates(parameters);
}

bool NvidiaH264EncoderImpl::ApplyRates(
    const RateControlParameters& parameters) {
  if (!encoder_ && !suspended_) {
    RTC_LOG(LS_WARNING) << "SetRates() while uninitialized.";
    return false;
  }

  // Handle target_bps == 0 before cuCtxSetCurrent so repeated pauses on an
  // already-suspended encoder (cu_context_ == nullptr) succeed idempotently.
  const uint32_t target_bps = parameters.bitrate.get_sum_bps();
  if (target_bps == 0) {
    configuration_.SetStreamState(false);
    SuspendGpuResources();
    return true;
  }

  // RATRIX PATCH (v0.4.6): a non-positive/non-finite framerate used to drop
  // the whole rate update (including the new bitrate). Fall back to the last
  // configured framerate instead; (0, 1) fps still rounds/clamps to 1 below.
  double framerate_fps = parameters.framerate_fps;
  if (!std::isfinite(framerate_fps) || framerate_fps <= 0.0) {
    const uint32_t fallback_fps = std::max<uint32_t>(codec_.maxFramerate, 1);
    RTC_LOG(LS_WARNING) << "Invalid frame rate " << parameters.framerate_fps
                        << "; using " << fallback_fps << " fps.";
    framerate_fps = static_cast<double>(fallback_fps);
  }

  const uint32_t frame_rate = static_cast<uint32_t>(std::clamp(
      std::round(framerate_fps), 1.0,
      static_cast<double>(std::numeric_limits<uint32_t>::max())));

  if (suspended_) {
    codec_.maxFramerate = frame_rate;
    codec_.maxBitrate = target_bps / 1000;
    configuration_.target_bps = target_bps;
    configuration_.max_frame_rate = frame_rate;
    if (!ResumeGpuResources()) {
      return false;
    }
    configuration_.SetStreamState(true);
    return true;
  }

  // RATRIX PATCH (v0.4.6): make the encoder's CUDA context current, as
  // InitEncode() does, before touching the NVENC session from this thread.
  const CUresult ctx_result = cuCtxSetCurrent(cu_context_);
  if (ctx_result != CUDA_SUCCESS) {
    RTC_LOG(LS_WARNING) << "SetRates(): cuCtxSetCurrent failed: "
                        << static_cast<int>(ctx_result);
    return false;
  }

  try {
    if (!encoder_->SetRates(frame_rate, target_bps, kNvencVbvBufferFrames)) {
      RTC_LOG(LS_WARNING) << "Failed to reconfigure NVENC rates: encoder is "
                             "not initialized.";
      return false;
    }
  } catch (const NVENCException& e) {
    RTC_LOG(LS_WARNING) << "Failed to reconfigure NVENC rates to "
                        << target_bps << " bps @ " << frame_rate
                        << " fps: " << e.what();
    return false;
  }

  codec_.maxFramerate = frame_rate;
  codec_.maxBitrate = target_bps / 1000;
  configuration_.target_bps = target_bps;
  configuration_.max_frame_rate = frame_rate;
  configuration_.SetStreamState(true);
  return true;
}

void NvidiaH264EncoderImpl::LayerConfig::SetStreamState(bool send_stream) {
  if (send_stream && !sending) {
    // Need a key frame if we have not sent this stream before.
    key_frame_request = true;
  }
  sending = send_stream;
}

}  // namespace webrtc
