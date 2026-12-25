// RATRIX PATCH (v0.4.11): Windows Media Foundation (MFT) H.264 hardware
// VideoEncoder implementation.

#include "h264_encoder_impl.h"

#include <algorithm>
#include <chrono>
#include <cmath>
#include <cstring>
#include <limits>
#include <vector>

#include "api/video/i420_buffer.h"
#include "modules/video_coding/include/video_codec_interface.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "rtc_base/logging.h"
#include "third_party/libyuv/include/libyuv/convert_from.h"

namespace webrtc {

namespace {

constexpr int kLowH264QpThreshold = 24;
constexpr int kHighH264QpThreshold = 37;
constexpr uint32_t kMinBitrateBps = 100000;
constexpr uint32_t kDefaultBitrateBps = 1000000;
constexpr uint32_t kDefaultQualityVsSpeed = 33;
constexpr int kAsyncWaitTimeoutMs = 500;
constexpr int kAsyncPostInputPollMs = 50;
constexpr size_t kMaxInFlightFrames = 8;
constexpr size_t kMaxPendingMetaEntries = 64;

UINT32 H264ProfileToMftProfile(H264Profile profile) {
  switch (profile) {
    case H264Profile::kProfileConstrainedBaseline:
    case H264Profile::kProfileBaseline:
      return eAVEncH264VProfile_Base;
    case H264Profile::kProfileMain:
      return eAVEncH264VProfile_Main;
    case H264Profile::kProfileConstrainedHigh:
    case H264Profile::kProfileHigh:
      return eAVEncH264VProfile_High;
    case H264Profile::kProfilePredictiveHigh444:
      break;
  }
  return eAVEncH264VProfile_Base;
}

bool ProfileUsesCabac(H264Profile profile) {
  switch (profile) {
    case H264Profile::kProfileMain:
    case H264Profile::kProfileConstrainedHigh:
    case H264Profile::kProfileHigh:
      return true;
    default:
      return false;
  }
}

void SetCodecApiUint32(ICodecAPI* api,
                       const GUID& key,
                       UINT32 value,
                       const char* name) {
  if (!api) {
    return;
  }
  VARIANT var = {};
  var.vt = VT_UI4;
  var.ulVal = value;
  const HRESULT hr = api->SetValue(&key, &var);
  if (FAILED(hr) && hr != E_NOTIMPL) {
    RTC_LOG(LS_VERBOSE) << "MFT ICodecAPI::SetValue(" << name
                        << ") ignored hr=0x" << std::hex
                        << static_cast<unsigned long>(hr) << std::dec;
  }
}

void SetCodecApiBool(ICodecAPI* api,
                     const GUID& key,
                     bool value,
                     const char* name) {
  if (!api) {
    return;
  }
  VARIANT var = {};
  var.vt = VT_BOOL;
  var.boolVal = value ? VARIANT_TRUE : VARIANT_FALSE;
  const HRESULT hr = api->SetValue(&key, &var);
  if (FAILED(hr) && hr != E_NOTIMPL) {
    RTC_LOG(LS_VERBOSE) << "MFT ICodecAPI::SetValue(" << name
                        << ") ignored hr=0x" << std::hex
                        << static_cast<unsigned long>(hr) << std::dec;
  }
}

uint32_t ClampKbpsToBps(uint32_t kbps, uint32_t fallback_bps) {
  if (kbps == 0) {
    return fallback_bps;
  }
  const uint64_t bps = static_cast<uint64_t>(kbps) * 1000ULL;
  return static_cast<uint32_t>(std::clamp<uint64_t>(
      bps, kMinBitrateBps, std::numeric_limits<uint32_t>::max()));
}

}  // namespace

MftH264EncoderImpl::MftH264EncoderImpl(const SdpVideoFormat& format)
    : format_(format),
      packetization_mode_(
          H264EncoderSettings::Parse(format).packetization_mode) {
  const auto it = format_.parameters.find("profile-level-id");
  if (it != format_.parameters.end()) {
    std::optional<H264ProfileLevelId> parsed =
        ParseH264ProfileLevelId(it->second.c_str());
    if (parsed.has_value()) {
      profile_ = parsed->profile;
      level_ = parsed->level;
    }
  }
}

MftH264EncoderImpl::~MftH264EncoderImpl() {
  Release();
}

int32_t MftH264EncoderImpl::RegisterEncodeCompleteCallback(
    EncodedImageCallback* callback) {
  encoded_image_callback_ = callback;
  return WEBRTC_VIDEO_CODEC_OK;
}

void MftH264EncoderImpl::ReleaseMftCandidateState() {
  if (transform_) {
    (void)transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
    (void)transform_->ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
    if (dxgi_device_manager_) {
      (void)transform_->ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
    }
  }

  codec_api_.Reset();
  event_gen_.Reset();
  transform_.Reset();

  if (active_activate_) {
    (void)active_activate_->ShutdownObject();
    active_activate_.Reset();
  }

  dxgi_device_manager_.Reset();
  d3d11_context_.Reset();
  d3d11_device_.Reset();
  if (d3d11_module_) {
    FreeLibrary(d3d11_module_);
    d3d11_module_ = nullptr;
  }

  input_stream_id_ = 0;
  output_stream_id_ = 0;
  output_stream_info_ = {};
  is_async_ = false;
  pending_need_input_ = 0;
  pending_frames_.clear();
  annexb_cache_.Clear();
}

int32_t MftH264EncoderImpl::Release() {
  mft_detail::ScopedComInit com;

  ReleaseMftCandidateState();

  if (mf_started_) {
    if (mf_.MFShutdown) {
      mf_.MFShutdown();
    }
    mf_started_ = false;
  }
  mft_detail::UnloadMfPlatFunctions(&mf_);
  next_sample_time_hns_ = 0;
  key_frame_request_ = false;
  return WEBRTC_VIDEO_CODEC_OK;
}

bool MftH264EncoderImpl::SetupD3D11Manager(IMFTransform* transform) {
  if (!transform || !mf_.MFCreateDXGIDeviceManager) {
    return false;
  }

  HMODULE d3d11_mod = LoadLibraryA("d3d11.dll");
  if (!d3d11_mod) {
    return false;
  }

  using D3D11CreateDeviceFn = HRESULT(WINAPI*)(IDXGIAdapter*,
                                               D3D_DRIVER_TYPE,
                                               HMODULE,
                                               UINT,
                                               const D3D_FEATURE_LEVEL*,
                                               UINT,
                                               UINT,
                                               ID3D11Device**,
                                               D3D_FEATURE_LEVEL*,
                                               ID3D11DeviceContext**);
  auto create_device = reinterpret_cast<D3D11CreateDeviceFn>(
      GetProcAddress(d3d11_mod, "D3D11CreateDevice"));
  if (!create_device) {
    FreeLibrary(d3d11_mod);
    return false;
  }

  static constexpr D3D_FEATURE_LEVEL kFeatureLevels[] = {
      D3D_FEATURE_LEVEL_11_1,
      D3D_FEATURE_LEVEL_11_0,
      D3D_FEATURE_LEVEL_10_1,
      D3D_FEATURE_LEVEL_10_0,
  };

  mft_detail::ScopedComPtr<ID3D11Device> device;
  mft_detail::ScopedComPtr<ID3D11DeviceContext> context;
  HRESULT hr = create_device(
      nullptr,
      D3D_DRIVER_TYPE_HARDWARE,
      nullptr,
      D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
      kFeatureLevels,
      static_cast<UINT>(sizeof(kFeatureLevels) / sizeof(kFeatureLevels[0])),
      D3D11_SDK_VERSION,
      device.Put(),
      nullptr,
      context.Put());
  if (FAILED(hr)) {
    hr = create_device(
        nullptr,
        D3D_DRIVER_TYPE_HARDWARE,
        nullptr,
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        kFeatureLevels,
        static_cast<UINT>(sizeof(kFeatureLevels) / sizeof(kFeatureLevels[0])),
        D3D11_SDK_VERSION,
        device.Put(),
        nullptr,
        context.Put());
  }
  if (FAILED(hr) || !device) {
    FreeLibrary(d3d11_mod);
    return false;
  }

  mft_detail::ScopedComPtr<ID3D10Multithread> multithread;
  if (SUCCEEDED(device->QueryInterface(mft_detail::kIidId3d10Multithread,
                                       multithread.PutVoid())) &&
      multithread) {
    multithread->SetMultithreadProtected(TRUE);
  }

  UINT reset_token = 0;
  mft_detail::ScopedComPtr<IMFDXGIDeviceManager> manager;
  hr = mf_.MFCreateDXGIDeviceManager(&reset_token, manager.Put());
  if (FAILED(hr) || !manager) {
    device.Reset();
    context.Reset();
    FreeLibrary(d3d11_mod);
    return false;
  }

  hr = manager->ResetDevice(device.get(), reset_token);
  if (FAILED(hr)) {
    manager.Reset();
    device.Reset();
    context.Reset();
    FreeLibrary(d3d11_mod);
    return false;
  }

  hr = transform->ProcessMessage(
      MFT_MESSAGE_SET_D3D_MANAGER, reinterpret_cast<ULONG_PTR>(manager.get()));
  if (FAILED(hr)) {
    RTC_LOG(LS_WARNING) << "MFT MFT_MESSAGE_SET_D3D_MANAGER failed hr=0x"
                        << std::hex << static_cast<unsigned long>(hr)
                        << std::dec << "; continuing without D3D manager.";
    manager.Reset();
    device.Reset();
    context.Reset();
    FreeLibrary(d3d11_mod);
    return false;
  }

  d3d11_module_ = d3d11_mod;
  d3d11_device_ = std::move(device);
  d3d11_context_ = std::move(context);
  dxgi_device_manager_ = std::move(manager);
  return true;
}

bool MftH264EncoderImpl::ConfigureMediaTypes(IMFTransform* transform) {
  // 1. Configure output type (MFVideoFormat_H264) BEFORE input type.
  mft_detail::ScopedComPtr<IMFMediaType> out_type;
  HRESULT hr = mf_.MFCreateMediaType(out_type.Put());
  if (FAILED(hr) || !out_type) {
    return false;
  }

  const UINT32 mft_profile = H264ProfileToMftProfile(profile_);
  hr = out_type->SetGUID(mft_detail::kMfMtMajorType,
                         mft_detail::kMfMediaTypeVideo);
  if (SUCCEEDED(hr)) {
    hr = out_type->SetGUID(mft_detail::kMfMtSubtype,
                           mft_detail::kMfVideoFormatH264);
  }
  if (SUCCEEDED(hr)) {
    hr = out_type->SetUINT32(mft_detail::kMfMtAvgBitrate, target_bps_);
  }
  if (SUCCEEDED(hr)) {
    hr = out_type->SetUINT32(mft_detail::kMfMtInterlaceMode,
                             MFVideoInterlace_Progressive);
  }
  if (SUCCEEDED(hr)) {
    hr = mft_detail::SetAttributePair(out_type.get(),
                                      mft_detail::kMfMtFrameSize, width_,
                                      height_);
  }
  if (SUCCEEDED(hr)) {
    hr = mft_detail::SetAttributePair(out_type.get(),
                                      mft_detail::kMfMtFrameRate, fps_, 1);
  }
  if (SUCCEEDED(hr)) {
    hr = mft_detail::SetAttributePair(out_type.get(),
                                      mft_detail::kMfMtPixelAspectRatio, 1, 1);
  }
  if (SUCCEEDED(hr)) {
    (void)out_type->SetUINT32(mft_detail::kMfMtMpeg2Profile, mft_profile);
  }
  if (FAILED(hr)) {
    return false;
  }

  hr = transform->SetOutputType(output_stream_id_, out_type.get(), 0);
  if (FAILED(hr)) {
    // Some hardware MFTs reject explicit MF_MT_MPEG2_PROFILE; retry without it.
    (void)out_type->DeleteItem(mft_detail::kMfMtMpeg2Profile);
    hr = transform->SetOutputType(output_stream_id_, out_type.get(), 0);
  }
  if (FAILED(hr)) {
    RTC_LOG(LS_WARNING) << "MFT SetOutputType(H264) failed hr=0x" << std::hex
                        << static_cast<unsigned long>(hr) << std::dec;
    return false;
  }

  // 2. Configure input type (MFVideoFormat_NV12) AFTER output type.
  mft_detail::ScopedComPtr<IMFMediaType> in_type;
  hr = mf_.MFCreateMediaType(in_type.Put());
  if (FAILED(hr) || !in_type) {
    return false;
  }

  const UINT32 nv12_sample_size = width_ * height_ * 3u / 2u;
  hr = in_type->SetGUID(mft_detail::kMfMtMajorType,
                        mft_detail::kMfMediaTypeVideo);
  if (SUCCEEDED(hr)) {
    hr = in_type->SetGUID(mft_detail::kMfMtSubtype,
                          mft_detail::kMfVideoFormatNv12);
  }
  if (SUCCEEDED(hr)) {
    hr = in_type->SetUINT32(mft_detail::kMfMtInterlaceMode,
                            MFVideoInterlace_Progressive);
  }
  if (SUCCEEDED(hr)) {
    hr = mft_detail::SetAttributePair(in_type.get(), mft_detail::kMfMtFrameSize,
                                      width_, height_);
  }
  if (SUCCEEDED(hr)) {
    hr = mft_detail::SetAttributePair(in_type.get(), mft_detail::kMfMtFrameRate,
                                      fps_, 1);
  }
  if (SUCCEEDED(hr)) {
    hr = mft_detail::SetAttributePair(in_type.get(),
                                      mft_detail::kMfMtPixelAspectRatio, 1, 1);
  }
  if (SUCCEEDED(hr)) {
    (void)in_type->SetUINT32(mft_detail::kMfMtDefaultStride, width_);
    (void)in_type->SetUINT32(mft_detail::kMfMtFixedSizeSamples, TRUE);
    (void)in_type->SetUINT32(mft_detail::kMfMtSampleSize, nv12_sample_size);
  }
  if (FAILED(hr)) {
    return false;
  }

  hr = transform->SetInputType(input_stream_id_, in_type.get(), 0);
  if (FAILED(hr)) {
    // Fallback: enumerate the MFT's own NV12 input media type template.
    bool set_from_enum = false;
    for (DWORD idx = 0;; ++idx) {
      mft_detail::ScopedComPtr<IMFMediaType> candidate;
      const HRESULT enum_hr =
          transform->GetInputAvailableType(input_stream_id_, idx, candidate.Put());
      if (FAILED(enum_hr) || !candidate) {
        break;
      }
      GUID subtype = {};
      if (SUCCEEDED(candidate->GetGUID(mft_detail::kMfMtSubtype, &subtype)) &&
          std::memcmp(&subtype, &mft_detail::kMfVideoFormatNv12,
                      sizeof(GUID)) == 0) {
        (void)candidate->SetUINT32(mft_detail::kMfMtInterlaceMode,
                                   MFVideoInterlace_Progressive);
        (void)mft_detail::SetAttributePair(
            candidate.get(), mft_detail::kMfMtFrameSize, width_, height_);
        (void)mft_detail::SetAttributePair(
            candidate.get(), mft_detail::kMfMtFrameRate, fps_, 1);
        (void)mft_detail::SetAttributePair(
            candidate.get(), mft_detail::kMfMtPixelAspectRatio, 1, 1);
        if (SUCCEEDED(
                transform->SetInputType(input_stream_id_, candidate.get(), 0))) {
          set_from_enum = true;
          break;
        }
      }
    }
    if (!set_from_enum) {
      RTC_LOG(LS_WARNING) << "MFT SetInputType(NV12) failed hr=0x" << std::hex
                          << static_cast<unsigned long>(hr) << std::dec;
      return false;
    }
  }

  return true;
}

void MftH264EncoderImpl::ConfigureCodecApi(ICodecAPI* codec_api) {
  if (!codec_api) {
    return;
  }
  SetCodecApiUint32(codec_api,
                    mft_detail::kCodecApiAvEncCommonRateControlMode,
                    eAVEncCommonRateControlMode_CBR,
                    "AVEncCommonRateControlMode");
  SetCodecApiUint32(codec_api, mft_detail::kCodecApiAvEncCommonMeanBitRate,
                    target_bps_, "AVEncCommonMeanBitRate");
  SetCodecApiBool(codec_api, mft_detail::kCodecApiAvLowLatencyMode, true,
                  "AVLowLatencyMode");
  SetCodecApiUint32(codec_api,
                    mft_detail::kCodecApiAvEncMpvDefaultBPictureCount, 0,
                    "AVEncMPVDefaultBPictureCount");
  SetCodecApiUint32(codec_api, mft_detail::kCodecApiAvEncMpvGopSize, fps_ * 5u,
                    "AVEncMPVGOPSize");
  SetCodecApiBool(codec_api, mft_detail::kCodecApiAvEncH264CabacEnable,
                  ProfileUsesCabac(profile_), "AVEncH264CABACEnable");
  SetCodecApiUint32(codec_api, mft_detail::kCodecApiAvEncCommonQualityVsSpeed,
                    kDefaultQualityVsSpeed, "AVEncCommonQualityVsSpeed");
}

void MftH264EncoderImpl::CacheSequenceHeaderFromOutputType() {
  if (!transform_) {
    return;
  }
  mft_detail::ScopedComPtr<IMFMediaType> current_out;
  if (FAILED(transform_->GetOutputCurrentType(output_stream_id_,
                                              current_out.Put())) ||
      !current_out) {
    return;
  }
  UINT32 blob_size = 0;
  if (FAILED(current_out->GetBlobSize(mft_detail::kMfMtMpegSequenceHeader,
                                      &blob_size)) ||
      blob_size == 0) {
    return;
  }
  std::vector<uint8_t> seq_header(blob_size);
  UINT32 copied = 0;
  if (SUCCEEDED(current_out->GetBlob(mft_detail::kMfMtMpegSequenceHeader,
                                     seq_header.data(), blob_size, &copied)) &&
      copied > 0) {
    seq_header.resize(copied);
    annexb_cache_.UpdateFromAnnexB(seq_header);
  }
}

bool MftH264EncoderImpl::TryInitializeActivate(IMFActivate* activate) {
  if (!activate) {
    return false;
  }

  mft_detail::ScopedComPtr<IMFTransform> transform;
  HRESULT hr = activate->ActivateObject(mft_detail::kIidImfTransform,
                                        transform.PutVoid());
  if (FAILED(hr) || !transform) {
    RTC_LOG(LS_WARNING) << "MFT ActivateObject failed hr=0x" << std::hex
                        << static_cast<unsigned long>(hr) << std::dec;
    return false;
  }

  activate->AddRef();
  active_activate_.Reset(activate);
  transform_ = std::move(transform);

  mft_detail::ScopedComPtr<IMFAttributes> attrs;
  if (SUCCEEDED(transform_->GetAttributes(attrs.Put())) && attrs) {
    UINT32 is_async = 0;
    if (SUCCEEDED(attrs->GetUINT32(mft_detail::kMfTransformAsync, &is_async)) &&
        is_async != 0) {
      hr = attrs->SetUINT32(mft_detail::kMfTransformAsyncUnlock, TRUE);
      if (FAILED(hr)) {
        RTC_LOG(LS_WARNING) << "MFT MF_TRANSFORM_ASYNC_UNLOCK failed hr=0x"
                            << std::hex << static_cast<unsigned long>(hr)
                            << std::dec;
        ReleaseMftCandidateState();
        return false;
      }
      hr = transform_->QueryInterface(mft_detail::kIidImfMediaEventGenerator,
                                      event_gen_.PutVoid());
      if (FAILED(hr) || !event_gen_) {
        RTC_LOG(LS_WARNING) << "MFT QI IMFMediaEventGenerator failed hr=0x"
                            << std::hex << static_cast<unsigned long>(hr)
                            << std::dec;
        ReleaseMftCandidateState();
        return false;
      }
      is_async_ = true;
    }

    UINT32 d3d11_aware = 0;
    if (SUCCEEDED(attrs->GetUINT32(mft_detail::kMfSaD3d11Aware, &d3d11_aware)) &&
        d3d11_aware != 0) {
      (void)SetupD3D11Manager(transform_.get());
    }
  }

  DWORD in_id = 0;
  DWORD out_id = 0;
  hr = transform_->GetStreamIDs(1, &in_id, 1, &out_id);
  if (hr == E_NOTIMPL) {
    input_stream_id_ = 0;
    output_stream_id_ = 0;
  } else if (SUCCEEDED(hr)) {
    input_stream_id_ = in_id;
    output_stream_id_ = out_id;
  } else {
    ReleaseMftCandidateState();
    return false;
  }

  if (!ConfigureMediaTypes(transform_.get())) {
    ReleaseMftCandidateState();
    return false;
  }

  (void)transform_->QueryInterface(mft_detail::kIidICodecApi,
                                   codec_api_.PutVoid());
  ConfigureCodecApi(codec_api_.get());

  hr = transform_->GetOutputStreamInfo(output_stream_id_, &output_stream_info_);
  if (FAILED(hr)) {
    RTC_LOG(LS_WARNING) << "MFT GetOutputStreamInfo failed hr=0x" << std::hex
                        << static_cast<unsigned long>(hr) << std::dec;
    ReleaseMftCandidateState();
    return false;
  }

  CacheSequenceHeaderFromOutputType();

  hr = transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
  if (FAILED(hr) && hr != E_NOTIMPL) {
    RTC_LOG(LS_WARNING) << "MFT NOTIFY_BEGIN_STREAMING failed hr=0x" << std::hex
                        << static_cast<unsigned long>(hr) << std::dec;
    ReleaseMftCandidateState();
    return false;
  }
  hr = transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
  if (FAILED(hr) && hr != E_NOTIMPL) {
    RTC_LOG(LS_WARNING) << "MFT NOTIFY_START_OF_STREAM failed hr=0x" << std::hex
                        << static_cast<unsigned long>(hr) << std::dec;
    ReleaseMftCandidateState();
    return false;
  }

  return true;
}

int32_t MftH264EncoderImpl::InitEncode(const VideoCodec* codec_settings,
                                       const Settings& /*settings*/) {
  if (!codec_settings || codec_settings->codecType != kVideoCodecH264) {
    return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
  }
  if (codec_settings->maxFramerate == 0 || codec_settings->width < 2 ||
      codec_settings->height < 2) {
    return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
  }

  Release();

  mft_detail::ScopedComInit com;
  if (!com.ok()) {
    RTC_LOG(LS_ERROR) << "MFT InitEncode: CoInitializeEx failed.";
    return WEBRTC_VIDEO_CODEC_ERROR;
  }

  if (!mft_detail::LoadMfPlatFunctions(&mf_)) {
    RTC_LOG(LS_ERROR) << "MFT InitEncode: failed to load mfplat.dll.";
    return WEBRTC_VIDEO_CODEC_ERROR;
  }

  HRESULT hr = mf_.MFStartup(MF_VERSION, MFSTARTUP_LITE);
  if (FAILED(hr)) {
    RTC_LOG(LS_ERROR) << "MFT InitEncode: MFStartup failed hr=0x" << std::hex
                      << static_cast<unsigned long>(hr) << std::dec;
    Release();
    return WEBRTC_VIDEO_CODEC_ERROR;
  }
  mf_started_ = true;

  width_ = codec_settings->width;
  height_ = codec_settings->height;
  fps_ = std::max<uint32_t>(codec_settings->maxFramerate, 1u);
  const uint32_t fallback_bps =
      ClampKbpsToBps(codec_settings->maxBitrate, kDefaultBitrateBps);
  target_bps_ = ClampKbpsToBps(codec_settings->startBitrate, fallback_bps);
  sending_ = true;
  key_frame_request_ = true;
  next_sample_time_hns_ = 0;

  MFT_REGISTER_TYPE_INFO output_h264 = {
      mft_detail::kMfMediaTypeVideo,
      mft_detail::kMfVideoFormatH264,
  };
  IMFActivate** activates = nullptr;
  UINT32 count = 0;
  hr = mf_.MFTEnumEx(mft_detail::kMftCategoryVideoEncoder,
                     MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                     nullptr,
                     &output_h264,
                     &activates,
                     &count);
  if (FAILED(hr) || !activates || count == 0) {
    if (activates) {
      for (UINT32 i = 0; i < count; ++i) {
        if (activates[i]) {
          activates[i]->Release();
        }
      }
      CoTaskMemFree(activates);
    }
    RTC_LOG(LS_ERROR) << "MFT InitEncode: no hardware H.264 MFT activates.";
    Release();
    return WEBRTC_VIDEO_CODEC_ERROR;
  }

  bool initialized = false;
  for (UINT32 i = 0; i < count; ++i) {
    IMFActivate* candidate = activates[i];
    if (!candidate) {
      continue;
    }
    if (!mft_detail::HasNonEmptyHardwareUrl(candidate)) {
      continue;
    }
    if (TryInitializeActivate(candidate)) {
      initialized = true;
      break;
    }
  }

  for (UINT32 i = 0; i < count; ++i) {
    if (activates[i]) {
      activates[i]->Release();
    }
  }
  CoTaskMemFree(activates);

  if (!initialized) {
    RTC_LOG(LS_ERROR)
        << "MFT InitEncode: failed to initialize any hardware H.264 MFT.";
    Release();
    return WEBRTC_VIDEO_CODEC_ERROR;
  }

  RTC_LOG(LS_INFO) << "MediaFoundation H264 HW encoder initialized: " << width_
                   << "x" << height_ << " @ " << fps_
                   << "fps, target_bps=" << target_bps_
                   << ", async=" << (is_async_ ? "true" : "false")
                   << ", d3d11=" << (dxgi_device_manager_ ? "true" : "false");
  return WEBRTC_VIDEO_CODEC_OK;
}

bool MftH264EncoderImpl::HandleOutputStreamChange() {
  if (!transform_) {
    return false;
  }
  mft_detail::ScopedComPtr<IMFMediaType> new_out_type;
  HRESULT hr = transform_->GetOutputAvailableType(output_stream_id_, 0,
                                                  new_out_type.Put());
  if (FAILED(hr) || !new_out_type) {
    return false;
  }
  hr = transform_->SetOutputType(output_stream_id_, new_out_type.get(), 0);
  if (FAILED(hr)) {
    return false;
  }
  hr = transform_->GetOutputStreamInfo(output_stream_id_, &output_stream_info_);
  if (FAILED(hr)) {
    return false;
  }
  CacheSequenceHeaderFromOutputType();
  return true;
}

MftH264EncoderImpl::PendingFrameMeta MftH264EncoderImpl::PopMetaForTimestamp(
    int64_t sample_time_hns,
    bool has_sample_time,
    const PendingFrameMeta& fallback) {
  if (pending_frames_.empty()) {
    return fallback;
  }
  if (has_sample_time) {
    for (auto it = pending_frames_.begin(); it != pending_frames_.end(); ++it) {
      if (it->sample_time_hns == sample_time_hns) {
        PendingFrameMeta matched = *it;
        pending_frames_.erase(pending_frames_.begin(), it + 1);
        return matched;
      }
    }
  }
  PendingFrameMeta head = pending_frames_.front();
  pending_frames_.pop_front();
  return head;
}

void MftH264EncoderImpl::DeliverEncodedPacket(std::vector<uint8_t>& packet,
                                              const PendingFrameMeta& meta,
                                              bool clean_point_hint) {
  if (packet.empty() || !encoded_image_callback_) {
    return;
  }

  bool has_idr = false;
  annexb_cache_.EnsureSpsPpsOnIdr(packet, &has_idr);
  const bool is_key_frame = has_idr || clean_point_hint;

  encoded_image_.SetEncodedData(
      EncodedImageBuffer::Create(packet.data(), packet.size()));
  encoded_image_.set_size(packet.size());
  encoded_image_._encodedWidth = width_;
  encoded_image_._encodedHeight = height_;
  encoded_image_.SetRtpTimestamp(meta.rtp_timestamp);
  encoded_image_.SetSimulcastIndex(0);
  encoded_image_.ntp_time_ms_ = meta.ntp_time_ms;
  encoded_image_.capture_time_ms_ = meta.capture_time_ms;
  encoded_image_.rotation_ = meta.rotation;
  encoded_image_.content_type_ = VideoContentType::UNSPECIFIED;
  encoded_image_.timing_.flags = VideoSendTiming::kInvalid;
  encoded_image_.SetColorSpace(meta.color_space);
  encoded_image_._frameType =
      is_key_frame ? VideoFrameType::kVideoFrameKey
                   : VideoFrameType::kVideoFrameDelta;

  h264_bitstream_parser_.ParseBitstream(encoded_image_);
  encoded_image_.qp_ = h264_bitstream_parser_.GetLastSliceQp().value_or(-1);

  CodecSpecificInfo codec_specific;
  codec_specific.codecType = kVideoCodecH264;
  codec_specific.codecSpecific.H264.packetization_mode = packetization_mode_;
  codec_specific.codecSpecific.H264.temporal_idx = kNoTemporalIdx;
  codec_specific.codecSpecific.H264.base_layer_sync = false;
  codec_specific.codecSpecific.H264.idr_frame = is_key_frame;

  const auto result =
      encoded_image_callback_->OnEncodedImage(encoded_image_, &codec_specific);
  if (result.error != EncodedImageCallback::Result::OK) {
    RTC_LOG(LS_WARNING) << "MFT OnEncodedImage callback error: "
                        << result.error;
  }
}

MftH264EncoderImpl::DrainStatus MftH264EncoderImpl::DrainOneOutput(
    const PendingFrameMeta& fallback_meta,
    bool* more_output_available) {
  if (more_output_available) {
    *more_output_available = false;
  }
  for (int attempt = 0; attempt < 3; ++attempt) {
    const bool mft_provides_samples =
        (output_stream_info_.dwFlags &
         (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES |
          MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES)) != 0;

    mft_detail::ScopedComPtr<IMFSample> caller_sample;
    MFT_OUTPUT_DATA_BUFFER output_data = {};
    output_data.dwStreamID = output_stream_id_;

    if (!mft_provides_samples) {
      const DWORD min_alloc =
          std::max<DWORD>(output_stream_info_.cbSize,
                          std::max<DWORD>(width_ * height_ * 3u / 2u, 65536u));
      mft_detail::ScopedComPtr<IMFMediaBuffer> out_buf;
      if (FAILED(mf_.MFCreateMemoryBuffer(min_alloc, out_buf.Put())) ||
          !out_buf) {
        return DrainStatus::kFatalError;
      }
      if (FAILED(mf_.MFCreateSample(caller_sample.Put())) || !caller_sample) {
        return DrainStatus::kFatalError;
      }
      if (FAILED(caller_sample->AddBuffer(out_buf.get()))) {
        return DrainStatus::kFatalError;
      }
      output_data.pSample = caller_sample.get();
    }

    DWORD status = 0;
    const HRESULT hr = transform_->ProcessOutput(0, 1, &output_data, &status);

    if (output_data.pEvents) {
      output_data.pEvents->Release();
      output_data.pEvents = nullptr;
    }

    mft_detail::ScopedComPtr<IMFSample> owned_mft_sample;
    if (mft_provides_samples && output_data.pSample) {
      owned_mft_sample.Reset(output_data.pSample);
    }

    if (hr == MF_E_TRANSFORM_STREAM_CHANGE ||
        (output_data.dwStatus & MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE) != 0) {
      if (!HandleOutputStreamChange()) {
        RTC_LOG(LS_ERROR) << "MFT failed to handle MF_E_TRANSFORM_STREAM_CHANGE.";
        return DrainStatus::kFatalError;
      }
      continue;
    }

    if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) {
      return DrainStatus::kNeedMoreInput;
    }

    if (FAILED(hr)) {
      RTC_LOG(LS_ERROR) << "MFT ProcessOutput failed hr=0x" << std::hex
                        << static_cast<unsigned long>(hr) << std::dec;
      return DrainStatus::kFatalError;
    }

    IMFSample* out_sample =
        mft_provides_samples ? owned_mft_sample.get() : caller_sample.get();
    if (!out_sample) {
      return DrainStatus::kNeedMoreInput;
    }

    mft_detail::ScopedComPtr<IMFMediaBuffer> contiguous;
    if (FAILED(out_sample->ConvertToContiguousBuffer(contiguous.Put())) ||
        !contiguous) {
      return DrainStatus::kFatalError;
    }

    BYTE* data_ptr = nullptr;
    DWORD current_len = 0;
    if (FAILED(contiguous->Lock(&data_ptr, nullptr, &current_len)) ||
        !data_ptr) {
      return DrainStatus::kFatalError;
    }

    std::vector<uint8_t> packet;
    if (current_len > 0) {
      packet.assign(data_ptr, data_ptr + current_len);
    }
    contiguous->Unlock();

    LONGLONG out_pts = 0;
    const bool has_pts = SUCCEEDED(out_sample->GetSampleTime(&out_pts));
    UINT32 clean_point = 0;
    const bool clean_point_hint =
        SUCCEEDED(out_sample->GetUINT32(mft_detail::kMfSampleExtensionCleanPoint,
                                        &clean_point)) &&
        clean_point != 0;

    const PendingFrameMeta meta =
        PopMetaForTimestamp(out_pts, has_pts, fallback_meta);
    DeliverEncodedPacket(packet, meta, clean_point_hint);
    if (more_output_available) {
      *more_output_available =
          (output_data.dwStatus & MFT_OUTPUT_DATA_BUFFER_INCOMPLETE) != 0;
    }
    return DrainStatus::kProducedOutput;
  }

