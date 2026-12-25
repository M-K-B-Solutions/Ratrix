// RATRIX PATCH (Slice 1): regression tests for Windows non-NVIDIA / CUDA error
// handling, NVDEC factory gating, and H.264 software decoder fallback.
//
// Compiles the real cuda_context.cpp, nvidia_decoder_factory.cpp,
// h264_decoder_impl.cpp, h265_decoder_impl.cpp, NvDecoder.cpp, and
// video_decoder_factory.cpp against in-process fake CUDA/cuvid entry points and
// libwebrtc.a (hermetic libc++). Requires no GPU and works with either
// $CUDA_HOME/include or src/nvidia/tests/shims for cuda.h.
//
// Example build & run from repository root (Linux, after cargo check has
// populated target/debug/build/scratch/*/out/livekit_webrtc):
//   WEBRTC_DIR=$(find target -maxdepth 10 -type d -name linux-x64-release | head -n 1)
//   mkdir -p /tmp/nv_test_libs
//   cc -shared -x c /dev/null -o /tmp/nv_test_libs/libcuda.so.1
//   cc -shared -x c /dev/null -o /tmp/nv_test_libs/libnvcuvid.so.1
//   clang++ -std=c++20 -nostdinc++ \
//     -isystem "$WEBRTC_DIR/include/third_party/libc++/src/include" \
//     -isystem "$WEBRTC_DIR/include/third_party/libc++abi/src/include" \
//     -I "$WEBRTC_DIR/include/buildtools/third_party/libc++" \
//     -I "$WEBRTC_DIR/include" \
//     -I "$WEBRTC_DIR/include/third_party/abseil-cpp" \
//     -I "$WEBRTC_DIR/include/third_party/libyuv/include" \
//     -I vendor/webrtc-sys/include \
//     -I vendor/webrtc-sys/src \
//     -I vendor/webrtc-sys/src/nvidia \
//     -I vendor/webrtc-sys/src/nvidia/NvCodec/include \
//     -I vendor/webrtc-sys/src/nvidia/NvCodec/NvCodec \
//     -I vendor/webrtc-sys/src/nvidia/tests/shims \
//     -D_LIBCPP_HARDENING_MODE=_LIBCPP_HARDENING_MODE_EXTENSIVE \
//     -D_LIBCPP_DISABLE_VISIBILITY_ANNOTATIONS \
//     -D_LIBCXXABI_DISABLE_VISIBILITY_ANNOTATIONS \
//     -DWEBRTC_POSIX -DWEBRTC_LINUX -DWEBRTC_USE_H264 \
//     -DRTC_DAV1D_IN_INTERNAL_DECODER_FACTORY -DUSE_NVIDIA_VIDEO_CODEC=1 \
//     vendor/webrtc-sys/src/nvidia/tests/nv_cuda_fallback_test.cpp \
//     vendor/webrtc-sys/src/nvidia/cuda_context.cpp \
//     vendor/webrtc-sys/src/nvidia/nvidia_decoder_factory.cpp \
//     vendor/webrtc-sys/src/nvidia/h264_decoder_impl.cpp \
//     vendor/webrtc-sys/src/nvidia/h265_decoder_impl.cpp \
//     vendor/webrtc-sys/src/nvidia/NvCodec/NvCodec/NvDecoder/NvDecoder.cpp \
//     vendor/webrtc-sys/src/video_decoder_factory.cpp \
//     "$WEBRTC_DIR/lib/libwebrtc.a" -ldl -lpthread -lm -lrt \
//     -o /tmp/nv_cuda_fallback_test && \
//   LD_LIBRARY_PATH=/tmp/nv_test_libs /tmp/nv_cuda_fallback_test

#include <cuda.h>

#include <cstdio>
#include <cstring>
#include <memory>
#include <string>

#include "api/environment/environment_factory.h"
#include "api/video/encoded_image.h"
#include "api/video_codecs/h264_profile_level_id.h"
#include "api/video_codecs/sdp_video_format.h"
#include "api/video_codecs/video_decoder.h"
#include "api/video_codecs/video_decoder_software_fallback_wrapper.h"
#include "livekit/video_decoder_factory.h"
#include "modules/video_coding/codecs/h264/include/h264.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "nvidia/cuda_context.h"
#include "nvidia/nvidia_decoder_factory.h"
#include "nvidia/nvidia_win_adapter.h"
#include "nvcuvid.h"

