// RATRIX PATCH (v0.4.11 Slice 1): C++ regression tests for:
//   1. VideoEncoderFactory HW -> OpenH264 software fallback wrapper recovery
//      (InitEncode failure + runtime Encode fallback, prefer_temporal_support =
//      false) and dual-GPU exact-match priority / AV1 & PreEncoded exclusions.
//   2. WebRTC APM 48 kHz internal processing rate and buffer bounds / argument
//      validation guards in apm.h / apm.cpp.
//   3. MFT Annex-B SPS/PPS extraction, caching, and IDR prepending helper.
//   4. VA-API rc_params_dirty state updates, clamping, HRD, and time_scale math.
//
// Compiles the real video_encoder_factory.cpp, passthrough_video_encoder.cpp,
// encoded_video_frame_buffer.cpp, and apm.cpp against libwebrtc.a (hermetic
// libc++), requiring no GPU and no Cargo cxxbridge codegen.
//
// Build & run from repository root (Linux, after cargo check populates
// target/debug/build/scratch/*/out/livekit_webrtc):
//   WEBRTC_DIR=$(find target -maxdepth 10 -type d -name linux-x64-release | head -n 1)
//   clang++ -std=c++20 -nostdinc++ \
//     -isystem "$WEBRTC_DIR/include/third_party/libc++/src/include" \
//     -isystem "$WEBRTC_DIR/include/third_party/libc++abi/src/include" \
//     -I "$WEBRTC_DIR/include/buildtools/third_party/libc++" \
//     -I "$WEBRTC_DIR/include" \
//     -I "$WEBRTC_DIR/include/third_party/abseil-cpp" \
//     -I "$WEBRTC_DIR/include/third_party/libyuv/include" \
//     -I vendor/webrtc-sys/include \
//     -I vendor/webrtc-sys/src \
//     -I vendor/webrtc-sys/src/tests/shims \
//     -D_LIBCPP_HARDENING_MODE=_LIBCPP_HARDENING_MODE_EXTENSIVE \
//     -D_LIBCPP_DISABLE_VISIBILITY_ANNOTATIONS \
//     -D_LIBCXXABI_DISABLE_VISIBILITY_ANNOTATIONS \
//     -DWEBRTC_POSIX -DWEBRTC_LINUX -DWEBRTC_USE_H264 \
//     -DRTC_USE_LIBAOM_AV1_ENCODER -DWEBRTC_APM_DEBUG_DUMP=0 \
//     vendor/webrtc-sys/src/tests/slice1_media_regression_test.cpp \
//     vendor/webrtc-sys/src/video_encoder_factory.cpp \
//     vendor/webrtc-sys/src/passthrough_video_encoder.cpp \
//     vendor/webrtc-sys/src/encoded_video_frame_buffer.cpp \
//     vendor/webrtc-sys/src/av1_bitstream.cpp \
//     vendor/webrtc-sys/src/apm.cpp \
//     "$WEBRTC_DIR/lib/libwebrtc.a" -ldl -lpthread -lm -lrt \
//     -o /tmp/slice1_media_regression_test && \
//   /tmp/slice1_media_regression_test

#include <algorithm>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <memory>
#include <string>
#include <vector>

#include "api/audio/builtin_audio_processing_builder.h"
#include "api/environment/environment_factory.h"
#include "api/video/encoded_image.h"
#include "api/video/i420_buffer.h"
#include "api/video/video_frame.h"
#include "api/video_codecs/sdp_video_format.h"
#include "api/video_codecs/video_codec.h"
#include "api/video_codecs/video_encoder.h"
#include "common_video/h264/h264_common.h"
#include "livekit/apm.h"
#include "livekit/passthrough_video_encoder.h"
#include "livekit/video_encoder_factory.h"
#include "livekit/webrtc.h"
#include "mft/mft_annexb_helper.h"
#include "modules/video_coding/include/video_codec_interface.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "vaapi/vaapi_rc_helper.h"