  return DrainStatus::kFatalError;
}

int32_t MftH264EncoderImpl::EncodeAsync(IMFSample* input_sample,
                                        const PendingFrameMeta& meta) {
  if (!event_gen_) {
    return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
  }

  // Step 1: Wait (with bounded poll) for METransformNeedInput while draining
  // any METransformHaveOutput events that may free driver pipeline slots.
  const auto input_deadline =
      std::chrono::steady_clock::now() +
      std::chrono::milliseconds(kAsyncWaitTimeoutMs);

  while (pending_need_input_ <= 0) {
    mft_detail::ScopedComPtr<IMFMediaEvent> event;
    const HRESULT hr = event_gen_->GetEvent(MF_EVENT_FLAG_NO_WAIT, event.Put());
    if (hr == MF_E_NO_EVENTS_AVAILABLE) {
      if (std::chrono::steady_clock::now() >= input_deadline) {
        RTC_LOG(LS_ERROR)
            << "MFT async encoder stalled waiting for METransformNeedInput.";
        return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
      }
      Sleep(1);
      continue;
    }
    if (FAILED(hr) || !event) {
      RTC_LOG(LS_ERROR) << "MFT async GetEvent failed hr=0x" << std::hex
                        << static_cast<unsigned long>(hr) << std::dec;
      return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
    }

    MediaEventType event_type = MEUnknown;
    if (FAILED(event->GetType(&event_type))) {
      return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
    }

    if (event_type == METransformNeedInput) {
      ++pending_need_input_;
    } else if (event_type == METransformHaveOutput) {
      bool more_output = false;
      do {
        if (DrainOneOutput(meta, &more_output) == DrainStatus::kFatalError) {
          return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
        }
      } while (more_output);
    }
  }

  // Step 2: Feed input sample.
  --pending_need_input_;
  const HRESULT in_hr =
      transform_->ProcessInput(input_stream_id_, input_sample, 0);
  if (FAILED(in_hr)) {
    RTC_LOG(LS_ERROR) << "MFT async ProcessInput failed hr=0x" << std::hex
                      << static_cast<unsigned long>(in_hr) << std::dec;
    return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
  }

  pending_frames_.push_back(meta);
  while (pending_frames_.size() > kMaxPendingMetaEntries) {
    pending_frames_.pop_front();
  }

  // Step 3: Poll for output with a bounded wait so low-latency frames emit
  // immediately without deadlocking on drivers with 1-2 frames of pipeline
  // latency or stalled drivers.
  const int poll_ms = pending_frames_.size() > kMaxInFlightFrames
                          ? kAsyncWaitTimeoutMs
                          : kAsyncPostInputPollMs;
  const auto output_deadline =
      std::chrono::steady_clock::now() + std::chrono::milliseconds(poll_ms);
  bool emitted_output = false;

  for (;;) {
    mft_detail::ScopedComPtr<IMFMediaEvent> event;
    const HRESULT hr = event_gen_->GetEvent(MF_EVENT_FLAG_NO_WAIT, event.Put());
    if (hr == MF_E_NO_EVENTS_AVAILABLE) {
      if (emitted_output) {
        break;
      }
      if (pending_need_input_ > 0 &&
          pending_frames_.size() <= kMaxInFlightFrames) {
        // MFT is ready for another input (small internal pipeline depth).
        break;
      }
      if (std::chrono::steady_clock::now() >= output_deadline) {
        if (pending_frames_.size() > kMaxInFlightFrames) {
          RTC_LOG(LS_ERROR)
              << "MFT async encoder stalled without producing output.";
          return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
        }
        break;
      }
      Sleep(1);
      continue;
    }
    if (FAILED(hr) || !event) {
      return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
    }

    MediaEventType event_type = MEUnknown;
    if (FAILED(event->GetType(&event_type))) {
      return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
    }

    if (event_type == METransformHaveOutput) {
      bool more_output = false;
      do {
        const DrainStatus drain = DrainOneOutput(meta, &more_output);
        if (drain == DrainStatus::kFatalError) {
          return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
        }
        if (drain == DrainStatus::kProducedOutput) {
          emitted_output = true;
        }
      } while (more_output);
    } else if (event_type == METransformNeedInput) {
      ++pending_need_input_;
    }
  }

  return WEBRTC_VIDEO_CODEC_OK;
}

