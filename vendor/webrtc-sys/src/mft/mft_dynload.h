// RATRIX PATCH (v0.4.11): Dynamic Windows Media Foundation (mfplat.dll), DXGI,
// and D3D11 loader + inline GUID definitions and lightweight COM RAII helpers.
//
// Zero hard-linked mfplat.lib / mfuuid.lib / mf.lib / dxguid.lib / oleaut32.lib
// imports so Windows N/KN editions without the Media Feature Pack never crash
// on process startup, and P08 lazy init stays intact until video encoding starts.

#ifndef WEBRTC_SYS_MFT_DYNLOAD_H_
#define WEBRTC_SYS_MFT_DYNLOAD_H_

#if !defined(_WIN32)
#error "mft_dynload.h is Windows-only"
#endif

#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif

#include <windows.h>

#include <codecapi.h>
#include <combaseapi.h>
#include <d3d11.h>
#include <dxgi.h>
#include <mfapi.h>
#include <mferror.h>
#include <mfidl.h>
#include <mfobjects.h>
#include <mftransform.h>
#include <strmif.h>

#include <cstdint>
#include <utility>

namespace webrtc {
namespace mft_detail {

constexpr uint32_t MakeFourCC(char a, char b, char c, char d) {
  return static_cast<uint32_t>(static_cast<uint8_t>(a)) |
         (static_cast<uint32_t>(static_cast<uint8_t>(b)) << 8) |
         (static_cast<uint32_t>(static_cast<uint8_t>(c)) << 16) |
         (static_cast<uint32_t>(static_cast<uint8_t>(d)) << 24);
}

static_assert(MakeFourCC('H', '2', '6', '4') == 0x34363248u);
static_assert(MakeFourCC('N', 'V', '1', '2') == 0x3231564Eu);

// -----------------------------------------------------------------------------
// Inline GUIDs (avoid linking mfuuid.lib, dxguid.lib, or strmiids.lib).
// Verified against Windows 10/11 SDK mfapi.h / mftransform.h / mfobjects.h /
// codecapi.h / strmif.h / d3d10.h / dxgi.h.
// -----------------------------------------------------------------------------

// MFT_CATEGORY_VIDEO_ENCODER: {f79eac7d-e545-4387-bdee-d647d7bde42a}
inline constexpr GUID kMftCategoryVideoEncoder = {
    0xf79eac7d, 0xe545, 0x4387, {0xbd, 0xee, 0xd6, 0x47, 0xd7, 0xbd, 0xe4, 0x2a}};

// MFT_ENUM_HARDWARE_URL_Attribute: {2fb866ac-b078-4942-ab6c-003d05cda674}
inline constexpr GUID kMftEnumHardwareUrlAttribute = {
    0x2fb866ac, 0xb078, 0x4942, {0xab, 0x6c, 0x00, 0x3d, 0x05, 0xcd, 0xa6, 0x74}};

// MF_TRANSFORM_ASYNC: {f81a699a-649a-497d-8c73-29f8fed6ad7a}
inline constexpr GUID kMfTransformAsync = {
    0xf81a699a, 0x649a, 0x497d, {0x8c, 0x73, 0x29, 0xf8, 0xfe, 0xd6, 0xad, 0x7a}};

// MF_TRANSFORM_ASYNC_UNLOCK: {e5666d6b-3422-4eb6-a421-da7db1f8e207}
inline constexpr GUID kMfTransformAsyncUnlock = {
    0xe5666d6b, 0x3422, 0x4eb6, {0xa4, 0x21, 0xda, 0x7d, 0xb1, 0xf8, 0xe2, 0x07}};

// MF_SA_D3D11_AWARE: {206b4fc8-fcf9-4c51-afe3-9764369e33a0}
inline constexpr GUID kMfSaD3d11Aware = {
    0x206b4fc8, 0xfcf9, 0x4c51, {0xaf, 0xe3, 0x97, 0x64, 0x36, 0x9e, 0x33, 0xa0}};

// MFMediaType_Video: {73646976-0000-0010-8000-00aa00389b71}
inline constexpr GUID kMfMediaTypeVideo = {
    0x73646976, 0x0000, 0x0010, {0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71}};

// MFVideoFormat_H264: FOURCC('H264')
inline constexpr GUID kMfVideoFormatH264 = {
    MakeFourCC('H', '2', '6', '4'),
    0x0000,
    0x0010,
    {0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71}};

// MFVideoFormat_NV12: FOURCC('NV12')
inline constexpr GUID kMfVideoFormatNv12 = {
    MakeFourCC('N', 'V', '1', '2'),
    0x0000,
    0x0010,
    {0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71}};

// MF_MT_MAJOR_TYPE: {48eba18e-f8c9-4687-bf11-0a74c9f96a8f}
inline constexpr GUID kMfMtMajorType = {
    0x48eba18e, 0xf8c9, 0x4687, {0xbf, 0x11, 0x0a, 0x74, 0xc9, 0xf9, 0x6a, 0x8f}};

// MF_MT_SUBTYPE: {f7e34c9a-42e8-4714-b74b-cb29d72c35e5}
inline constexpr GUID kMfMtSubtype = {
    0xf7e34c9a, 0x42e8, 0x4714, {0xb7, 0x4b, 0xcb, 0x29, 0xd7, 0x2c, 0x35, 0xe5}};

// MF_MT_FIXED_SIZE_SAMPLES: {b8ebefaf-b718-4e04-b0a9-116775e3321b}
inline constexpr GUID kMfMtFixedSizeSamples = {
    0xb8ebefaf, 0xb718, 0x4e04, {0xb0, 0xa9, 0x11, 0x67, 0x75, 0xe3, 0x32, 0x1b}};

// MF_MT_SAMPLE_SIZE: {dad3ab78-1990-408b-bce2-eba673dacc10}
inline constexpr GUID kMfMtSampleSize = {
    0xdad3ab78, 0x1990, 0x408b, {0xbc, 0xe2, 0xeb, 0xa6, 0x73, 0xda, 0xcc, 0x10}};

// MF_MT_FRAME_SIZE: {1652c33d-d6b2-4012-b834-72030849a37d}
inline constexpr GUID kMfMtFrameSize = {
    0x1652c33d, 0xd6b2, 0x4012, {0xb8, 0x34, 0x72, 0x03, 0x08, 0x49, 0xa3, 0x7d}};

// MF_MT_FRAME_RATE: {c459a2e8-3d2c-4e44-b132-fee5156c7bb0}
inline constexpr GUID kMfMtFrameRate = {
    0xc459a2e8, 0x3d2c, 0x4e44, {0xb1, 0x32, 0xfe, 0xe5, 0x15, 0x6c, 0x7b, 0xb0}};

// MF_MT_PIXEL_ASPECT_RATIO: {c6376a1e-8d0a-4027-be45-6d9a0ad39bb6}
inline constexpr GUID kMfMtPixelAspectRatio = {
    0xc6376a1e, 0x8d0a, 0x4027, {0xbe, 0x45, 0x6d, 0x9a, 0x0a, 0xd3, 0x9b, 0xb6}};

// MF_MT_INTERLACE_MODE: {e2724bb8-e676-4806-b4b2-a8d6efb44ccd}
inline constexpr GUID kMfMtInterlaceMode = {
    0xe2724bb8, 0xe676, 0x4806, {0xb4, 0xb2, 0xa8, 0xd6, 0xef, 0xb4, 0x4c, 0xcd}};

// MF_MT_AVG_BITRATE: {20332624-fb0d-4d9e-bd0d-cbf6786c102e}
inline constexpr GUID kMfMtAvgBitrate = {
    0x20332624, 0xfb0d, 0x4d9e, {0xbd, 0x0d, 0xcb, 0xf6, 0x78, 0x6c, 0x10, 0x2e}};

// MF_MT_DEFAULT_STRIDE: {644b4e48-1e02-4516-b0eb-c01ca9d49ac6}
inline constexpr GUID kMfMtDefaultStride = {
    0x644b4e48, 0x1e02, 0x4516, {0xb0, 0xeb, 0xc0, 0x1c, 0xa9, 0xd4, 0x9a, 0xc6}};

// MF_MT_MPEG2_PROFILE: {ad76a80b-2d5c-4e0b-b375-64e520137036}
inline constexpr GUID kMfMtMpeg2Profile = {
    0xad76a80b, 0x2d5c, 0x4e0b, {0xb3, 0x75, 0x64, 0xe5, 0x20, 0x13, 0x70, 0x36}};

// MF_MT_MPEG_SEQUENCE_HEADER: {3c036de7-3ad0-4c9e-9216-ee6d6ac21cb3}
inline constexpr GUID kMfMtMpegSequenceHeader = {
    0x3c036de7, 0x3ad0, 0x4c9e, {0x92, 0x16, 0xee, 0x6d, 0x6a, 0xc2, 0x1c, 0xb3}};

// MFSampleExtension_CleanPoint: {9cdf01d8-a0f0-43ba-b077-eaa06cbd728a}
inline constexpr GUID kMfSampleExtensionCleanPoint = {
    0x9cdf01d8, 0xa0f0, 0x43ba, {0xb0, 0x77, 0xea, 0xa0, 0x6c, 0xbd, 0x72, 0x8a}};

// CODECAPI_AVEncCommonRateControlMode: {1c0608e9-370c-4710-8a58-cb6181c42423}
inline constexpr GUID kCodecApiAvEncCommonRateControlMode = {
    0x1c0608e9, 0x370c, 0x4710, {0x8a, 0x58, 0xcb, 0x61, 0x81, 0xc4, 0x24, 0x23}};

// CODECAPI_AVEncCommonMeanBitRate: {f7222374-2144-4815-b550-a37f8e12ee52}
inline constexpr GUID kCodecApiAvEncCommonMeanBitRate = {
    0xf7222374, 0x2144, 0x4815, {0xb5, 0x50, 0xa3, 0x7f, 0x8e, 0x12, 0xee, 0x52}};

// CODECAPI_AVLowLatencyMode: {9c27891a-ed7a-40e1-88e8-b22727a024ee}
inline constexpr GUID kCodecApiAvLowLatencyMode = {
    0x9c27891a, 0xed7a, 0x40e1, {0x88, 0xe8, 0xb2, 0x27, 0x27, 0xa0, 0x24, 0xee}};

// CODECAPI_AVEncMPVDefaultBPictureCount: {8d390aac-dc5c-4200-b57f-814d04babab2}
inline constexpr GUID kCodecApiAvEncMpvDefaultBPictureCount = {
    0x8d390aac, 0xdc5c, 0x4200, {0xb5, 0x7f, 0x81, 0x4d, 0x04, 0xba, 0xba, 0xb2}};

// CODECAPI_AVEncMPVGOPSize: {95f31b26-95a4-41aa-9303-246a7fc6eef1}
inline constexpr GUID kCodecApiAvEncMpvGopSize = {
    0x95f31b26, 0x95a4, 0x41aa, {0x93, 0x03, 0x24, 0x6a, 0x7f, 0xc6, 0xee, 0xf1}};

// CODECAPI_AVEncH264CABACEnable: {ee6cad62-d305-4248-a50e-e1b255f7caf8}
inline constexpr GUID kCodecApiAvEncH264CabacEnable = {
    0xee6cad62, 0xd305, 0x4248, {0xa5, 0x0e, 0xe1, 0xb2, 0x55, 0xf7, 0xca, 0xf8}};

// CODECAPI_AVEncCommonQualityVsSpeed: {98332df8-03cd-476b-89fa-3f9e442dec9f}
inline constexpr GUID kCodecApiAvEncCommonQualityVsSpeed = {
    0x98332df8, 0x03cd, 0x476b, {0x89, 0xfa, 0x3f, 0x9e, 0x44, 0x2d, 0xec, 0x9f}};

// CODECAPI_AVEncVideoForceKeyFrame: {398c1b98-8353-475a-9ef2-8f265d260345}
inline constexpr GUID kCodecApiAvEncVideoForceKeyFrame = {
    0x398c1b98, 0x8353, 0x475a, {0x9e, 0xf2, 0x8f, 0x26, 0x5d, 0x26, 0x03, 0x45}};

// Interface IIDs (inline to avoid mfuuid.lib / dxguid.lib / strmiids.lib).
// IID_IMFTransform: {bf94c121-5b05-4e6f-8000-ba598961414d}
inline constexpr GUID kIidImfTransform = {
    0xbf94c121, 0x5b05, 0x4e6f, {0x80, 0x00, 0xba, 0x59, 0x89, 0x61, 0x41, 0x4d}};

// IID_IMFMediaEventGenerator: {2cd0bd52-bcd5-4b89-b62c-eadc0c031e7d}
inline constexpr GUID kIidImfMediaEventGenerator = {
    0x2cd0bd52, 0xbcd5, 0x4b89, {0xb6, 0x2c, 0xea, 0xdc, 0x0c, 0x03, 0x1e, 0x7d}};

// IID_ICodecAPI: {901db4c7-31ce-41a2-85dc-8fa0bf41b8da}
inline constexpr GUID kIidICodecApi = {
    0x901db4c7, 0x31ce, 0x41a2, {0x85, 0xdc, 0x8f, 0xa0, 0xbf, 0x41, 0xb8, 0xda}};

// IID_IDXGIFactory1: {770aae78-f26f-4dba-a829-253c83d1b387}
inline constexpr GUID kIidIdxgiFactory1 = {
    0x770aae78, 0xf26f, 0x4dba, {0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87}};

// IID_ID3D10Multithread: {9b7e4e00-342c-4106-a19f-4f2704f689f0}
inline constexpr GUID kIidId3d10Multithread = {
    0x9b7e4e00, 0x342c, 0x4106, {0xa1, 0x9f, 0x4f, 0x27, 0x04, 0xf6, 0x89, 0xf0}};

// -----------------------------------------------------------------------------
// Lightweight COM RAII helpers (no WRL/ATL dependency).
// -----------------------------------------------------------------------------

template <typename T>
class ScopedComPtr {
 public:
  ScopedComPtr() = default;
  explicit ScopedComPtr(T* ptr) : ptr_(ptr) {}
  ~ScopedComPtr() { Reset(); }