namespace {

int g_failures = 0;

#define EXPECT(cond)                                                  \
  do {                                                                \
    if (!(cond)) {                                                    \
      ++g_failures;                                                   \
      std::printf("  FAILED %s:%d: %s\n", __FILE__, __LINE__, #cond); \
    }                                                                 \
  } while (0)

webrtc::SdpVideoFormat MakeH264Format(const char* backend = nullptr) {
  std::map<std::string, std::string> params = {
      {"profile-level-id", "42e01f"},
      {"level-asymmetry-allowed", "1"},
      {"packetization-mode", "1"},
  };
  if (backend) {
    params["x-livekit-video-encoder-backend"] = backend;
  }
  return webrtc::SdpVideoFormat("H264", params);
}

webrtc::SdpVideoFormat MakeAv1Format(const char* backend = nullptr) {
  std::map<std::string, std::string> params;
  if (backend) {
    params["x-livekit-video-encoder-backend"] = backend;
  }
  return webrtc::SdpVideoFormat("AV1", params);
}

webrtc::VideoCodec MakeH264CodecSettings(int width = 320,
                                         int height = 240,
                                         int fps = 30) {
  webrtc::VideoCodec codec;
  codec.codecType = webrtc::kVideoCodecH264;
  codec.width = width;
  codec.height = height;
  codec.startBitrate = 500;
  codec.maxBitrate = 1000;
  codec.minBitrate = 100;
  codec.maxFramerate = fps;
  codec.numberOfSimulcastStreams = 0;
  codec.SetFrameDropEnabled(true);
  codec.H264()->numberOfTemporalLayers = 1;
  codec.H264()->keyFrameInterval = fps * 5;
  return codec;
}

webrtc::VideoFrame MakeTestI420Frame(int width, int height, uint32_t rtp_ts) {
  auto buf = webrtc::I420Buffer::Create(width, height);
  webrtc::I420Buffer::SetBlack(buf.get());
  return webrtc::VideoFrame::Builder()
      .set_video_frame_buffer(buf)
      .set_rtp_timestamp(rtp_ts)
      .build();
}

class RecordingCallback : public webrtc::EncodedImageCallback {
 public:
  Result OnEncodedImage(
      const webrtc::EncodedImage& encoded_image,
      const webrtc::CodecSpecificInfo* codec_specific_info) override {
    ++encoded_frames;
    last_size = encoded_image.size();
    last_frame_type = encoded_image._frameType;
    if (codec_specific_info) {
      last_codec_type = codec_specific_info->codecType;
    }
    return Result(Result::OK);
  }

  void OnFrameDropped(uint32_t, int, bool) override {}

  int encoded_frames = 0;
  size_t last_size = 0;
  webrtc::VideoFrameType last_frame_type = webrtc::VideoFrameType::kEmptyFrame;
  webrtc::VideoCodecType last_codec_type = webrtc::kVideoCodecGeneric;
};

struct FakeHwStats {
  int create_calls = 0;
  int init_calls = 0;
  int encode_calls = 0;
};

enum class FakeHwMode {
  kHealthy,
  kFailInitEncode,
  kFallbackOnEncode,
  kReturnNullOnCreate,
};

class FakeHwEncoder : public webrtc::VideoEncoder {
 public:
  FakeHwEncoder(std::string impl_name, FakeHwMode mode, FakeHwStats* stats)
      : impl_name_(std::move(impl_name)), mode_(mode), stats_(stats) {}

  int InitEncode(const webrtc::VideoCodec*, const Settings&) override {
    ++stats_->init_calls;
    if (mode_ == FakeHwMode::kFailInitEncode) {
      return WEBRTC_VIDEO_CODEC_ERROR;
    }
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t RegisterEncodeCompleteCallback(
      webrtc::EncodedImageCallback* cb) override {
    cb_ = cb;
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Release() override { return WEBRTC_VIDEO_CODEC_OK; }

  int32_t Encode(const webrtc::VideoFrame& frame,
                 const std::vector<webrtc::VideoFrameType>*) override {
    ++stats_->encode_calls;
    if (mode_ == FakeHwMode::kFallbackOnEncode) {
      return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
    }
    if (cb_) {
      static const uint8_t kDummyIdr[] = {0x00, 0x00, 0x00, 0x01, 0x65, 0x88};
      webrtc::EncodedImage img;
      img.SetEncodedData(
          webrtc::EncodedImageBuffer::Create(kDummyIdr, sizeof(kDummyIdr)));
      img.set_size(sizeof(kDummyIdr));
      img.SetRtpTimestamp(frame.rtp_timestamp());
      img._frameType = webrtc::VideoFrameType::kVideoFrameKey;
      webrtc::CodecSpecificInfo info;
      info.codecType = webrtc::kVideoCodecH264;
      cb_->OnEncodedImage(img, &info);
    }
    return WEBRTC_VIDEO_CODEC_OK;
  }

  void SetRates(const RateControlParameters&) override {}

  EncoderInfo GetEncoderInfo() const override {
    EncoderInfo info;
    info.implementation_name = impl_name_;
    info.is_hardware_accelerated = true;
    info.supports_simulcast = false;
    return info;
  }

 private:
  std::string impl_name_;
  FakeHwMode mode_;
  FakeHwStats* stats_;
  webrtc::EncodedImageCallback* cb_ = nullptr;
};

class FakeHwEncoderFactory : public webrtc::VideoEncoderFactory {
 public:
  FakeHwEncoderFactory(std::string impl_name,
                       std::vector<webrtc::SdpVideoFormat> formats,
                       FakeHwMode mode,
                       FakeHwStats* stats)
      : impl_name_(std::move(impl_name)),
        formats_(std::move(formats)),
        mode_(mode),
        stats_(stats) {}

  std::vector<webrtc::SdpVideoFormat> GetSupportedFormats() const override {
    return formats_;
  }

  std::vector<webrtc::SdpVideoFormat> GetImplementations() const override {
    return formats_;
  }

  std::unique_ptr<webrtc::VideoEncoder> Create(
      const webrtc::Environment&,
      const webrtc::SdpVideoFormat&) override {
    ++stats_->create_calls;
    if (mode_ == FakeHwMode::kReturnNullOnCreate) {
      return nullptr;
    }
    return std::make_unique<FakeHwEncoder>(impl_name_, mode_, stats_);
  }

 private:
  std::string impl_name_;
  std::vector<webrtc::SdpVideoFormat> formats_;
  FakeHwMode mode_;
  FakeHwStats* stats_;
};

// 1. VideoEncoderFactory wraps failing HW H.264 encoder with
//    CreateVideoEncoderSoftwareFallbackWrapper(..., false) and recovers to
//    OpenH264 on InitEncode() or runtime Encode() failure.
void TestVideoEncoderFactoryHwFallbackToOpenH264() {
  const webrtc::Environment env = webrtc::CreateEnvironment();
  const webrtc::VideoEncoder::Settings settings(
      webrtc::VideoEncoder::Capabilities(false), /*number_of_cores=*/2,
      /*max_payload_size=*/1200);

  // Case A: HW InitEncode() fails on explicit Hardware (MFT) backend ->
  // wrapper recovers immediately to OpenH264 without returning an error that
  // would loop FixedVideoEncoderSelector::OnEncoderBroken().
  {
    FakeHwStats hw_stats;
    std::vector<livekit_ffi::VideoEncoderBackendFactory> factories;
    factories.push_back({livekit_ffi::VideoEncoderBackend::Hardware,
                         std::make_unique<FakeHwEncoderFactory>(
                             "FakeMftH264",
                             std::vector<webrtc::SdpVideoFormat>{
                                 MakeH264Format()},
                             FakeHwMode::kFailInitEncode, &hw_stats)});

    livekit_ffi::VideoEncoderFactory vef(std::move(factories));
    auto encoder = vef.Create(env, MakeH264Format("hardware"));
    EXPECT(encoder != nullptr);
    if (encoder) {
      RecordingCallback cb;
      EXPECT(encoder->RegisterEncodeCompleteCallback(&cb) ==
             WEBRTC_VIDEO_CODEC_OK);
      const webrtc::VideoCodec codec = MakeH264CodecSettings();
      EXPECT(encoder->InitEncode(&codec, settings) == WEBRTC_VIDEO_CODEC_OK);
      EXPECT(hw_stats.create_calls == 1);
      EXPECT(hw_stats.init_calls == 1);

      const auto info = encoder->GetEncoderInfo();
      EXPECT(info.is_hardware_accelerated == false);
      EXPECT(info.implementation_name.find("OpenH264") != std::string::npos);

      const std::vector<webrtc::VideoFrameType> key_types = {
          webrtc::VideoFrameType::kVideoFrameKey};
      EXPECT(encoder->Encode(MakeTestI420Frame(320, 240, 90000), &key_types) ==
             WEBRTC_VIDEO_CODEC_OK);
      EXPECT(cb.encoded_frames >= 1);
      EXPECT(cb.last_size > 0);
      EXPECT(cb.last_codec_type == webrtc::kVideoCodecH264);
      EXPECT(encoder->Release() == WEBRTC_VIDEO_CODEC_OK);
    }
  }

  // Case B: HW InitEncode() succeeds, then Encode() returns
  // WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE (e.g. stalled MFT driver) -> wrapper
  // switches mid-stream to OpenH264 and encodes the frame cleanly.
  {
    FakeHwStats hw_stats;
    std::vector<livekit_ffi::VideoEncoderBackendFactory> factories;
    factories.push_back({livekit_ffi::VideoEncoderBackend::Hardware,
                         std::make_unique<FakeHwEncoderFactory>(
                             "FakeMftH264",
                             std::vector<webrtc::SdpVideoFormat>{
                                 MakeH264Format()},
                             FakeHwMode::kFallbackOnEncode, &hw_stats)});

    livekit_ffi::VideoEncoderFactory vef(std::move(factories));
    auto encoder = vef.Create(env, MakeH264Format());
    EXPECT(encoder != nullptr);
    if (encoder) {
      RecordingCallback cb;
      EXPECT(encoder->RegisterEncodeCompleteCallback(&cb) ==
             WEBRTC_VIDEO_CODEC_OK);
      const webrtc::VideoCodec codec = MakeH264CodecSettings();
      EXPECT(encoder->InitEncode(&codec, settings) == WEBRTC_VIDEO_CODEC_OK);
      EXPECT(encoder->GetEncoderInfo().is_hardware_accelerated == true);

      const std::vector<webrtc::VideoFrameType> key_types = {
          webrtc::VideoFrameType::kVideoFrameKey};
      EXPECT(encoder->Encode(MakeTestI420Frame(320, 240, 93000), &key_types) ==
             WEBRTC_VIDEO_CODEC_OK);
      EXPECT(hw_stats.encode_calls == 1);
      EXPECT(encoder->GetEncoderInfo().is_hardware_accelerated == false);
      EXPECT(encoder->GetEncoderInfo().implementation_name.find("OpenH264") !=
             std::string::npos);
      EXPECT(cb.encoded_frames >= 1);
      EXPECT(encoder->Release() == WEBRTC_VIDEO_CODEC_OK);
    }
  }

  // Case C: Healthy HW encoder stays on hardware (prefer_temporal_support =
  // false prevents spurious fallback when SW supports temporal layers).
  {
    FakeHwStats hw_stats;
    std::vector<livekit_ffi::VideoEncoderBackendFactory> factories;
    factories.push_back({livekit_ffi::VideoEncoderBackend::Nvenc,
                         std::make_unique<FakeHwEncoderFactory>(
                             "FakeNvencH264",
                             std::vector<webrtc::SdpVideoFormat>{
                                 MakeH264Format()},
                             FakeHwMode::kHealthy, &hw_stats)});

    livekit_ffi::VideoEncoderFactory vef(std::move(factories));
    auto encoder = vef.Create(env, MakeH264Format("nvenc"));
    EXPECT(encoder != nullptr);
    if (encoder) {
      RecordingCallback cb;
      EXPECT(encoder->RegisterEncodeCompleteCallback(&cb) ==
             WEBRTC_VIDEO_CODEC_OK);
      webrtc::VideoCodec codec = MakeH264CodecSettings();
      codec.H264()->numberOfTemporalLayers = 2;
      EXPECT(encoder->InitEncode(&codec, settings) == WEBRTC_VIDEO_CODEC_OK);
      EXPECT(encoder->GetEncoderInfo().is_hardware_accelerated == true);
      EXPECT(encoder->GetEncoderInfo().implementation_name.find(
                 "FakeNvencH264") != std::string::npos);
      EXPECT(encoder->Release() == WEBRTC_VIDEO_CODEC_OK);
    }
  }
}

// 2. Dual-GPU exact-match routing (Hardware -> MFT over NVENC; Auto -> NVENC ->
//    MFT) and non-wrapping of AV1 and PreEncoded.
void TestVideoEncoderFactoryDualGpuPriorityAndExclusions() {
  const webrtc::Environment env = webrtc::CreateEnvironment();
  const webrtc::VideoEncoder::Settings settings(
      webrtc::VideoEncoder::Capabilities(false), /*number_of_cores=*/2,
      /*max_payload_size=*/1200);

  // Dual-GPU Windows factory layout: PreEncoded, Nvenc (H264+AV1), Hardware/MFT (H264).
  {
    FakeHwStats nvenc_stats;
    FakeHwStats mft_stats;
    std::vector<livekit_ffi::VideoEncoderBackendFactory> factories;
    factories.push_back(
        {livekit_ffi::VideoEncoderBackend::PreEncoded,
         std::make_unique<livekit_ffi::PassthroughVideoEncoderFactory>()});
    factories.push_back({livekit_ffi::VideoEncoderBackend::Nvenc,
                         std::make_unique<FakeHwEncoderFactory>(
                             "FakeNvenc",
                             std::vector<webrtc::SdpVideoFormat>{
                                 MakeH264Format(), MakeAv1Format()},
                             FakeHwMode::kHealthy, &nvenc_stats)});
    factories.push_back({livekit_ffi::VideoEncoderBackend::Hardware,
                         std::make_unique<FakeHwEncoderFactory>(
                             "FakeMft",
                             std::vector<webrtc::SdpVideoFormat>{
                                 MakeH264Format()},
                             FakeHwMode::kHealthy, &mft_stats)});

    livekit_ffi::VideoEncoderFactory vef(std::move(factories));

    // BackendCodecs(Hardware) must return only MFT's H264, never NVENC's AV1.
    const auto hw_codecs =
        vef.BackendCodecs(livekit_ffi::VideoEncoderBackend::Hardware);
    EXPECT(hw_codecs.size() == 1);
    EXPECT(!hw_codecs.empty() && hw_codecs[0] == "H264");

    // Explicitly requesting Hardware selects MFT (exact match) instead of NVENC.
    auto mft_enc = vef.Create(env, MakeH264Format("hardware"));
    EXPECT(mft_enc != nullptr);
    if (mft_enc) {
      const webrtc::VideoCodec codec = MakeH264CodecSettings();
      EXPECT(mft_enc->InitEncode(&codec, settings) == WEBRTC_VIDEO_CODEC_OK);
      EXPECT(mft_stats.create_calls == 1);
      EXPECT(nvenc_stats.create_calls == 0);
      EXPECT(mft_enc->GetEncoderInfo().implementation_name.find("FakeMft") !=
             std::string::npos);
      EXPECT(mft_enc->Release() == WEBRTC_VIDEO_CODEC_OK);
    }

    // Auto (untagged) selects NVENC first.
    auto auto_enc = vef.Create(env, MakeH264Format());
    EXPECT(auto_enc != nullptr);
    if (auto_enc) {
      const webrtc::VideoCodec codec = MakeH264CodecSettings();
      EXPECT(auto_enc->InitEncode(&codec, settings) == WEBRTC_VIDEO_CODEC_OK);
      EXPECT(nvenc_stats.create_calls == 1);
      EXPECT(auto_enc->GetEncoderInfo().implementation_name.find("FakeNvenc") !=
             std::string::npos);
      EXPECT(auto_enc->Release() == WEBRTC_VIDEO_CODEC_OK);
    }

    // PreEncoded is never wrapped with OpenH264.
    auto pre_enc = vef.Create(env, MakeH264Format("preencoded"));
    EXPECT(pre_enc != nullptr);
    if (pre_enc) {
      const webrtc::VideoCodec codec = MakeH264CodecSettings();
      EXPECT(pre_enc->InitEncode(&codec, settings) == WEBRTC_VIDEO_CODEC_OK);
      EXPECT(pre_enc->GetEncoderInfo().implementation_name.find("OpenH264") ==
             std::string::npos);
      EXPECT(pre_enc->Release() == WEBRTC_VIDEO_CODEC_OK);
    }
  }

  // Auto fallback: NVENC returns nullptr -> falls through to MFT.
  {
    FakeHwStats nvenc_stats;
    FakeHwStats mft_stats;
    std::vector<livekit_ffi::VideoEncoderBackendFactory> factories;
    factories.push_back({livekit_ffi::VideoEncoderBackend::Nvenc,
                         std::make_unique<FakeHwEncoderFactory>(
                             "FakeNvenc",
                             std::vector<webrtc::SdpVideoFormat>{
                                 MakeH264Format()},
                             FakeHwMode::kReturnNullOnCreate, &nvenc_stats)});
    factories.push_back({livekit_ffi::VideoEncoderBackend::Hardware,
                         std::make_unique<FakeHwEncoderFactory>(
                             "FakeMft",
                             std::vector<webrtc::SdpVideoFormat>{
                                 MakeH264Format()},
                             FakeHwMode::kHealthy, &mft_stats)});

    livekit_ffi::VideoEncoderFactory vef(std::move(factories));
    auto auto_enc = vef.Create(env, MakeH264Format());
    EXPECT(auto_enc != nullptr);
    if (auto_enc) {
      const webrtc::VideoCodec codec = MakeH264CodecSettings();
      EXPECT(auto_enc->InitEncode(&codec, settings) == WEBRTC_VIDEO_CODEC_OK);
      EXPECT(nvenc_stats.create_calls == 1);
      EXPECT(mft_stats.create_calls == 1);
      EXPECT(auto_enc->GetEncoderInfo().implementation_name.find("FakeMft") !=
             std::string::npos);
      EXPECT(auto_enc->Release() == WEBRTC_VIDEO_CODEC_OK);
    }
  }

  // AV1 HW encoder must NOT be silently wrapped in libaom software fallback.
  {
    FakeHwStats av1_stats;
    std::vector<livekit_ffi::VideoEncoderBackendFactory> factories;
    factories.push_back({livekit_ffi::VideoEncoderBackend::Nvenc,
                         std::make_unique<FakeHwEncoderFactory>(
                             "FakeNvencAv1",
                             std::vector<webrtc::SdpVideoFormat>{
                                 MakeAv1Format()},
                             FakeHwMode::kFailInitEncode, &av1_stats)});

    livekit_ffi::VideoEncoderFactory vef(std::move(factories));
    auto av1_enc = vef.Create(env, MakeAv1Format("nvenc"));
    EXPECT(av1_enc != nullptr);
    if (av1_enc) {
      webrtc::VideoCodec codec;
      codec.codecType = webrtc::kVideoCodecAV1;
      codec.width = 320;
      codec.height = 240;
      codec.startBitrate = 500;
      codec.maxBitrate = 1000;
      codec.maxFramerate = 30;
      codec.numberOfSimulcastStreams = 0;
      EXPECT(av1_enc->InitEncode(&codec, settings) == WEBRTC_VIDEO_CODEC_ERROR);
      EXPECT(av1_stats.init_calls == 1);
      EXPECT(av1_enc->Release() == WEBRTC_VIDEO_CODEC_OK);
    }
  }
}

// 3. WebRTC APM 48 kHz internal processing rate & buffer/argument validation.
void TestApm48kHzAndBufferGuards() {
  livekit_ffi::AudioProcessingConfig cfg{
      .echo_canceller_enabled = true,
      .gain_controller_enabled = true,
      .high_pass_filter_enabled = true,
      .noise_suppression_enabled = true,
  };
  const webrtc::AudioProcessing::Config webrtc_cfg = cfg.ToWebrtcConfig();
  EXPECT(webrtc_cfg.pipeline.maximum_internal_processing_rate ==
         webrtc::AudioProcessing::kSampleRate48kHz);
  EXPECT(webrtc_cfg.pipeline.maximum_internal_processing_rate == 48000);

  // Confirm an underlying WebRTC AudioProcessing instance configured via
  // ToWebrtcConfig() actually runs internally at 48000 Hz on 48 kHz frames.
  {
    auto raw_apm = webrtc::BuiltinAudioProcessingBuilder().Build(
        webrtc::CreateEnvironment());
    EXPECT(raw_apm != nullptr);
    if (raw_apm) {
      raw_apm->ApplyConfig(webrtc_cfg);
      raw_apm->Initialize();
      std::vector<int16_t> in(480, 0);
      std::vector<int16_t> out(480, 0);
      const webrtc::StreamConfig sc(48000, 1);
      EXPECT(raw_apm->ProcessStream(in.data(), sc, sc, out.data()) ==
             webrtc::AudioProcessing::kNoError);
      EXPECT(raw_apm->proc_sample_rate_hz() == 48000);
    }
  }

  auto apm = livekit_ffi::create_apm(true, true, true, true);
  EXPECT(apm != nullptr);

  std::vector<int16_t> src_mono(480, 100);
  std::vector<int16_t> dst_mono(480, 0);
  std::vector<int16_t> src_stereo(960, 100);
  std::vector<int16_t> dst_stereo(960, 0);

  // Null pointers -> kNullPointerError.
  EXPECT(apm->process_stream(nullptr, 480, dst_mono.data(), 480, 48000, 1) ==
         webrtc::AudioProcessing::kNullPointerError);
  EXPECT(apm->process_stream(src_mono.data(), 480, nullptr, 480, 48000, 1) ==
         webrtc::AudioProcessing::kNullPointerError);
  EXPECT(apm->process_reverse_stream(nullptr, 480, dst_mono.data(), 480, 48000,
                                     1) ==
         webrtc::AudioProcessing::kNullPointerError);
  EXPECT(apm->process_reverse_stream(src_mono.data(), 480, nullptr, 480, 48000,
                                     1) ==
         webrtc::AudioProcessing::kNullPointerError);

  // Invalid sample rates -> kBadSampleRateError.
  EXPECT(apm->process_stream(src_mono.data(), 480, dst_mono.data(), 480, 7999,
                             1) ==
         webrtc::AudioProcessing::kBadSampleRateError);
  EXPECT(apm->process_stream(src_mono.data(), 480, dst_mono.data(), 480, 384001,
                             1) ==
         webrtc::AudioProcessing::kBadSampleRateError);
  EXPECT(apm->process_reverse_stream(src_mono.data(), 480, dst_mono.data(), 480,
                                     0, 1) ==
         webrtc::AudioProcessing::kBadSampleRateError);

  // Invalid channel counts -> kBadNumberChannelsError.
  EXPECT(apm->process_stream(src_mono.data(), 480, dst_mono.data(), 480, 48000,
                             0) ==
         webrtc::AudioProcessing::kBadNumberChannelsError);
  EXPECT(apm->process_stream(src_mono.data(), 480, dst_mono.data(), 480, 48000,
                             9) ==
         webrtc::AudioProcessing::kBadNumberChannelsError);
  EXPECT(apm->process_reverse_stream(src_mono.data(), 480, dst_mono.data(), 480,
                                     48000, -1) ==
         webrtc::AudioProcessing::kBadNumberChannelsError);

  // Short src_len / dst_len -> kBadDataLengthError.
  EXPECT(apm->process_stream(src_mono.data(), 479, dst_mono.data(), 480, 48000,
                             1) ==
         webrtc::AudioProcessing::kBadDataLengthError);
  EXPECT(apm->process_stream(src_mono.data(), 480, dst_mono.data(), 479, 48000,
                             1) ==
         webrtc::AudioProcessing::kBadDataLengthError);
  EXPECT(apm->process_reverse_stream(src_stereo.data(), 959, dst_stereo.data(),
                                     960, 48000, 2) ==
         webrtc::AudioProcessing::kBadDataLengthError);
  EXPECT(apm->process_reverse_stream(src_stereo.data(), 960, dst_stereo.data(),
                                     959, 48000, 2) ==
         webrtc::AudioProcessing::kBadDataLengthError);

  // Valid 48 kHz 10 ms frames succeed.
  EXPECT(apm->set_stream_delay_ms(20) == webrtc::AudioProcessing::kNoError);
  EXPECT(apm->process_reverse_stream(src_mono.data(), 480, dst_mono.data(), 480,
                                     48000, 1) ==
         webrtc::AudioProcessing::kNoError);
  EXPECT(apm->process_stream(src_mono.data(), 480, dst_mono.data(), 480, 48000,
                             1) == webrtc::AudioProcessing::kNoError);
  EXPECT(apm->process_reverse_stream(src_stereo.data(), 960, dst_stereo.data(),
                                     960, 48000, 2) ==
         webrtc::AudioProcessing::kNoError);
  EXPECT(apm->process_stream(src_stereo.data(), 960, dst_stereo.data(), 960,
                             48000, 2) == webrtc::AudioProcessing::kNoError);
}

// 4. MFT Annex-B SPS/PPS caching & IDR prepending helper.
void TestMftAnnexBSpsPpsCache() {
  webrtc::mft_detail::MftAnnexBSpsPpsCache cache;
  EXPECT(!cache.HasSpsAndPps());

  // Seed from a sequence header using 3-byte start codes.
  const std::vector<uint8_t> seq_hdr = {
      0x00, 0x00, 0x01, 0x67, 0x42, 0xe0, 0x1f,  // SPS
      0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80,  // PPS
  };
  const auto seq_summary = cache.UpdateFromAnnexB(seq_hdr);
  EXPECT(seq_summary.has_sps);
  EXPECT(seq_summary.has_pps);
  EXPECT(!seq_summary.has_idr);
  EXPECT(cache.HasSpsAndPps());
  EXPECT(cache.sps().size() == 8 && cache.sps()[3] == 0x01 &&
         cache.sps()[4] == 0x67);
  EXPECT(cache.pps().size() == 8 && cache.pps()[3] == 0x01 &&
         cache.pps()[4] == 0x68);

  // Subsequent IDR omitting SPS/PPS gets normalized SPS + PPS prepended.
  std::vector<uint8_t> bare_idr = {0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84};
  bool is_idr = false;
  EXPECT(cache.EnsureSpsPpsOnIdr(bare_idr, &is_idr) == true);
  EXPECT(is_idr == true);
  const auto nalus = webrtc::H264::FindNaluIndices(bare_idr);
  EXPECT(nalus.size() == 3);
  if (nalus.size() == 3) {
    EXPECT(webrtc::H264::ParseNaluType(bare_idr[nalus[0].payload_start_offset]) ==
           webrtc::H264::kSps);
    EXPECT(webrtc::H264::ParseNaluType(bare_idr[nalus[1].payload_start_offset]) ==
           webrtc::H264::kPps);
    EXPECT(webrtc::H264::ParseNaluType(bare_idr[nalus[2].payload_start_offset]) ==
           webrtc::H264::kIdr);
  }

  // P-frame is left untouched.
  std::vector<uint8_t> p_slice = {0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0x01};
  const auto p_orig = p_slice;
  is_idr = true;
  EXPECT(cache.EnsureSpsPpsOnIdr(p_slice, &is_idr) == false);
  EXPECT(is_idr == false);
  EXPECT(p_slice == p_orig);

  // IDR with SPS present but PPS missing inserts PPS right after SPS.
  std::vector<uint8_t> sps_idr = {
      0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xe0, 0x28,  // updated SPS
      0x00, 0x00, 0x00, 0x01, 0x65, 0x88,              // IDR
  };
  EXPECT(cache.EnsureSpsPpsOnIdr(sps_idr, &is_idr) == true);
  EXPECT(is_idr == true);
  const auto sps_idr_nalus = webrtc::H264::FindNaluIndices(sps_idr);
  EXPECT(sps_idr_nalus.size() == 3);
  if (sps_idr_nalus.size() == 3) {
    EXPECT(webrtc::H264::ParseNaluType(
               sps_idr[sps_idr_nalus[0].payload_start_offset]) ==
           webrtc::H264::kSps);
    EXPECT(sps_idr[sps_idr_nalus[0].payload_start_offset + 3] == 0x28);
    EXPECT(webrtc::H264::ParseNaluType(
               sps_idr[sps_idr_nalus[1].payload_start_offset]) ==
           webrtc::H264::kPps);
    EXPECT(webrtc::H264::ParseNaluType(
               sps_idr[sps_idr_nalus[2].payload_start_offset]) ==
           webrtc::H264::kIdr);
  }

  // IDR already containing both SPS and PPS is not modified.
  std::vector<uint8_t> complete_idr = sps_idr;
  EXPECT(cache.EnsureSpsPpsOnIdr(complete_idr, &is_idr) == false);
  EXPECT(is_idr == true);
  EXPECT(complete_idr == sps_idr);

  cache.Clear();
  EXPECT(!cache.HasSps());
  EXPECT(!cache.HasPps());
}

// 5. VA-API rc_params_dirty / clamping / HRD / time_scale helpers.
void TestVaapiRcHelper() {
  EXPECT(livekit_ffi::kVaapiNumUnitsInTick == 1u);
  EXPECT(livekit_ffi::ComputeVaapiTimeScale(30) == 60u);
  EXPECT(livekit_ffi::ComputeVaapiTimeScale(60) == 120u);
  EXPECT(livekit_ffi::ComputeVaapiTimeScale(15) == 30u);
  EXPECT(livekit_ffi::ComputeVaapiTimeScale(0) == 2u);
  EXPECT(livekit_ffi::ComputeVaapiTimeScale(-5) == 2u);

  constexpr int kFakeVaRcCbr = 2;
  constexpr int kFakeVaRcVbr = 4;
  EXPECT(livekit_ffi::ComputeVaapiTargetPercentage(kFakeVaRcCbr, kFakeVaRcCbr) ==
         100u);
  EXPECT(livekit_ffi::ComputeVaapiTargetPercentage(kFakeVaRcVbr, kFakeVaRcCbr) ==
         80u);
  EXPECT(livekit_ffi::ComputeVaapiHrdBufferSize(2500000u) == 2500000u);
  EXPECT(livekit_ffi::ComputeVaapiHrdBufferSize(0u) == 1u);
  EXPECT(livekit_ffi::ComputeVaapiHrdInitialFullness(2500000u) == 1250000u);

  int fps = 30;
  uint32_t bps = 2000000u;
  bool dirty = false;

  // Identical rate update keeps dirty false.
  EXPECT(livekit_ffi::ApplyVaapiRateUpdate(fps, bps, dirty, 30, 2000000) ==
         false);
  EXPECT(dirty == false);

  // Bitrate change marks dirty = true.
  EXPECT(livekit_ffi::ApplyVaapiRateUpdate(fps, bps, dirty, 30, 4500000) ==
         true);
  EXPECT(dirty == true);
  EXPECT(fps == 30);
  EXPECT(bps == 4500000u);

  // Simulate render_rate_control_misc() clearing dirty, then change fps.
  dirty = false;
  EXPECT(livekit_ffi::ApplyVaapiRateUpdate(fps, bps, dirty, 60, 4500000) ==
         true);
  EXPECT(dirty == true);
  EXPECT(fps == 60);
  EXPECT(bps == 4500000u);

  // Non-positive values clamp to >= 1.
  dirty = false;
  EXPECT(livekit_ffi::ApplyVaapiRateUpdate(fps, bps, dirty, 0, -100) == true);
  EXPECT(dirty == true);
  EXPECT(fps == 1);
  EXPECT(bps == 1u);
}

}  // namespace

int main() {
  const struct {
    const char* name;
    void (*run)();
  } tests[] = {
      {"VideoEncoderFactoryHwFallbackToOpenH264",
       TestVideoEncoderFactoryHwFallbackToOpenH264},
      {"VideoEncoderFactoryDualGpuPriorityAndExclusions",
       TestVideoEncoderFactoryDualGpuPriorityAndExclusions},
      {"Apm48kHzAndBufferGuards", TestApm48kHzAndBufferGuards},
      {"MftAnnexBSpsPpsCache", TestMftAnnexBSpsPpsCache},
      {"VaapiRcHelper", TestVaapiRcHelper},
  };

  int failed_tests = 0;
  for (const auto& test : tests) {
    const int before = g_failures;
    test.run();
    const bool ok = g_failures == before;
    failed_tests += !ok;
    std::printf("[%s] %s\n", ok ? "PASS" : "FAIL", test.name);
  }
  const int total = static_cast<int>(sizeof(tests) / sizeof(tests[0]));
  std::printf("%d passed, %d failed\n", total - failed_tests, failed_tests);
  return failed_tests ? 1 : 0;
}