int32_t MftH264EncoderImpl::EncodeSync(IMFSample* input_sample,
                                       const PendingFrameMeta& meta) {
  HRESULT hr = transform_->ProcessInput(input_stream_id_, input_sample, 0);
  if (hr == MF_E_NOTACCEPTING) {
    for (;;) {
      const DrainStatus drain = DrainOneOutput(meta);
      if (drain == DrainStatus::kFatalError) {
        return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
      }
      if (drain == DrainStatus::kNeedMoreInput) {
        break;
      }
    }
    hr = transform_->ProcessInput(input_stream_id_, input_sample, 0);
  }
  if (FAILED(hr)) {
    RTC_LOG(LS_ERROR) << "MFT sync ProcessInput failed hr=0x" << std::hex
                      << static_cast<unsigned long>(hr) << std::dec;
    return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
  }

  pending_frames_.push_back(meta);
  while (pending_frames_.size() > kMaxPendingMetaEntries) {
    pending_frames_.pop_front();
  }

  for (;;) {
    const DrainStatus drain = DrainOneOutput(meta);
    if (drain == DrainStatus::kFatalError) {
      return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
    }
    if (drain == DrainStatus::kNeedMoreInput) {
      break;
    }
  }
  return WEBRTC_VIDEO_CODEC_OK;
}