  ScopedComPtr(const ScopedComPtr&) = delete;
  ScopedComPtr& operator=(const ScopedComPtr&) = delete;

  ScopedComPtr(ScopedComPtr&& other) noexcept : ptr_(other.ptr_) {
    other.ptr_ = nullptr;
  }
  ScopedComPtr& operator=(ScopedComPtr&& other) noexcept {
    if (this != &other) {
      Reset();
      ptr_ = other.ptr_;
      other.ptr_ = nullptr;
    }
    return *this;
  }

  T* get() const { return ptr_; }
  T* operator->() const { return ptr_; }
  explicit operator bool() const { return ptr_ != nullptr; }

  T** Put() {
    Reset();
    return &ptr_;
  }

  void** PutVoid() {
    Reset();
    return reinterpret_cast<void**>(&ptr_);
  }

  void Reset(T* ptr = nullptr) {
    if (ptr_) {
      ptr_->Release();
    }
    ptr_ = ptr;
  }

  T* Detach() {
    T* tmp = ptr_;
    ptr_ = nullptr;
    return tmp;
  }

 private:
  T* ptr_ = nullptr;
};

// Per-entry COM initialization guard. Tolerates RPC_E_CHANGED_MODE (caller
// thread is already STA) and only calls CoUninitialize() when CoInitializeEx
// succeeded on this same thread.
class ScopedComInit {
 public:
  ScopedComInit() {
    const HRESULT hr = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    if (SUCCEEDED(hr)) {
      should_uninit_ = true;
      ok_ = true;
    } else if (hr == RPC_E_CHANGED_MODE) {
      should_uninit_ = false;
      ok_ = true;
    } else {
      should_uninit_ = false;
      ok_ = false;
    }
  }

