// RATRIX PATCH (v0.4.6): regression test for NvDecoder resolution changes.
//
// Runs the real NvDecoder.cpp against an in-process fake of the CUDA / cuvid entry
// points, so it needs cuda.h but no GPU or driver. The fake parser replays scripted
// callback orders (the first one was traced on real NVDEC) and the fake cuMemcpy2D
// checks every copy against the size of the buffer it targets.
//
// Not part of the crate build. From vendor/webrtc-sys:
//   c++ -std=c++20 -I$CUDA_HOME/include -Isrc/nvidia/NvCodec/include \
//     -Isrc/nvidia/NvCodec/NvCodec \
//     src/nvidia/tests/nv_decoder_reconfigure_test.cpp \
//     src/nvidia/NvCodec/NvCodec/NvDecoder/NvDecoder.cpp -o /tmp/nvdec_test && /tmp/nvdec_test

#include <cuda.h>

#include <cstdio>
#include <cstdlib>
#include <functional>
#include <map>
#include <memory>
#include <new>
#include <vector>

#include "NvDecoder/NvDecoder.h"

namespace {

int g_failures = 0;

#define EXPECT(cond)                                              \
  do {                                                            \
    if (!(cond)) {                                                \
      ++g_failures;                                               \
      std::printf("  FAILED %s:%d: %s\n", __FILE__, __LINE__, #cond); \
    }                                                             \
  } while (0)

// Sizes of the large arrays currently allocated with new[] (NvDecoder's host
// frame buffers). Fixed storage: operator new[] must not allocate through it.
constexpr size_t kTrackedMin = 64 * 1024;
struct Allocation {
  uint8_t* data;
  size_t size;
};
Allocation g_allocations[64];

int LiveFrameBuffers() {
  int live = 0;
  for (const Allocation& a : g_allocations)
    live += a.data != nullptr;
  return live;
}

struct FakeDecoder {
  CUVIDPARSERPARAMS parser = {};
  unsigned long max_width = 0, max_height = 0;
  unsigned long target_width = 0, target_height = 0;
  int creates = 0, reconfigures = 0;
  bool fail_create = false, fail_reconfigure = false;
  std::function<void()> script;  // Callbacks fired by the next parse call.
} g_fake;

void Sequence(int width, int height) {
  CUVIDEOFORMAT format = {};
  format.codec = cudaVideoCodec_H264;
  format.frame_rate = {30, 1};
  format.progressive_sequence = 1;
  format.min_num_decode_surfaces = 4;
  format.coded_width = (width + 15) & ~15;
  format.coded_height = (height + 15) & ~15;
  format.display_area.right = width;
  format.display_area.bottom = height;
  format.chroma_format = cudaVideoChromaFormat_420;
  g_fake.parser.pfnSequenceCallback(g_fake.parser.pUserData, &format);
}

void Display(int64_t timestamp) {
  CUVIDPARSERDISPINFO info = {};
  info.progressive_frame = 1;
  info.timestamp = timestamp;
  g_fake.parser.pfnDisplayPicture(g_fake.parser.pUserData, &info);
}

}  // namespace

void* operator new[](size_t size) {
  void* p = std::malloc(size ? size : 1);
  if (!p)
    throw std::bad_alloc();
  if (size >= kTrackedMin) {
    for (Allocation& a : g_allocations) {
      if (!a.data) {
        a = {static_cast<uint8_t*>(p), size};
        break;
      }
    }
  }
  return p;
}
void operator delete[](void* p) noexcept {
  for (Allocation& a : g_allocations) {
    if (p && a.data == p)
      a = {};
  }
  std::free(p);
}
void operator delete[](void* p, size_t) noexcept {
  operator delete[](p);
}

extern "C" {

CUresult CUDAAPI cuGetErrorName(CUresult, const char** name) {
  *name = "fake";
  return CUDA_SUCCESS;
}
CUresult CUDAAPI cuCtxPushCurrent(CUcontext) { return CUDA_SUCCESS; }
CUresult CUDAAPI cuCtxPopCurrent(CUcontext*) { return CUDA_SUCCESS; }
CUresult CUDAAPI cuStreamCreate(CUstream*, unsigned int) { return CUDA_SUCCESS; }
CUresult CUDAAPI cuStreamDestroy(CUstream) { return CUDA_SUCCESS; }
CUresult CUDAAPI cuStreamSynchronize(CUstream) { return CUDA_SUCCESS; }
CUresult CUDAAPI cuMemAlloc(CUdeviceptr*, size_t) { return CUDA_ERROR_NOT_SUPPORTED; }
CUresult CUDAAPI cuMemAllocPitch(CUdeviceptr*, size_t*, size_t, size_t, unsigned int) {
  return CUDA_ERROR_NOT_SUPPORTED;
}
CUresult CUDAAPI cuMemFree(CUdeviceptr) { return CUDA_SUCCESS; }

// Checks source and destination bounds instead of copying.
CUresult CUDAAPI cuMemcpy2DAsync(const CUDA_MEMCPY2D* m, CUstream) {
  const uint8_t* begin = static_cast<const uint8_t*>(m->dstHost);
  const uint8_t* end = begin + m->dstPitch * m->Height;
  bool in_bounds = false;
  for (const Allocation& a : g_allocations)
    in_bounds |= a.data && begin >= a.data && end <= a.data + a.size;
  EXPECT(in_bounds && "picture copied past its frame buffer");
  EXPECT(m->WidthInBytes <= g_fake.target_width && "read past the mapped surface");
  EXPECT(m->Height <= g_fake.target_height && "read past the mapped surface");
  return CUDA_SUCCESS;
}

CUresult CUDAAPI cuvidCtxLockCreate(CUvideoctxlock*, CUcontext) { return CUDA_SUCCESS; }
CUresult CUDAAPI cuvidCtxLockDestroy(CUvideoctxlock) { return CUDA_SUCCESS; }
CUresult CUDAAPI cuvidCreateVideoParser(CUvideoparser* parser, CUVIDPARSERPARAMS* params) {
  g_fake.parser = *params;
  *parser = reinterpret_cast<CUvideoparser>(&g_fake);
  return CUDA_SUCCESS;
}
CUresult CUDAAPI cuvidDestroyVideoParser(CUvideoparser) { return CUDA_SUCCESS; }
CUresult CUDAAPI cuvidParseVideoData(CUvideoparser, CUVIDSOURCEDATAPACKET*) {
  g_fake.script();
  return CUDA_SUCCESS;
}
CUresult CUDAAPI cuvidGetDecoderCaps(CUVIDDECODECAPS* caps) {
  caps->bIsSupported = 1;
  caps->nMaxWidth = caps->nMaxHeight = 8192;
  caps->nMaxMBCount = 262144;
  caps->nOutputFormatMask = 1 << cudaVideoSurfaceFormat_NV12;
  return CUDA_SUCCESS;
}
CUresult CUDAAPI cuvidCreateDecoder(CUvideodecoder* decoder, CUVIDDECODECREATEINFO* info) {
  if (g_fake.fail_create)
    return CUDA_ERROR_OUT_OF_MEMORY;
  ++g_fake.creates;
  g_fake.max_width = info->ulMaxWidth;
  g_fake.max_height = info->ulMaxHeight;
  g_fake.target_width = info->ulTargetWidth;
  g_fake.target_height = info->ulTargetHeight;
  *decoder = &g_fake;
  return CUDA_SUCCESS;
}
CUresult CUDAAPI cuvidDestroyDecoder(CUvideodecoder) { return CUDA_SUCCESS; }
CUresult CUDAAPI cuvidReconfigureDecoder(CUvideodecoder decoder,
                                         CUVIDRECONFIGUREDECODERINFO* info) {
  EXPECT(decoder != nullptr);
  EXPECT(info->ulWidth <= g_fake.max_width && info->ulHeight <= g_fake.max_height);
  if (!decoder || g_fake.fail_reconfigure)
    return CUDA_ERROR_INVALID_VALUE;
  ++g_fake.reconfigures;
  g_fake.target_width = info->ulTargetWidth;
  g_fake.target_height = info->ulTargetHeight;
  return CUDA_SUCCESS;
}
CUresult CUDAAPI cuvidDecodePicture(CUvideodecoder, CUVIDPICPARAMS*) { return CUDA_SUCCESS; }
CUresult CUDAAPI cuvidGetDecodeStatus(CUvideodecoder, int, CUVIDGETDECODESTATUS* status) {
  status->decodeStatus = cuvidDecodeStatus_Success;
  return CUDA_SUCCESS;
}
CUresult CUDAAPI cuvidMapVideoFrame(CUvideodecoder, int, unsigned long long* ptr,
                                    unsigned int* pitch, CUVIDPROCPARAMS*) {
  *ptr = 0x10000;
  *pitch = 8192;
  return CUDA_SUCCESS;
}
CUresult CUDAAPI cuvidUnmapVideoFrame(CUvideodecoder, unsigned long long) { return CUDA_SUCCESS; }

}  // extern "C"

namespace {

class Harness {
 public:
  Harness(int max_width, int max_height) {
    g_fake = FakeDecoder();
    decoder_ = std::make_unique<NvDecoder>(nullptr, false, cudaVideoCodec_H264, true, false,
                                           nullptr, nullptr, false, max_width, max_height);
  }
  ~Harness() {
    decoder_.reset();
    EXPECT(LiveFrameBuffers() == 0 && "leaked frame buffer");
  }
  NvDecoder* operator->() { return decoder_.get(); }