int32_t MftH264EncoderImpl::Encode(
    const VideoFrame& input_frame,
    const std::vector<VideoFrameType>* frame_types) {
  if (!transform_ || !encoded_image_callback_) {
    return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
  }

  if (!sending_) {
    return WEBRTC_VIDEO_CODEC_NO_OUTPUT;
  }

  const bool has_frame_types = frame_types != nullptr && !frame_types->empty();
  if (has_frame_types && (*frame_types)[0] == VideoFrameType::kEmptyFrame) {
    return WEBRTC_VIDEO_CODEC_NO_OUTPUT;
  }

  const bool send_key_frame =
      key_frame_request_ ||
      (has_frame_types && (*frame_types)[0] == VideoFrameType::kVideoFrameKey);

  mft_detail::ScopedComInit com;
  if (!com.ok()) {
    return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
  }

  scoped_refptr<I420BufferInterface> i420 =
      input_frame.video_frame_buffer()->ToI420();
  if (!i420) {
    RTC_LOG(LS_ERROR) << "MFT Encode: failed to convert input frame to I420.";
    return WEBRTC_VIDEO_CODEC_ERROR;
  }
  if (static_cast<uint32_t>(i420->width()) != width_ ||
      static_cast<uint32_t>(i420->height()) != height_) {
    RTC_LOG(LS_WARNING) << "MFT Encode: frame dimensions " << i420->width()
                        << "x" << i420->height()
                        << " do not match configured " << width_ << "x"
                        << height_;
    return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
  }

  const DWORD nv12_size = static_cast<DWORD>(width_ * height_ * 3u / 2u);
  mft_detail::ScopedComPtr<IMFMediaBuffer> in_buffer;
  if (FAILED(mf_.MFCreateMemoryBuffer(nv12_size, in_buffer.Put())) ||
      !in_buffer) {
    return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
  }

  BYTE* dst = nullptr;
  if (FAILED(in_buffer->Lock(&dst, nullptr, nullptr)) || !dst) {
    return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
  }

  const int conv_res = libyuv::I420ToNV12(
      i420->DataY(), i420->StrideY(), i420->DataU(), i420->StrideU(),
      i420->DataV(), i420->StrideV(), dst, static_cast<int>(width_),
      dst + static_cast<size_t>(width_) * height_, static_cast<int>(width_),
      static_cast<int>(width_), static_cast<int>(height_));
  in_buffer->Unlock();
  if (conv_res != 0 || FAILED(in_buffer->SetCurrentLength(nv12_size))) {
    return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
  }

  mft_detail::ScopedComPtr<IMFSample> in_sample;
  if (FAILED(mf_.MFCreateSample(in_sample.Put())) || !in_sample ||
      FAILED(in_sample->AddBuffer(in_buffer.get()))) {
    return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
  }

  const int64_t duration_hns = 10000000LL / std::max<uint32_t>(fps_, 1u);
  const int64_t sample_time_hns = next_sample_time_hns_;
  next_sample_time_hns_ += duration_hns;
  (void)in_sample->SetSampleTime(sample_time_hns);
  (void)in_sample->SetSampleDuration(duration_hns);

  if (send_key_frame) {
    SetCodecApiUint32(codec_api_.get(),
                      mft_detail::kCodecApiAvEncVideoForceKeyFrame, 1,
                      "AVEncVideoForceKeyFrame");
    key_frame_request_ = false;
  }

  PendingFrameMeta meta;
  meta.sample_time_hns = sample_time_hns;
  meta.rtp_timestamp = input_frame.rtp_timestamp();
  meta.ntp_time_ms = input_frame.ntp_time_ms();
  meta.capture_time_ms = input_frame.render_time_ms();
  meta.rotation = input_frame.rotation();
  meta.color_space = input_frame.color_space();

  if (is_async_) {
    return EncodeAsync(in_sample.get(), meta);
  }
  return EncodeSync(in_sample.get(), meta);
}