  ~ScopedComInit() {
    if (should_uninit_) {
      CoUninitialize();
    }
  }

  ScopedComInit(const ScopedComInit&) = delete;
  ScopedComInit& operator=(const ScopedComInit&) = delete;

  bool ok() const { return ok_; }

 private:
  bool should_uninit_ = false;
  bool ok_ = false;
};

// -----------------------------------------------------------------------------
// Dynamic mfplat.dll loader.
// -----------------------------------------------------------------------------

struct MfPlatFunctions {
  HMODULE module = nullptr;

  using MFStartupFn = HRESULT(STDAPICALLTYPE*)(ULONG, DWORD);
  using MFShutdownFn = HRESULT(STDAPICALLTYPE*)();
  using MFTEnumExFn = HRESULT(STDAPICALLTYPE*)(GUID,
                                               UINT32,
                                               const MFT_REGISTER_TYPE_INFO*,
                                               const MFT_REGISTER_TYPE_INFO*,
                                               IMFActivate***,
                                               UINT32*);
  using MFCreateMediaTypeFn = HRESULT(STDAPICALLTYPE*)(IMFMediaType**);
  using MFCreateSampleFn = HRESULT(STDAPICALLTYPE*)(IMFSample**);
  using MFCreateMemoryBufferFn = HRESULT(STDAPICALLTYPE*)(DWORD,
                                                          IMFMediaBuffer**);
  using MFCreateDXGIDeviceManagerFn =
      HRESULT(STDAPICALLTYPE*)(UINT*, IMFDXGIDeviceManager**);

