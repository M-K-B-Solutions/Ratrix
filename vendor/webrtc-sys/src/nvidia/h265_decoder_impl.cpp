#include "h265_decoder_impl.h"

#include <api/video/nv12_buffer.h>
#include <api/video/video_codec_type.h>
#include <modules/video_coding/include/video_error_codes.h>
#include <third_party/libyuv/include/libyuv/planar_functions.h>

#include "NvDecoder/NvDecoder.h"
#include "Utils/NvCodecUtils.h"
#include "cuda_context.h"
#include "nvdec_surface_size.h"
#include "rtc_base/checks.h"
#include "rtc_base/logging.h"

namespace webrtc {

static ColorSpace ExtractColorSpaceFromFormat(const CUVIDEOFORMAT& format) {
  return ColorSpace(
      static_cast<ColorSpace::PrimaryID>(
          format.video_signal_description.color_primaries),
      static_cast<ColorSpace::TransferID>(
          format.video_signal_description.transfer_characteristics),
      static_cast<ColorSpace::MatrixID>(
          format.video_signal_description.matrix_coefficients),
      static_cast<ColorSpace::RangeID>(
          format.video_signal_description.video_full_range_flag));
}

namespace {

// RATRIX PATCH (v0.4.6): NVDEC legitimately outputs nothing for a while: without
// CUVID_PKT_ENDOFPICTURE the parser finishes a picture only when the next access
// unit starts, and a stream that allows reordering is held back by up to its
// DPB size (16 pictures at most). A longer silence with no key frame in between
// means the bitstream is not decodable.
constexpr uint32_t kMaxFramesWithoutPicture = 30;

// RATRIX PATCH (v0.4.6): log the first failure of a run, then every 100th,
// so a decoder waiting for a requested key frame does not log at frame rate.
bool ShouldLogDecodeFailure(uint32_t& consecutive_failures) {
  ++consecutive_failures;
  return consecutive_failures == 1 || consecutive_failures % 100 == 0;
}

}  // namespace

NvidiaH265DecoderImpl::NvidiaH265DecoderImpl()
    : cuda_context_(nullptr),
      cu_context_(nullptr),
      decoder_(nullptr),
      is_configured_decoder_(false),
      decoded_complete_callback_(nullptr),
      buffer_pool_(false) {}

NvidiaH265DecoderImpl::~NvidiaH265DecoderImpl() { Release(); }

VideoDecoder::DecoderInfo NvidiaH265DecoderImpl::GetDecoderInfo() const {
  VideoDecoder::DecoderInfo info;
  info.implementation_name = "NVIDIA H265 Decoder";
  info.is_hardware_accelerated = true;
  return info;
}

bool NvidiaH265DecoderImpl::Configure(const Settings& settings) {
  if (settings.codec_type() != kVideoCodecH265) {
    RTC_LOG(LS_ERROR) << "initialization failed: codec type is not H265";
    return false;
  }

  // RATRIX PATCH (v0.4.1): tear down any previous state (including the
  // previous CudaContext reference) before re-acquiring a fresh one.
  Release();

  auto* ctx = livekit_ffi::CudaContext::GetInstance();
  if (!ctx->Initialize()) {
    RTC_LOG(LS_ERROR) << "initialization failed: CUDA context unavailable";
    return false;
  }
  cuda_context_ = ctx;
  cu_context_ = cuda_context_->GetContext();

  settings_ = settings;

  const CUresult result = cuCtxSetCurrent(cu_context_);
  if (!ck(result)) {
    RTC_LOG(LS_ERROR) << "initialization failed on cuCtxSetCurrent result"
                      << result;
    Release();
    return false;
  }

  // RATRIX PATCH (v0.4.1): size the NVDEC surface pool from the decoder's
  // max_render_resolution() hint instead of always allocating a 4096x4096
  // pool. When the hint is unset, pass 0x0 so NVDEC sizes surfaces to the
  // incoming stream on the first sequence header.
  int maxWidth = 0;
  int maxHeight = 0;
  ComputeNvdecMaxDimensions(settings, &maxWidth, &maxHeight);

  try {
    decoder_ = std::make_unique<NvDecoder>(
        cu_context_, false, cudaVideoCodec_HEVC, true, false, nullptr, nullptr,
        false, maxWidth, maxHeight);
  } catch (const NVDECException& e) {
    RTC_LOG(LS_ERROR) << "Failed to create NvDecoder: " << e.what();
    Release();
    return false;
  }
  RTC_LOG(LS_INFO) << "NVIDIA H265 NVDEC configured: max surface pool "
                   << maxWidth << "x" << maxHeight
                   << " (0 = auto from stream)";
  return true;
}

int32_t NvidiaH265DecoderImpl::RegisterDecodeCompleteCallback(
    DecodedImageCallback* callback) {
  decoded_complete_callback_ = callback;
  return WEBRTC_VIDEO_CODEC_OK;
}

int32_t NvidiaH265DecoderImpl::Release() {
  buffer_pool_.Release();
  // RATRIX PATCH (v0.4.1): free the NVDEC decoder (surfaces and CUDA stream)
  // immediately on track detach instead of waiting for destructor teardown.
  // All CUDA objects must be destroyed before the CudaContext ref is dropped.
  decoder_.reset();
  is_configured_decoder_ = false;
  consecutive_decode_failures_ = 0;
  frames_without_picture_ = 0;
  if (cuda_context_) {
    RTC_LOG(LS_INFO) << "NvidiaH265DecoderImpl::Release: releasing CUDA "
                        "context ref.";
    cuda_context_->Shutdown();
    cuda_context_ = nullptr;
    cu_context_ = nullptr;
  }
  return WEBRTC_VIDEO_CODEC_OK;
}

int32_t NvidiaH265DecoderImpl::Decode(const EncodedImage& input_image,
                                      bool missing_frames,
                                      int64_t /*render_time_ms*/) {
  if (!decoder_ || cu_context_ == nullptr) {
    RTC_LOG(LS_ERROR) << "decode failed: decoder is not configured";
    return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
  }
  if (!ck(cuCtxSetCurrent(cu_context_))) {
    RTC_LOG(LS_ERROR) << "decode failed: cuCtxSetCurrent failed";
    return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
  }
  if (decoded_complete_callback_ == nullptr) {
    RTC_LOG(LS_ERROR) << "decode failed: decoded_complete_callback_ not set";
    return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
  }
  if (!input_image.data() || !input_image.size()) {
    RTC_LOG(LS_ERROR) << "decode failed: input image is null";
    return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
  }

  // RATRIX PATCH (v0.4.6): `missing_frames` is the deprecated Decode()
  // parameter (EncodedImage has no such field; the two-argument Decode()
  // forwards false). A delta frame after a reported gap cannot be decoded
  // correctly: return ERROR so WebRTC requests a key frame.
  if (missing_frames && !input_image.IsKey()) {
    if (ShouldLogDecodeFailure(consecutive_decode_failures_)) {
      RTC_LOG(LS_WARNING) << "NVIDIA H265 decoder: frames missing before "
                             "delta frame; requesting key frame.";
    }
    return WEBRTC_VIDEO_CODEC_ERROR;
  }

  // RATRIX PATCH (v0.4.6): exactly one Decode() per access unit (the old
  // `do { ... } while (nFrameReturned == 0)` re-fed the same packet forever
  // when NVDEC could not output a picture), and NVDECException is caught
  // instead of escaping into WebRTC's decode thread (std::terminate()).
  int nFrameReturned = 0;
  try {
    nFrameReturned = decoder_->Decode(
        input_image.data(), static_cast<int>(input_image.size()),
        CUVID_PKT_TIMESTAMP, input_image.RtpTimestamp());
  } catch (const NVDECException& e) {
    if (ShouldLogDecodeFailure(consecutive_decode_failures_)) {
      RTC_LOG(LS_ERROR) << "NVIDIA H265 decoder: NvDecoder::Decode failed: "
                        << e.what();
    }
    return WEBRTC_VIDEO_CODEC_ERROR;
  }

  if (nFrameReturned > 0) {
    is_configured_decoder_ = true;
  }

  // RATRIX PATCH (v0.4.6): cuvidDecodePicture() failure or a picture that
  // cuvidGetDecodeStatus() reported as error/concealed -> key frame request.
  if (decoder_->HasDecodeError()) {
    if (ShouldLogDecodeFailure(consecutive_decode_failures_)) {
      RTC_LOG(LS_WARNING) << "NVIDIA H265 decoder: corrupt or concealed "
                             "picture (rtp ts "
                          << input_image.RtpTimestamp()
                          << "); requesting key frame.";
    }
    return WEBRTC_VIDEO_CODEC_ERROR;
  }

  // RATRIX PATCH (v0.4.6): no picture from an accepted access unit is normal
  // buffering, not a decode error. Reporting ERROR here requested a key frame at
  // every stream start and resolution change (PLI storm). Only a stream that
  // stays silent for kMaxFramesWithoutPicture requests one key frame.
  if (nFrameReturned <= 0) {
    frames_without_picture_ =
        input_image.IsKey() ? 1 : frames_without_picture_ + 1;
    if (frames_without_picture_ < kMaxFramesWithoutPicture) {
      return WEBRTC_VIDEO_CODEC_OK;
    }
    RTC_LOG(LS_WARNING) << "NVIDIA H265 decoder: no picture from "
                        << frames_without_picture_
                        << " consecutive access units; requesting key frame.";
    frames_without_picture_ = 0;
    return WEBRTC_VIDEO_CODEC_ERROR;
  }
  frames_without_picture_ = 0;
  consecutive_decode_failures_ = 0;

  if (decoder_->GetOutputFormat() != cudaVideoSurfaceFormat_NV12) {
    RTC_LOG(LS_ERROR) << "not supported output format: "
                      << decoder_->GetOutputFormat();
    return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
  }

  const ColorSpace& color_space =
      input_image.ColorSpace() ? *input_image.ColorSpace()
                               : ExtractColorSpaceFromFormat(
                                     decoder_->GetVideoFormatInfo());

  for (int i = 0; i < nFrameReturned; i++) {
    int64_t timeStamp;
    uint8_t* pFrame = decoder_->GetFrame(&timeStamp);
    const int width = decoder_->GetWidth();
    const int height = decoder_->GetHeight();
    const int pitch = decoder_->GetDeviceFramePitch();

    webrtc::scoped_refptr<webrtc::NV12Buffer> nv12_buffer =
        buffer_pool_.CreateNV12Buffer(width, height);
    if (!nv12_buffer) {
      RTC_LOG(LS_WARNING) << "Failed to allocate NV12Buffer from pool ("
                          << width << "x" << height << "); dropping frame.";
      continue;
    }

    const int copy_result = libyuv::NV12Copy(
        pFrame, pitch, pFrame + height * pitch, pitch,
        nv12_buffer->MutableDataY(), nv12_buffer->StrideY(),
        nv12_buffer->MutableDataUV(), nv12_buffer->StrideUV(),
        width, height);
    if (copy_result != 0) {
      RTC_LOG(LS_WARNING) << "libyuv::NV12Copy failed. error:" << copy_result;
      continue;
    }

    VideoFrame decoded_frame = VideoFrame::Builder()
                                   .set_video_frame_buffer(nv12_buffer)
                                   .set_timestamp_rtp(static_cast<uint32_t>(
                                       timeStamp))
                                   .set_color_space(color_space)
                                   .build();

    std::optional<int32_t> decodetime;
    std::optional<int> qp;  // Not parsed for H265 currently
    decoded_complete_callback_->Decoded(decoded_frame, decodetime, qp);
  }

  return WEBRTC_VIDEO_CODEC_OK;
}

}  // end namespace webrtc