void MftH264EncoderImpl::SetRates(const RateControlParameters& parameters) {
  if (!transform_) {
    return;
  }

  const uint32_t target_bps = parameters.bitrate.get_sum_bps();
  if (target_bps == 0) {
    sending_ = false;
    return;
  }

  if (std::isfinite(parameters.framerate_fps) &&
      parameters.framerate_fps > 0.0) {
    fps_ = static_cast<uint32_t>(
        std::clamp(std::round(parameters.framerate_fps), 1.0, 240.0));
  }

  target_bps_ = std::max<uint32_t>(target_bps, kMinBitrateBps);
  if (!sending_) {
    sending_ = true;
    key_frame_request_ = true;
  }

  mft_detail::ScopedComInit com;
  if (com.ok() && codec_api_) {
    SetCodecApiUint32(codec_api_.get(),
                      mft_detail::kCodecApiAvEncCommonMeanBitRate, target_bps_,
                      "AVEncCommonMeanBitRate");
  }
}

VideoEncoder::EncoderInfo MftH264EncoderImpl::GetEncoderInfo() const {
  EncoderInfo info;
  info.supports_native_handle = false;
  info.implementation_name = "MediaFoundation H264 Encoder";
  info.is_hardware_accelerated = true;
  info.supports_simulcast = false;
  info.requested_resolution_alignment = 2;
  info.scaling_settings =
      VideoEncoder::ScalingSettings(kLowH264QpThreshold, kHighH264QpThreshold);
  info.has_trusted_rate_controller = false;
  info.preferred_pixel_formats = {VideoFrameBuffer::Type::kI420};
  return info;
}

}  // namespace webrtc
