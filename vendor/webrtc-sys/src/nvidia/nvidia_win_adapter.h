#ifndef WEBRTC_SYS_NVIDIA_WIN_ADAPTER_H_
#define WEBRTC_SYS_NVIDIA_WIN_ADAPTER_H_

#include <cstdint>

#if defined(_WIN32)
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <dxgi.h>
#endif

namespace livekit_ffi {

// PCI Vendor ID for NVIDIA Corporation.
constexpr uint32_t kNvidiaPciVendorId = 0x10DE;

inline bool IsHardwareNvidiaAdapterDesc(uint32_t vendor_id, bool is_software) {
  return !is_software && vendor_id == kNvidiaPciVendorId;
}

#if defined(_WIN32)
// RATRIX PATCH: verify an active hardware NVIDIA PCI adapter is present on
// Windows without calling cuInit() (preserving P08 idle RSS) and without
// adding link-time library dependencies. Prevents leftover nvcuda.dll /
// nvcuvid.dll / nvEncodeAPI64.dll files on AMD/Intel hosts from advertising
// NVDEC/NVENC in SDP.
inline bool HasNvidiaWindowsGpuAdapter() {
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

  // IID_IDXGIFactory1: {770aae78-f26f-4dba-a829-253c83d1b387}
  // Defined inline to avoid requiring dxguid.lib at link time.
  static constexpr GUID kIidIdxgiFactory1 = {
      0x770aae78,
      0xf26f,
      0x4dba,
      {0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87}};

  IDXGIFactory1* factory = nullptr;
  if (FAILED(create_factory(kIidIdxgiFactory1,
                            reinterpret_cast<void**>(&factory))) ||
      !factory) {
    FreeLibrary(dxgi);
    return false;
  }

  bool found_nvidia = false;
  for (UINT i = 0;; ++i) {
    IDXGIAdapter1* adapter = nullptr;
    const HRESULT hr = factory->EnumAdapters1(i, &adapter);
    if (hr == DXGI_ERROR_NOT_FOUND || FAILED(hr) || !adapter) {
      break;
    }

    DXGI_ADAPTER_DESC1 desc = {};
    if (SUCCEEDED(adapter->GetDesc1(&desc))) {
      const bool is_software = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) != 0;
      if (IsHardwareNvidiaAdapterDesc(desc.VendorId, is_software)) {
        found_nvidia = true;
      }
    }
    adapter->Release();
    if (found_nvidia) {
      break;
    }
  }

  factory->Release();
  FreeLibrary(dxgi);
  return found_nvidia;
}
#endif  // defined(_WIN32)

}  // namespace livekit_ffi

#endif  // WEBRTC_SYS_NVIDIA_WIN_ADAPTER_H_