namespace {

int g_failures = 0;

#define EXPECT(cond)                                                  \
  do {                                                                \
    if (!(cond)) {                                                    \
      ++g_failures;                                                   \
      std::printf("  FAILED %s:%d: %s\n", __FILE__, __LINE__, #cond); \
    }                                                                 \
  } while (0)

struct FakeCudaState {
  CUresult driver_version_res = CUDA_SUCCESS;
  int driver_version = 12080;
  CUresult init_res = CUDA_SUCCESS;
  CUresult device_count_res = CUDA_SUCCESS;
  int device_count = 0;
  CUresult device_get_res = CUDA_SUCCESS;
  CUresult device_name_res = CUDA_SUCCESS;
  CUresult ctx_create_res = CUDA_SUCCESS;
  CUresult ctx_destroy_res = CUDA_SUCCESS;
  int init_calls = 0;
  int device_count_calls = 0;
  int ctx_create_calls = 0;
  int ctx_destroy_calls = 0;
  CUcontext current_ctx = nullptr;
} g_cuda;

int g_dummy_ctx_token = 0x10DE;

void ResetFakeCuda() {
  g_cuda = FakeCudaState{};
}

}  // namespace

extern "C" {

CUresult CUDAAPI cuGetErrorName(CUresult error, const char** pStr) {
  if (!pStr) {
    return CUDA_ERROR_INVALID_VALUE;
  }
  switch (error) {
    case CUDA_SUCCESS:
      *pStr = "CUDA_SUCCESS";
      return CUDA_SUCCESS;
    case CUDA_ERROR_NO_DEVICE:
      *pStr = "CUDA_ERROR_NO_DEVICE";
      return CUDA_SUCCESS;
    case CUDA_ERROR_OUT_OF_MEMORY:
      *pStr = "CUDA_ERROR_OUT_OF_MEMORY";
      return CUDA_SUCCESS;
    case CUDA_ERROR_NOT_INITIALIZED:
      *pStr = "CUDA_ERROR_NOT_INITIALIZED";
      return CUDA_SUCCESS;
    default:
      *pStr = "CUDA_ERROR_UNKNOWN";
      return CUDA_SUCCESS;
  }
}

CUresult CUDAAPI cuDriverGetVersion(int* driverVersion) {
  if (g_cuda.driver_version_res != CUDA_SUCCESS) {
    return g_cuda.driver_version_res;
  }
  if (driverVersion) {
    *driverVersion = g_cuda.driver_version;
  }
  return CUDA_SUCCESS;
}

CUresult CUDAAPI cuInit(unsigned int) {
  ++g_cuda.init_calls;
  return g_cuda.init_res;
}

CUresult CUDAAPI cuDeviceGetCount(int* count) {
  ++g_cuda.device_count_calls;
  if (g_cuda.device_count_res != CUDA_SUCCESS) {
    return g_cuda.device_count_res;
  }
  if (count) {
    *count = g_cuda.device_count;
  }
  return CUDA_SUCCESS;
}

CUresult CUDAAPI cuDeviceGet(CUdevice* device, int ordinal) {
  if (g_cuda.device_get_res != CUDA_SUCCESS) {
    return g_cuda.device_get_res;
  }
  if (device) {
    *device = ordinal;
  }
  return CUDA_SUCCESS;
}

CUresult CUDAAPI cuDeviceGetName(char* name, int len, CUdevice) {
  if (g_cuda.device_name_res != CUDA_SUCCESS) {
    return g_cuda.device_name_res;
  }
  if (name && len > 0) {
    std::snprintf(name, static_cast<size_t>(len), "Fake NVIDIA GPU");
  }
  return CUDA_SUCCESS;
}

CUresult CUDAAPI cuDeviceGetAttribute(int* pi, CUdevice_attribute, CUdevice) {
  if (pi) {
    *pi = 8;
  }
  return CUDA_SUCCESS;
}

#if CUDA_VERSION >= 13000
CUresult CUDAAPI cuCtxCreate(CUcontext* pctx,
                             CUctxCreateParams*,
                             unsigned int,
                             CUdevice) {
#else
CUresult CUDAAPI cuCtxCreate(CUcontext* pctx, unsigned int, CUdevice) {
#endif
  ++g_cuda.ctx_create_calls;
  if (g_cuda.ctx_create_res != CUDA_SUCCESS) {
    if (pctx) {
      *pctx = nullptr;
    }
    return g_cuda.ctx_create_res;
  }
  auto ctx = reinterpret_cast<CUcontext>(&g_dummy_ctx_token);
  g_cuda.current_ctx = ctx;
  if (pctx) {
    *pctx = ctx;
  }
  return CUDA_SUCCESS;
}

CUresult CUDAAPI cuCtxDestroy(CUcontext ctx) {
  ++g_cuda.ctx_destroy_calls;
  if (g_cuda.current_ctx == ctx) {
    g_cuda.current_ctx = nullptr;
  }
  return g_cuda.ctx_destroy_res;
}

CUresult CUDAAPI cuCtxPushCurrent(CUcontext ctx) {
  g_cuda.current_ctx = ctx;
  return CUDA_SUCCESS;
}

CUresult CUDAAPI cuCtxPopCurrent(CUcontext* pctx) {
  if (pctx) {
    *pctx = g_cuda.current_ctx;
  }
  g_cuda.current_ctx = nullptr;
  return CUDA_SUCCESS;
}

CUresult CUDAAPI cuCtxSetCurrent(CUcontext ctx) {
  g_cuda.current_ctx = ctx;
  return CUDA_SUCCESS;
}

CUresult CUDAAPI cuCtxGetCurrent(CUcontext* pctx) {
  if (pctx) {
    *pctx = g_cuda.current_ctx;
  }
  return CUDA_SUCCESS;
}

CUresult CUDAAPI cuCtxGetDevice(CUdevice* device) {
  if (device) {
    *device = 0;
  }
  return CUDA_SUCCESS;
}

CUresult CUDAAPI cuMemAlloc(CUdeviceptr*, size_t) {
  return CUDA_ERROR_NOT_SUPPORTED;
}
CUresult CUDAAPI cuMemAllocPitch(CUdeviceptr*,
                                 size_t*,
                                 size_t,
                                 size_t,
                                 unsigned int) {
  return CUDA_ERROR_NOT_SUPPORTED;
}
CUresult CUDAAPI cuMemFree(CUdeviceptr) { return CUDA_SUCCESS; }
CUresult CUDAAPI cuMemcpy2DAsync(const CUDA_MEMCPY2D*, CUstream) {
  return CUDA_SUCCESS;
}
CUresult CUDAAPI cuStreamCreate(CUstream*, unsigned int) {
  return CUDA_SUCCESS;
}
CUresult CUDAAPI cuStreamSynchronize(CUstream) { return CUDA_SUCCESS; }
CUresult CUDAAPI cuStreamDestroy(CUstream) { return CUDA_SUCCESS; }

// Minimal cuvid stubs required when linking NvDecoder.cpp.
CUresult CUDAAPI cuvidGetDecoderCaps(CUVIDDECODECAPS* caps) {
  if (caps) {
    caps->bIsSupported = 0;
  }
  return CUDA_ERROR_NO_DEVICE;
}
CUresult CUDAAPI cuvidCreateDecoder(CUvideodecoder*, CUVIDDECODECREATEINFO*) {
  return CUDA_ERROR_NO_DEVICE;
}
CUresult CUDAAPI cuvidDestroyDecoder(CUvideodecoder) { return CUDA_SUCCESS; }
CUresult CUDAAPI cuvidReconfigureDecoder(CUvideodecoder,
                                         CUVIDRECONFIGUREDECODERINFO*) {
  return CUDA_ERROR_NO_DEVICE;
}
CUresult CUDAAPI cuvidDecodePicture(CUvideodecoder, CUVIDPICPARAMS*) {
  return CUDA_ERROR_NO_DEVICE;
}
CUresult CUDAAPI cuvidGetDecodeStatus(CUvideodecoder,
                                      int,
                                      CUVIDGETDECODESTATUS*) {
  return CUDA_ERROR_NO_DEVICE;
}
CUresult CUDAAPI cuvidMapVideoFrame(CUvideodecoder,
                                    int,
                                    unsigned long long*,
                                    unsigned int*,
                                    CUVIDPROCPARAMS*) {
  return CUDA_ERROR_NO_DEVICE;
}
CUresult CUDAAPI cuvidUnmapVideoFrame(CUvideodecoder, unsigned long long) {
  return CUDA_SUCCESS;
}
CUresult CUDAAPI cuvidCtxLockCreate(CUvideoctxlock*, CUcontext) {
  return CUDA_ERROR_NO_DEVICE;
}
CUresult CUDAAPI cuvidCtxLockDestroy(CUvideoctxlock) { return CUDA_SUCCESS; }
CUresult CUDAAPI cuvidCreateVideoParser(CUvideoparser*, CUVIDPARSERPARAMS*) {
  return CUDA_ERROR_NO_DEVICE;
}
CUresult CUDAAPI cuvidParseVideoData(CUvideoparser, CUVIDSOURCEDATAPACKET*) {
  return CUDA_ERROR_NO_DEVICE;
}
CUresult CUDAAPI cuvidDestroyVideoParser(CUvideoparser) { return CUDA_SUCCESS; }

}  // extern "C"

namespace {

// 1. Regression test for CUCTX_CUDA_CALL_ERROR bool-return bug and
//    CudaContext::IsAvailable() / Initialize() failure safety.
void TestCudaContextErrorMacroReturnsFalse() {
  auto* ctx = livekit_ffi::CudaContext::GetInstance();

  // Case A: cuDriverGetVersion returns CUDA_ERROR_NO_DEVICE (non-zero CUresult).
  // Previously CUCTX_CUDA_CALL_ERROR returned err__ which converted to bool true!
  ResetFakeCuda();
  g_cuda.driver_version_res = CUDA_ERROR_NO_DEVICE;
  EXPECT(livekit_ffi::CudaContext::IsAvailable() == false);
  EXPECT(ctx->Initialize() == false);
  EXPECT(ctx->IsInitialized() == false);

  // Case B: driver version too old.
  ResetFakeCuda();
  g_cuda.driver_version = 10020;
  EXPECT(livekit_ffi::CudaContext::IsAvailable() == false);
  EXPECT(ctx->Initialize() == false);
  EXPECT(ctx->IsInitialized() == false);

  // Case C: cuInit fails with CUDA_ERROR_NO_DEVICE.
  ResetFakeCuda();
  g_cuda.init_res = CUDA_ERROR_NO_DEVICE;
  EXPECT(livekit_ffi::CudaContext::IsAvailable() == false);
  EXPECT(ctx->Initialize() == false);
  EXPECT(ctx->IsInitialized() == false);

  // Case D: 0 CUDA devices found.
  ResetFakeCuda();
  g_cuda.device_count = 0;
  EXPECT(livekit_ffi::CudaContext::IsAvailable() == false);
  EXPECT(ctx->Initialize() == false);
  EXPECT(ctx->IsInitialized() == false);

  // Case E: negative device count.
  ResetFakeCuda();
  g_cuda.device_count = -1;
  EXPECT(livekit_ffi::CudaContext::IsAvailable() == false);
  EXPECT(ctx->Initialize() == false);
  EXPECT(ctx->IsInitialized() == false);

  // Case F: cuDeviceGet / cuDeviceGetName / cuCtxCreate errors via
  // CUCTX_CUDA_CALL_ERROR must all return false and leave no poisoned state.
  ResetFakeCuda();
  g_cuda.device_count = 1;
  g_cuda.device_get_res = CUDA_ERROR_NO_DEVICE;
  EXPECT(ctx->Initialize() == false);
  EXPECT(ctx->IsInitialized() == false);

  ResetFakeCuda();
  g_cuda.device_count = 1;
  g_cuda.device_name_res = CUDA_ERROR_INVALID_VALUE;
  EXPECT(ctx->Initialize() == false);
  EXPECT(ctx->IsInitialized() == false);

  ResetFakeCuda();
  g_cuda.device_count = 1;
  g_cuda.ctx_create_res = CUDA_ERROR_OUT_OF_MEMORY;
  EXPECT(ctx->Initialize() == false);
  EXPECT(ctx->IsInitialized() == false);

  // Case G: happy path initializes and cleans up via Shutdown().
  ResetFakeCuda();
  g_cuda.device_count = 1;
  EXPECT(livekit_ffi::CudaContext::IsAvailable() == true);
  EXPECT(ctx->Initialize() == true);
  EXPECT(ctx->IsInitialized() == true);
  EXPECT(g_cuda.ctx_create_calls == 1);
  ctx->Shutdown();
  EXPECT(ctx->IsInitialized() == false);
  EXPECT(g_cuda.ctx_destroy_calls == 1);
}

// 2. Regression test for NvidiaVideoDecoderFactory::Create() returning nullptr
//    when CUDA has 0 devices, while preserving P08 (no cuInit during
//    IsSupported() / constructor) and VideoDecoderFactory fallback to FFmpeg.
void TestNvidiaDecoderFactoryCreateReturnsNullWhenZeroDevices() {
  ResetFakeCuda();
  g_cuda.device_count = 0;

  const webrtc::Environment env = webrtc::CreateEnvironment();

  // P08 invariant: IsSupported() and constructor must NOT call cuInit().
  (void)webrtc::NvidiaVideoDecoderFactory::IsSupported();
  webrtc::NvidiaVideoDecoderFactory nv_factory;
  EXPECT(g_cuda.init_calls == 0);

  const webrtc::SdpVideoFormat h264 = webrtc::CreateH264Format(
      webrtc::H264Profile::kProfileConstrainedBaseline,
      webrtc::H264Level::kLevel5_1, "1");
  const webrtc::SdpVideoFormat h265("H265");

  // Create() must return nullptr when CUDA reports 0 devices.
  EXPECT(nv_factory.Create(env, h264) == nullptr);
  EXPECT(nv_factory.Create(env, h265) == nullptr);

  // When runtime files are present (so supported_formats_ was populated),
  // verify CachedNvdecProbe() ran once and queried cuDeviceGetCount() == 0.
  if (!nv_factory.GetSupportedFormats().empty()) {
    EXPECT(g_cuda.init_calls == 1);
    EXPECT(g_cuda.device_count_calls == 1);
  }

  // End-to-end VideoDecoderFactory::Create() must fall through to FFmpeg H.264.
  livekit_ffi::VideoDecoderFactory vdf;
  auto fallback_decoder = vdf.Create(env, h264);
  EXPECT(fallback_decoder != nullptr);
  if (fallback_decoder) {
    webrtc::VideoDecoder::Settings settings;
    settings.set_codec_type(webrtc::kVideoCodecH264);
    EXPECT(fallback_decoder->Configure(settings) == true);
    const auto info = fallback_decoder->GetDecoderInfo();
    EXPECT(info.is_hardware_accelerated == false);
    EXPECT(fallback_decoder->Release() == WEBRTC_VIDEO_CODEC_OK);
  }
}

class FailingHwH264Decoder : public webrtc::VideoDecoder {
 public:
  explicit FailingHwH264Decoder(int* configure_calls, bool fail_configure)
      : configure_calls_(configure_calls), fail_configure_(fail_configure) {}

  bool Configure(const Settings&) override {
    ++(*configure_calls_);
    return !fail_configure_;
  }

  int32_t Decode(const webrtc::EncodedImage&, int64_t) override {
    return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
  }

  int32_t RegisterDecodeCompleteCallback(
      webrtc::DecodedImageCallback*) override {
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Release() override { return WEBRTC_VIDEO_CODEC_OK; }

  DecoderInfo GetDecoderInfo() const override {
    DecoderInfo info;
    info.implementation_name = "FakeFailingNVDEC";
    info.is_hardware_accelerated = true;
    return info;
  }

 private:
  int* configure_calls_;
  bool fail_configure_;
};

// 3. Regression test for CreateVideoDecoderSoftwareFallbackWrapper recovering
//    to FFmpeg when hardware Configure() fails (or Decode() requests fallback).
void TestSoftwareFallbackWrapperRecoversToFfmpeg() {
  const webrtc::Environment env = webrtc::CreateEnvironment();
  webrtc::VideoDecoder::Settings settings;
  settings.set_codec_type(webrtc::kVideoCodecH264);

  // Case A: HW Configure() returns false -> immediate fallback to FFmpeg.
  {
    int hw_configure_calls = 0;
    auto sw_decoder = webrtc::H264Decoder::Create();
    EXPECT(sw_decoder != nullptr);
    auto hw_decoder = std::make_unique<FailingHwH264Decoder>(
        &hw_configure_calls, /*fail_configure=*/true);
    auto wrapped = webrtc::CreateVideoDecoderSoftwareFallbackWrapper(
        env, std::move(sw_decoder), std::move(hw_decoder));
    EXPECT(wrapped != nullptr);
    EXPECT(wrapped->Configure(settings) == true);
    EXPECT(hw_configure_calls == 1);

    const auto info = wrapped->GetDecoderInfo();
    EXPECT(info.is_hardware_accelerated == false);
    EXPECT(info.implementation_name.find("FFmpeg") != std::string::npos);
    EXPECT(wrapped->Release() == WEBRTC_VIDEO_CODEC_OK);
  }

  // Case B: HW Configure() succeeds, then runtime Decode() requests fallback.
  {
    int hw_configure_calls = 0;
    auto sw_decoder = webrtc::H264Decoder::Create();
    EXPECT(sw_decoder != nullptr);
    auto hw_decoder = std::make_unique<FailingHwH264Decoder>(
        &hw_configure_calls, /*fail_configure=*/false);
    auto wrapped = webrtc::CreateVideoDecoderSoftwareFallbackWrapper(
        env, std::move(sw_decoder), std::move(hw_decoder));
    EXPECT(wrapped != nullptr);
    EXPECT(wrapped->Configure(settings) == true);
    EXPECT(hw_configure_calls == 1);
    EXPECT(wrapped->GetDecoderInfo().is_hardware_accelerated == true);

    webrtc::EncodedImage dummy_image;
    uint8_t dummy_payload[4] = {0, 0, 0, 1};
    dummy_image.SetEncodedData(
        webrtc::EncodedImageBuffer::Create(dummy_payload, sizeof(dummy_payload)));
    dummy_image._frameType = webrtc::VideoFrameType::kVideoFrameKey;
    (void)wrapped->Decode(dummy_image, /*render_time_ms=*/0);

    const auto info = wrapped->GetDecoderInfo();
    EXPECT(info.is_hardware_accelerated == false);
    EXPECT(info.implementation_name.find("FFmpeg") != std::string::npos);
    EXPECT(wrapped->Release() == WEBRTC_VIDEO_CODEC_OK);
  }
}

// 4. Unit test for Windows NVIDIA PCI adapter filter predicate.
void TestWindowsAdapterPredicate() {
  EXPECT(livekit_ffi::IsHardwareNvidiaAdapterDesc(0x10DE, false) == true);
  EXPECT(livekit_ffi::IsHardwareNvidiaAdapterDesc(0x10DE, true) == false);
  EXPECT(livekit_ffi::IsHardwareNvidiaAdapterDesc(0x1002, false) == false);
  EXPECT(livekit_ffi::IsHardwareNvidiaAdapterDesc(0x8086, false) == false);
  EXPECT(livekit_ffi::IsHardwareNvidiaAdapterDesc(0x1414, true) == false);
}

}  // namespace

int main() {
  const struct {
    const char* name;
    void (*run)();
  } tests[] = {
      {"CudaContextErrorMacroReturnsFalse",
       TestCudaContextErrorMacroReturnsFalse},
      {"NvidiaDecoderFactoryCreateReturnsNullWhenZeroDevices",
       TestNvidiaDecoderFactoryCreateReturnsNullWhenZeroDevices},
      {"SoftwareFallbackWrapperRecoversToFfmpeg",
       TestSoftwareFallbackWrapperRecoversToFfmpeg},
      {"WindowsAdapterPredicate", TestWindowsAdapterPredicate},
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