  MFStartupFn MFStartup = nullptr;
  MFShutdownFn MFShutdown = nullptr;
  MFTEnumExFn MFTEnumEx = nullptr;
  MFCreateMediaTypeFn MFCreateMediaType = nullptr;
  MFCreateSampleFn MFCreateSample = nullptr;
  MFCreateMemoryBufferFn MFCreateMemoryBuffer = nullptr;
  MFCreateDXGIDeviceManagerFn MFCreateDXGIDeviceManager = nullptr;
};

inline void UnloadMfPlatFunctions(MfPlatFunctions* fns) {
  if (!fns) {
    return;
  }
  if (fns->module) {
    FreeLibrary(fns->module);
  }
  *fns = MfPlatFunctions{};
}

inline bool LoadMfPlatFunctions(MfPlatFunctions* out) {
  if (!out) {
    return false;
  }
  UnloadMfPlatFunctions(out);

  HMODULE mod = LoadLibraryA("mfplat.dll");
  if (!mod) {
    return false;
  }

  MfPlatFunctions fns;
  fns.module = mod;
  fns.MFStartup = reinterpret_cast<MfPlatFunctions::MFStartupFn>(
      GetProcAddress(mod, "MFStartup"));
  fns.MFShutdown = reinterpret_cast<MfPlatFunctions::MFShutdownFn>(
      GetProcAddress(mod, "MFShutdown"));
  fns.MFTEnumEx = reinterpret_cast<MfPlatFunctions::MFTEnumExFn>(
      GetProcAddress(mod, "MFTEnumEx"));
  fns.MFCreateMediaType =
      reinterpret_cast<MfPlatFunctions::MFCreateMediaTypeFn>(
          GetProcAddress(mod, "MFCreateMediaType"));
  fns.MFCreateSample = reinterpret_cast<MfPlatFunctions::MFCreateSampleFn>(
      GetProcAddress(mod, "MFCreateSample"));
  fns.MFCreateMemoryBuffer =
      reinterpret_cast<MfPlatFunctions::MFCreateMemoryBufferFn>(
          GetProcAddress(mod, "MFCreateMemoryBuffer"));
  // Optional: absent on older Windows SKUs; only used when MFT reports
  // MF_SA_D3D11_AWARE != 0.
  fns.MFCreateDXGIDeviceManager =
      reinterpret_cast<MfPlatFunctions::MFCreateDXGIDeviceManagerFn>(
          GetProcAddress(mod, "MFCreateDXGIDeviceManager"));

  if (!fns.MFStartup || !fns.MFShutdown || !fns.MFTEnumEx ||
      !fns.MFCreateMediaType || !fns.MFCreateSample ||
      !fns.MFCreateMemoryBuffer) {
    FreeLibrary(mod);
    return false;
  }

  *out = fns;
  return true;
}

inline HRESULT SetAttributePair(IMFAttributes* attrs,
                                const GUID& key,
                                UINT32 high,
                                UINT32 low) {
  if (!attrs) {
    return E_POINTER;
  }
  const UINT64 packed =
      (static_cast<UINT64>(high) << 32) | static_cast<UINT64>(low);
  return attrs->SetUINT64(key, packed);
}

inline bool HasNonEmptyHardwareUrl(IMFActivate* activate) {
  if (!activate) {
    return false;
  }
  UINT32 length = 0;
  const HRESULT hr =
      activate->GetStringLength(kMftEnumHardwareUrlAttribute, &length);
  return SUCCEEDED(hr) && length > 0;
}

// Cheap P08-safe check: verifies at least one non-software DXGI adapter exists
// without creating a D3D11 device or invoking Media Foundation.
inline bool HasNonSoftwareDxgiAdapter() {
  HMODULE dxgi = LoadLibraryA("dxgi.dll");
  if (!dxgi) {
    return false;
  }

  using CreateDXGIFactory1Fn = HRESULT(WINAPI*)(REFIID, void**);
  auto create_factory = reinterpret_cast<CreateDXGIFactory1Fn>(
      GetProcAddress(dxgi, "CreateDXGIFactory1"));
  if (!create_factory) {
    FreeLibrary(dxgi);
    return false;
  }

  ScopedComPtr<IDXGIFactory1> factory;
  if (FAILED(create_factory(kIidIdxgiFactory1, factory.PutVoid())) ||
      !factory) {
    FreeLibrary(dxgi);
    return false;
  }

  bool found_hw = false;
  for (UINT i = 0;; ++i) {
    ScopedComPtr<IDXGIAdapter1> adapter;
    const HRESULT hr = factory->EnumAdapters1(i, adapter.Put());
    if (hr == DXGI_ERROR_NOT_FOUND || FAILED(hr) || !adapter) {
      break;
    }

    DXGI_ADAPTER_DESC1 desc = {};
    if (SUCCEEDED(adapter->GetDesc1(&desc))) {
      const bool is_software = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) != 0;
      if (!is_software) {
        found_hw = true;
        break;
      }
    }
  }

  factory.Reset();
  FreeLibrary(dxgi);
  return found_hw;
}

}  // namespace mft_detail
}  // namespace webrtc

#endif  // WEBRTC_SYS_MFT_DYNLOAD_H_
