#include "h264_decoder_impl.h"

#include <api/video/i420_buffer.h>
#include <api/video/video_codec_type.h>
#include <common_video/h264/h264_common.h>
#include <modules/video_coding/include/video_error_codes.h>
#include <third_party/libyuv/include/libyuv/convert.h>

#include <span>

#include "NvDecoder/NvDecoder.h"
#include "Utils/NvCodecUtils.h"
#include "cuda_context.h"
#include "nvdec_surface_size.h"
#include "rtc_base/checks.h"
#include "rtc_base/logging.h"

namespace webrtc {

ColorSpace ExtractH264ColorSpace(const CUVIDEOFORMAT& format) {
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

// RATRIX PATCH (v0.4.6): true when this access unit itself carries an SPS NAL
// unit (the bitstream parser's sps() persists the last SPS ever seen).
bool ContainsH264Sps(const EncodedImage& input_image) {
  const std::span<const uint8_t> bitstream(input_image.data(),
                                           input_image.size());
  for (const H264::NaluIndex& nalu : H264::FindNaluIndices(bitstream)) {
    if (nalu.payload_size > 0 &&
        nalu.payload_start_offset < bitstream.size() &&
        H264::ParseNaluType(bitstream[nalu.payload_start_offset]) ==
            H264::kSps) {
      return true;
    }
  }
  return false;
}

// RATRIX PATCH (v0.4.6): log the first failure of a run, then every 100th,
// so a decoder waiting for a requested key frame does not log at frame rate.
bool ShouldLogDecodeFailure(uint32_t& consecutive_failures) {
  ++consecutive_failures;
  return consecutive_failures == 1 || consecutive_failures % 100 == 0;
}

}  // namespace

NvidiaH264DecoderImpl::NvidiaH264DecoderImpl()
    : cuda_context_(nullptr),
      cu_context_(nullptr),
      decoder_(nullptr),
      is_configured_decoder_(false),
      decoded_complete_callback_(nullptr),
      buffer_pool_(false) {}

NvidiaH264DecoderImpl::~NvidiaH264DecoderImpl() {
  Release();
}

VideoDecoder::DecoderInfo NvidiaH264DecoderImpl::GetDecoderInfo() const {
  VideoDecoder::DecoderInfo info;
  info.implementation_name = "NVIDIA H264 Decoder";
  info.is_hardware_accelerated = true;
  return info;
}

bool NvidiaH264DecoderImpl::Configure(const Settings& settings) {
  if (settings.codec_type() != kVideoCodecH264) {
    RTC_LOG(LS_ERROR)
        << "initialization failed on codectype is not kVideoCodecH264";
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

  // bUseDeviceFrame: allocate in memory or cuda device memory
  try {
    decoder_ = std::make_unique<NvDecoder>(
        cu_context_, false, cudaVideoCodec_H264, true, false, nullptr, nullptr,
        false, maxWidth, maxHeight);
  } catch (const NVDECException& e) {
    RTC_LOG(LS_ERROR) << "Failed to create NvDecoder: " << e.what();
    Release();
    return false;
  }
  RTC_LOG(LS_INFO) << "NVIDIA H264 NVDEC configured: max surface pool "
                   << maxWidth << "x" << maxHeight
                   << " (0 = auto from stream)";
  return true;
}

int32_t NvidiaH264DecoderImpl::RegisterDecodeCompleteCallback(
    DecodedImageCallback* callback) {
  this->decoded_complete_callback_ = callback;
  return WEBRTC_VIDEO_CODEC_OK;
}

int32_t NvidiaH264DecoderImpl::Release() {
  buffer_pool_.Release();
  // RATRIX PATCH (v0.4.1): free the NVDEC decoder (surfaces and CUDA stream)
  // immediately on track detach instead of waiting for destructor teardown.
  // All CUDA objects must be destroyed before the CudaContext ref is dropped.
  decoder_.reset();
  is_configured_decoder_ = false;
  consecutive_decode_failures_ = 0;
  if (cuda_context_) {
    RTC_LOG(LS_INFO) << "NvidiaH264DecoderImpl::Release: releasing CUDA "
                        "context ref.";
    cuda_context_->Shutdown();
    cuda_context_ = nullptr;
    cu_context_ = nullptr;
  }
  return WEBRTC_VIDEO_CODEC_OK;
}

int32_t NvidiaH264DecoderImpl::Decode(const EncodedImage& input_image,
                                      bool missing_frames,
                                      int64_t render_time_ms) {
  if (!decoder_ || cu_context_ == nullptr) {
    RTC_LOG(LS_ERROR) << "decode failed: decoder is not configured";
    return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
  }
  if (!ck(cuCtxSetCurrent(cu_context_))) {
    RTC_LOG(LS_ERROR) << "decode failed on cuCtxSetCurrent is failed";
    return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
  }
  if (decoded_complete_callback_ == nullptr) {
    RTC_LOG(LS_ERROR) << "decode failed on not set m_decodedCompleteCallback";
    return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
  }
  if (!input_image.data() || !input_image.size()) {
    RTC_LOG(LS_ERROR) << "decode failed on input image is null";
    return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
  }

  // RATRIX PATCH (v0.4.6): in this libwebrtc `missing_frames` is the
  // deprecated Decode() parameter (EncodedImage has no such field; the
  // two-argument Decode() forwards false). If a caller does report a gap, a
  // delta frame references a picture NVDEC never saw: return ERROR so WebRTC
  // requests a key frame instead of decoding a broken reference chain.
  if (missing_frames && !input_image.IsKey()) {
    if (ShouldLogDecodeFailure(consecutive_decode_failures_)) {
      RTC_LOG(LS_WARNING) << "NVIDIA H264 decoder: frames missing before "
                             "delta frame; requesting key frame.";
    }
    return WEBRTC_VIDEO_CODEC_ERROR;
  }

  h264_bitstream_parser_.ParseBitstream(input_image);
  std::optional<int> qp = h264_bitstream_parser_.GetLastSliceQp();
  std::optional<SpsParser::SpsState> sps = h264_bitstream_parser_.sps();

  int nFrameReturnd = 0;
  try {
    // RATRIX PATCH (v0.4.6): only ask NVDEC for an external reconfigure when
    // this access unit carries an SPS and the SPS output size (width aligned
    // to 2 like the NV12 GetWidth(); GetHeight() is the unaligned luma
    // height) differs from the current output. The old guard also fired when
    // no SPS had been parsed yet and compared the unaligned SPS width against
    // the 2-aligned GetWidth(), so delta frames could free and reallocate the
    // host frame buffers on every call.
    if (is_configured_decoder_ && sps.has_value() &&
        ContainsH264Sps(input_image)) {
      const uint32_t sps_aligned_width = (sps->width + 1) & ~1u;
      if (sps_aligned_width != static_cast<uint32_t>(decoder_->GetWidth()) ||
          sps->height != static_cast<uint32_t>(decoder_->GetHeight())) {
        decoder_->setReconfigParams(nullptr, nullptr);
      }
    }

    // RATRIX PATCH (v0.4.6): exactly one Decode() per access unit. The old
    // `do { ... } while (nFrameReturnd == 0)` re-fed the same packet forever
    // when NVDEC could not output a picture (delta frame before the first
    // IDR, lost reference), hanging the decode thread without a PLI.
    nFrameReturnd = decoder_->Decode(
        input_image.data(), static_cast<int>(input_image.size()),
        CUVID_PKT_TIMESTAMP, input_image.RtpTimestamp());
  } catch (const NVDECException& e) {
    // RATRIX PATCH (v0.4.6): an uncaught NVDECException escaped into
    // WebRTC's decode thread and called std::terminate().
    if (ShouldLogDecodeFailure(consecutive_decode_failures_)) {
      RTC_LOG(LS_ERROR) << "NVIDIA H264 decoder: NvDecoder::Decode failed: "
                        << e.what();
    }
    return WEBRTC_VIDEO_CODEC_ERROR;
  }

  if (nFrameReturnd > 0) {
    is_configured_decoder_ = true;
  }

  // RATRIX PATCH (v0.4.6): cuvidDecodePicture() failure or a picture that
  // cuvidGetDecodeStatus() reported as error/concealed. ERROR makes WebRTC
  // request a key frame (PLI) instead of rendering a corrupt reference chain.
  if (decoder_->HasDecodeError()) {
    if (ShouldLogDecodeFailure(consecutive_decode_failures_)) {
      RTC_LOG(LS_WARNING) << "NVIDIA H264 decoder: corrupt or concealed "
                             "picture (rtp ts "
                          << input_image.RtpTimestamp()
                          << "); requesting key frame.";
    }
    return WEBRTC_VIDEO_CODEC_ERROR;
  }

  // RATRIX PATCH (v0.4.6): NvDecoder is created with bLowLatency
  // (ulMaxDisplayDelay = 0) and libwebrtc's SpsVuiRewriter disables frame
  // buffering in the H.264 SPS VUI, so a complete access unit that yields no
  // picture was dropped by the parser (no SPS/PPS or IDR yet, missing
  // reference). Request a key frame.
  if (nFrameReturnd <= 0) {
    if (ShouldLogDecodeFailure(consecutive_decode_failures_)) {
      RTC_LOG(LS_WARNING) << "NVIDIA H264 decoder: no picture from access "
                             "unit (rtp ts "
                          << input_image.RtpTimestamp()
                          << "); requesting key frame.";
    }
    return WEBRTC_VIDEO_CODEC_ERROR;
  }
  consecutive_decode_failures_ = 0;

  // todo: support other output format
  // Chromium's H264 Encoder is output on NV12, so currently only NV12 is
  // supported.
  if (decoder_->GetOutputFormat() != cudaVideoSurfaceFormat_NV12) {
    RTC_LOG(LS_ERROR) << "not supported this format: "
                      << decoder_->GetOutputFormat();
    return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
  }

  // Pass on color space from input frame if explicitly specified.
  const ColorSpace& color_space =
      input_image.ColorSpace()
          ? *input_image.ColorSpace()
          : ExtractH264ColorSpace(decoder_->GetVideoFormatInfo());

  for (int i = 0; i < nFrameReturnd; i++) {
    int64_t timeStamp;
    uint8_t* pFrame = decoder_->GetFrame(&timeStamp);

    webrtc::scoped_refptr<webrtc::I420Buffer> i420_buffer =
        buffer_pool_.CreateI420Buffer(decoder_->GetWidth(),
                                      decoder_->GetHeight());

    int result;
    {
      result = libyuv::NV12ToI420(
          pFrame, decoder_->GetDeviceFramePitch(),
          pFrame + decoder_->GetHeight() * decoder_->GetDeviceFramePitch(),
          decoder_->GetDeviceFramePitch(), i420_buffer->MutableDataY(),
          i420_buffer->StrideY(), i420_buffer->MutableDataU(),
          i420_buffer->StrideU(), i420_buffer->MutableDataV(),
          i420_buffer->StrideV(), decoder_->GetWidth(), decoder_->GetHeight());
    }

    if (result) {
      RTC_LOG(LS_INFO) << "libyuv::NV12ToI420 failed. error:" << result;
    }

    VideoFrame decoded_frame =
        VideoFrame::Builder()
            .set_video_frame_buffer(i420_buffer)
            .set_timestamp_rtp(static_cast<uint32_t>(timeStamp))
            .set_color_space(color_space)
            .build();

    // todo: measurement decoding time
    std::optional<int32_t> decodetime;
    decoded_complete_callback_->Decoded(decoded_frame, decodetime, qp);
  }

  return WEBRTC_VIDEO_CODEC_OK;
}

}  // end namespace webrtc