  // One Decode() call; returns the timestamps of the pictures it delivered after
  // checking that each buffer really has the geometry reported by the getters.
  std::vector<int64_t> Decode(std::function<void()> script) {
    static const uint8_t kPayload = 0;
    g_fake.script = std::move(script);
    const int count = decoder_->Decode(&kPayload, 1);
    std::vector<int64_t> timestamps;
    for (int i = 0; i < count; ++i) {
      int64_t timestamp = -1;
      const uint8_t* frame = decoder_->GetFrame(&timestamp);
      size_t size = 0;
      for (const Allocation& a : g_allocations) {
        if (a.data && a.data == frame)
          size = a.size;
      }
      EXPECT(size == static_cast<size_t>(decoder_->GetFrameSize()));
      timestamps.push_back(timestamp);
    }
    return timestamps;
  }

  bool HasSize(int width, int height) {
    return decoder_->GetWidth() == width && decoder_->GetHeight() == height;
  }

 private:
  std::unique_ptr<NvDecoder> decoder_;
};

using Timestamps = std::vector<int64_t>;

// The crash: old pictures are displayed by the Decode() that carries the new SPS,
// the sequence callback fires one Decode() later, the first new picture after that.
void UpscaleAfterFlushOfOldPictures(bool call_set_reconfig_params) {
  Harness d(1920, 1088);
  d.Decode([] { Sequence(1280, 720); });
  EXPECT(d.Decode([] { Display(0); }) == Timestamps{0});
  if (call_set_reconfig_params)
    d->setReconfigParams(nullptr, nullptr);
  EXPECT(d.Decode([] { Display(1); Display(2); }) == (Timestamps{1, 2}));
  EXPECT(d.HasSize(1280, 720));
  EXPECT(d.Decode([] { Sequence(1920, 1080); }).empty());
  EXPECT(d.Decode([] { Display(3); }) == Timestamps{3});
  EXPECT(d.HasSize(1920, 1080));
  EXPECT(g_fake.reconfigures == 1 && g_fake.creates == 1);
}
void UpscaleReconfigure() { UpscaleAfterFlushOfOldPictures(false); }
void UpscaleReconfigureWithExternalRequest() { UpscaleAfterFlushOfOldPictures(true); }

void DownscaleReconfigure() {
  Harness d(0, 0);
  d.Decode([] { Sequence(1920, 1080); Display(0); });
  d.Decode([] { Sequence(1280, 720); });
  EXPECT(d.Decode([] { Display(1); }) == Timestamps{1});
  EXPECT(d.HasSize(1280, 720));
}

void DisplayAreaOnlyChange() {
  Harness d(0, 0);
  d.Decode([] { Sequence(1920, 1080); Display(0); });
  d.Decode([] { Sequence(1920, 1088); Display(1); });
  EXPECT(d.HasSize(1920, 1088));
  d.Decode([] { Sequence(1920, 1080); Display(2); });
  EXPECT(d.HasSize(1920, 1080));
}

// Old and new pictures in one Decode(): only pictures matching the getters may be
// returned. 1280x720 <-> 720x1280 have equal byte sizes but different geometry.
void OldPictureInSameDecode() {
  Harness d(1920, 1920);
  d.Decode([] { Sequence(1280, 720); Display(0); });
  EXPECT(d.Decode([] { Display(1); Sequence(1920, 1080); Display(2); }) == Timestamps{2});
  EXPECT(d.HasSize(1920, 1080));
  d.Decode([] { Sequence(1280, 720); Display(3); });
  EXPECT(d.Decode([] { Display(4); Sequence(720, 1280); Display(5); }) == Timestamps{5});
  EXPECT(d.HasSize(720, 1280));
}

void UpscaleBeyondMaxRecreatesDecoder() {
  Harness d(640, 368);
  d.Decode([] { Sequence(640, 360); Display(0); });
  EXPECT(d.Decode([] { Display(1); Sequence(1920, 1080); Display(2); }) == Timestamps{2});
  EXPECT(d.HasSize(1920, 1080));
  d.Decode([] { Sequence(3840, 2160); Display(3); });
  EXPECT(d.HasSize(3840, 2160));
  EXPECT(g_fake.creates == 3 && g_fake.reconfigures == 0);
}

void FailedRecreateRecoversOnNextSequence() {
  Harness d(640, 368);
  d.Decode([] { Sequence(640, 360); Display(0); });
  g_fake.fail_create = true;
  bool threw = false;
  try {
    d.Decode([] { Sequence(1920, 1080); });
  } catch (const NVDECException&) {
    threw = true;
  }
  EXPECT(threw);
  g_fake.fail_create = false;
  EXPECT(d.Decode([] { Sequence(1920, 1080); Display(1); }) == Timestamps{1});
}

void FailedReconfigureKeepsOldGeometry() {
  Harness d(1920, 1088);
  d.Decode([] { Sequence(1280, 720); Display(0); });
  g_fake.fail_reconfigure = true;
  bool threw = false;
  try {
    d.Decode([] { Sequence(1920, 1080); });
  } catch (const NVDECException&) {
    threw = true;
  }
  EXPECT(threw && d.HasSize(1280, 720));
  g_fake.fail_reconfigure = false;
  d.Decode([] { Sequence(1920, 1080); Display(1); });
  EXPECT(d.HasSize(1920, 1080));
}

void StaleUnlockedBufferIsReplaced() {
  Harness d(1920, 1088);
  g_fake.script = [] { Sequence(1280, 720); Display(0); };
  static const uint8_t kPayload = 0;
  EXPECT(d->Decode(&kPayload, 1) == 1);
  uint8_t* locked = d->GetLockedFrame();
  d.Decode([] { Sequence(1920, 1080); });
  d->UnlockFrame(&locked);
  EXPECT(d.Decode([] { Display(1); }) == Timestamps{1});
}

}  // namespace

int main() {
  const struct {
    const char* name;
    void (*run)();
  } tests[] = {
      {"UpscaleReconfigure", UpscaleReconfigure},
      {"UpscaleReconfigureWithExternalRequest", UpscaleReconfigureWithExternalRequest},
      {"DownscaleReconfigure", DownscaleReconfigure},
      {"DisplayAreaOnlyChange", DisplayAreaOnlyChange},
      {"OldPictureInSameDecode", OldPictureInSameDecode},
      {"UpscaleBeyondMaxRecreatesDecoder", UpscaleBeyondMaxRecreatesDecoder},
      {"FailedRecreateRecoversOnNextSequence", FailedRecreateRecoversOnNextSequence},
      {"FailedReconfigureKeepsOldGeometry", FailedReconfigureKeepsOldGeometry},
      {"StaleUnlockedBufferIsReplaced", StaleUnlockedBufferIsReplaced},
  };
  int failed_tests = 0;
  for (const auto& test : tests) {
    const int before = g_failures;
    try {
      test.run();
    } catch (const std::exception& e) {
      ++g_failures;
      std::printf("  FAILED unexpected exception: %s\n", e.what());
    }
    const bool ok = g_failures == before;
    failed_tests += !ok;
    std::printf("[%s] %s\n", ok ? "PASS" : "FAIL", test.name);
  }
  const int total = static_cast<int>(sizeof(tests) / sizeof(tests[0]));
  std::printf("%d passed, %d failed\n", total - failed_tests, failed_tests);
  return failed_tests ? 1 : 0;
}
