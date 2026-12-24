#if defined(_WIN32)

#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif

#include <windows.h>

#include <cuda.h>
#include "nvcuvid.h"

#include <mutex>

// Lazy Win32 loader for nvcuda.dll and nvcuvid.dll so Windows builds with
// USE_NVIDIA_VIDEO_CODEC=1 never hard-import CUDA/NVDEC DLLs (no cuda.lib or
// nvcuvid.lib). Missing DLLs or symbols return CUDA_ERROR_NO_DEVICE instead of
// aborting. nvEncodeAPI64.dll continues to use NvEncoder.cpp's LoadLibrary path.

#define LK_CUDA_STR_INNER(x) #x
#define LK_CUDA_STR(x) LK_CUDA_STR_INNER(x)

namespace {

HMODULE LoadCudaDll() {
  static std::once_flag once;
  static HMODULE module = nullptr;
  std::call_once(once, [] { module = LoadLibraryA("nvcuda.dll"); });
  return module;
}

HMODULE LoadCuvidDll() {
  static std::once_flag once;
  static HMODULE module = nullptr;
  std::call_once(once, [] { module = LoadLibraryA("nvcuvid.dll"); });
  return module;
}

template <typename FnPtr>
FnPtr ResolveCudaProc(const char* name) {
  HMODULE module = LoadCudaDll();
  if (!module) {
    return nullptr;
  }
  return reinterpret_cast<FnPtr>(GetProcAddress(module, name));
}

template <typename FnPtr>
FnPtr ResolveCuvidProc(const char* name) {
  HMODULE module = LoadCuvidDll();
  if (!module) {
    return nullptr;
  }
  return reinterpret_cast<FnPtr>(GetProcAddress(module, name));
}

}  // namespace

#define LK_CUDA_LOAD(fn_type, name)                                     \
  static std::once_flag lk_once_##name;                                 \
  static fn_type lk_fn_##name = nullptr;                                \
  std::call_once(lk_once_##name, [] {                                   \
    lk_fn_##name = ResolveCudaProc<fn_type>(LK_CUDA_STR(name));         \
  });                                                                   \
  if (!lk_fn_##name) {                                                  \
    return CUDA_ERROR_NO_DEVICE;                                        \
  }

#define LK_CUVID_LOAD(fn_type, name)                                    \
  static std::once_flag lk_once_##name;                                 \
  static fn_type lk_fn_##name = nullptr;                                \
  std::call_once(lk_once_##name, [] {                                   \
    lk_fn_##name = ResolveCuvidProc<fn_type>(LK_CUDA_STR(name));        \
  });                                                                   \
  if (!lk_fn_##name) {                                                  \
    return CUDA_ERROR_NO_DEVICE;                                        \
  }

extern "C" {

// --- nvcuda.dll wrappers ---

CUresult CUDAAPI cuInit(unsigned int Flags) {
  using Fn = CUresult(CUDAAPI*)(unsigned int);
  LK_CUDA_LOAD(Fn, cuInit);
  return lk_fn_cuInit(Flags);
}

CUresult CUDAAPI cuDriverGetVersion(int* driverVersion) {
  using Fn = CUresult(CUDAAPI*)(int*);
  LK_CUDA_LOAD(Fn, cuDriverGetVersion);
  return lk_fn_cuDriverGetVersion(driverVersion);
}

CUresult CUDAAPI cuGetErrorName(CUresult error, const char** pStr) {
  using Fn = CUresult(CUDAAPI*)(CUresult, const char**);
  static std::once_flag once;
  static Fn fn = nullptr;
  std::call_once(once, [] {
    fn = ResolveCudaProc<Fn>(LK_CUDA_STR(cuGetErrorName));
  });
  if (!fn) {
    if (pStr) {
      *pStr = (error == CUDA_ERROR_NO_DEVICE) ? "CUDA_ERROR_NO_DEVICE"
                                              : "CUDA_ERROR_UNKNOWN";
    }
    return CUDA_ERROR_NO_DEVICE;
  }
  return fn(error, pStr);
}

CUresult CUDAAPI cuDeviceGet(CUdevice* device, int ordinal) {
  using Fn = CUresult(CUDAAPI*)(CUdevice*, int);
  LK_CUDA_LOAD(Fn, cuDeviceGet);
  return lk_fn_cuDeviceGet(device, ordinal);
}

CUresult CUDAAPI cuDeviceGetCount(int* count) {
  using Fn = CUresult(CUDAAPI*)(int*);
  LK_CUDA_LOAD(Fn, cuDeviceGetCount);
  return lk_fn_cuDeviceGetCount(count);
}

CUresult CUDAAPI cuDeviceGetName(char* name, int len, CUdevice dev) {
  using Fn = CUresult(CUDAAPI*)(char*, int, CUdevice);
  LK_CUDA_LOAD(Fn, cuDeviceGetName);
  return lk_fn_cuDeviceGetName(name, len, dev);
}

CUresult CUDAAPI cuDeviceGetAttribute(int* pi,
                                      CUdevice_attribute attrib,
                                      CUdevice dev) {
  using Fn = CUresult(CUDAAPI*)(int*, CUdevice_attribute, CUdevice);
  LK_CUDA_LOAD(Fn, cuDeviceGetAttribute);
  return lk_fn_cuDeviceGetAttribute(pi, attrib, dev);
}

#if CUDA_VERSION >= 13000
CUresult CUDAAPI cuCtxCreate(CUcontext* pctx,
                             CUctxCreateParams* ctxCreateParams,
                             unsigned int flags,
                             CUdevice dev) {
  using Fn =
      CUresult(CUDAAPI*)(CUcontext*, CUctxCreateParams*, unsigned int, CUdevice);
  LK_CUDA_LOAD(Fn, cuCtxCreate);
  return lk_fn_cuCtxCreate(pctx, ctxCreateParams, flags, dev);
}
#else
CUresult CUDAAPI cuCtxCreate(CUcontext* pctx,
                             unsigned int flags,
                             CUdevice dev) {
  using Fn = CUresult(CUDAAPI*)(CUcontext*, unsigned int, CUdevice);
  LK_CUDA_LOAD(Fn, cuCtxCreate);
  return lk_fn_cuCtxCreate(pctx, flags, dev);
}
#endif

CUresult CUDAAPI cuCtxDestroy(CUcontext ctx) {
  using Fn = CUresult(CUDAAPI*)(CUcontext);
  LK_CUDA_LOAD(Fn, cuCtxDestroy);
  return lk_fn_cuCtxDestroy(ctx);
}

CUresult CUDAAPI cuCtxPushCurrent(CUcontext ctx) {
  using Fn = CUresult(CUDAAPI*)(CUcontext);
  LK_CUDA_LOAD(Fn, cuCtxPushCurrent);
  return lk_fn_cuCtxPushCurrent(ctx);
}

CUresult CUDAAPI cuCtxPopCurrent(CUcontext* pctx) {
  using Fn = CUresult(CUDAAPI*)(CUcontext*);
  LK_CUDA_LOAD(Fn, cuCtxPopCurrent);
  return lk_fn_cuCtxPopCurrent(pctx);
}

CUresult CUDAAPI cuCtxSetCurrent(CUcontext ctx) {
  using Fn = CUresult(CUDAAPI*)(CUcontext);
  LK_CUDA_LOAD(Fn, cuCtxSetCurrent);
  return lk_fn_cuCtxSetCurrent(ctx);
}

CUresult CUDAAPI cuCtxGetCurrent(CUcontext* pctx) {
  using Fn = CUresult(CUDAAPI*)(CUcontext*);
  LK_CUDA_LOAD(Fn, cuCtxGetCurrent);
  return lk_fn_cuCtxGetCurrent(pctx);
}

CUresult CUDAAPI cuCtxGetDevice(CUdevice* device) {
  using Fn = CUresult(CUDAAPI*)(CUdevice*);
  LK_CUDA_LOAD(Fn, cuCtxGetDevice);
  return lk_fn_cuCtxGetDevice(device);
}

CUresult CUDAAPI cuMemAlloc(CUdeviceptr* dptr, size_t bytesize) {
  using Fn = CUresult(CUDAAPI*)(CUdeviceptr*, size_t);
  LK_CUDA_LOAD(Fn, cuMemAlloc);
  return lk_fn_cuMemAlloc(dptr, bytesize);
}

CUresult CUDAAPI cuMemAllocPitch(CUdeviceptr* dptr,
                                 size_t* pPitch,
                                 size_t WidthInBytes,
                                 size_t Height,
                                 unsigned int ElementSizeBytes) {
  using Fn =
      CUresult(CUDAAPI*)(CUdeviceptr*, size_t*, size_t, size_t, unsigned int);
  LK_CUDA_LOAD(Fn, cuMemAllocPitch);
  return lk_fn_cuMemAllocPitch(dptr, pPitch, WidthInBytes, Height,
                               ElementSizeBytes);
}

CUresult CUDAAPI cuMemFree(CUdeviceptr dptr) {
  using Fn = CUresult(CUDAAPI*)(CUdeviceptr);
  LK_CUDA_LOAD(Fn, cuMemFree);
  return lk_fn_cuMemFree(dptr);
}

CUresult CUDAAPI cuMemcpy2D(const CUDA_MEMCPY2D* pCopy) {
  using Fn = CUresult(CUDAAPI*)(const CUDA_MEMCPY2D*);
  LK_CUDA_LOAD(Fn, cuMemcpy2D);
  return lk_fn_cuMemcpy2D(pCopy);
}

CUresult CUDAAPI cuMemcpy2DUnaligned(const CUDA_MEMCPY2D* pCopy) {
  using Fn = CUresult(CUDAAPI*)(const CUDA_MEMCPY2D*);
  LK_CUDA_LOAD(Fn, cuMemcpy2DUnaligned);
  return lk_fn_cuMemcpy2DUnaligned(pCopy);
}

CUresult CUDAAPI cuMemcpy2DAsync(const CUDA_MEMCPY2D* pCopy, CUstream hStream) {
  using Fn = CUresult(CUDAAPI*)(const CUDA_MEMCPY2D*, CUstream);
  LK_CUDA_LOAD(Fn, cuMemcpy2DAsync);
  return lk_fn_cuMemcpy2DAsync(pCopy, hStream);
}

CUresult CUDAAPI cuArrayDestroy(CUarray hArray) {
  using Fn = CUresult(CUDAAPI*)(CUarray);
  LK_CUDA_LOAD(Fn, cuArrayDestroy);
  return lk_fn_cuArrayDestroy(hArray);
}

CUresult CUDAAPI cuStreamCreate(CUstream* phStream, unsigned int Flags) {
  using Fn = CUresult(CUDAAPI*)(CUstream*, unsigned int);
  LK_CUDA_LOAD(Fn, cuStreamCreate);
  return lk_fn_cuStreamCreate(phStream, Flags);
}

CUresult CUDAAPI cuStreamSynchronize(CUstream hStream) {
  using Fn = CUresult(CUDAAPI*)(CUstream);
  LK_CUDA_LOAD(Fn, cuStreamSynchronize);
  return lk_fn_cuStreamSynchronize(hStream);
}

CUresult CUDAAPI cuStreamDestroy(CUstream hStream) {
  using Fn = CUresult(CUDAAPI*)(CUstream);
  LK_CUDA_LOAD(Fn, cuStreamDestroy);
  return lk_fn_cuStreamDestroy(hStream);
}

// --- nvcuvid.dll wrappers ---

CUresult CUDAAPI cuvidGetDecoderCaps(CUVIDDECODECAPS* pdc) {
  using Fn = CUresult(CUDAAPI*)(CUVIDDECODECAPS*);
  LK_CUVID_LOAD(Fn, cuvidGetDecoderCaps);
  return lk_fn_cuvidGetDecoderCaps(pdc);
}

CUresult CUDAAPI cuvidCreateDecoder(CUvideodecoder* phDecoder,
                                    CUVIDDECODECREATEINFO* pdci) {
  using Fn = CUresult(CUDAAPI*)(CUvideodecoder*, CUVIDDECODECREATEINFO*);
  LK_CUVID_LOAD(Fn, cuvidCreateDecoder);
  return lk_fn_cuvidCreateDecoder(phDecoder, pdci);
}

CUresult CUDAAPI cuvidDestroyDecoder(CUvideodecoder hDecoder) {
  using Fn = CUresult(CUDAAPI*)(CUvideodecoder);
  LK_CUVID_LOAD(Fn, cuvidDestroyDecoder);
  return lk_fn_cuvidDestroyDecoder(hDecoder);
}

CUresult CUDAAPI
cuvidReconfigureDecoder(CUvideodecoder hDecoder,
                        CUVIDRECONFIGUREDECODERINFO* pDecReconfigParams) {
  using Fn = CUresult(CUDAAPI*)(CUvideodecoder, CUVIDRECONFIGUREDECODERINFO*);
  LK_CUVID_LOAD(Fn, cuvidReconfigureDecoder);
  return lk_fn_cuvidReconfigureDecoder(hDecoder, pDecReconfigParams);
}

CUresult CUDAAPI cuvidDecodePicture(CUvideodecoder hDecoder,
                                    CUVIDPICPARAMS* pPicParams) {
  using Fn = CUresult(CUDAAPI*)(CUvideodecoder, CUVIDPICPARAMS*);
  LK_CUVID_LOAD(Fn, cuvidDecodePicture);
  return lk_fn_cuvidDecodePicture(hDecoder, pPicParams);
}

CUresult CUDAAPI cuvidGetDecodeStatus(CUvideodecoder hDecoder,
                                      int nPicIdx,
                                      CUVIDGETDECODESTATUS* pDecodeStatus) {
  using Fn = CUresult(CUDAAPI*)(CUvideodecoder, int, CUVIDGETDECODESTATUS*);
  LK_CUVID_LOAD(Fn, cuvidGetDecodeStatus);
  return lk_fn_cuvidGetDecodeStatus(hDecoder, nPicIdx, pDecodeStatus);
}

#if defined(__CUVID_DEVPTR64)
CUresult CUDAAPI cuvidMapVideoFrame64(CUvideodecoder hDecoder,
                                      int nPicIdx,
                                      unsigned long long* pDevPtr,
                                      unsigned int* pPitch,
                                      CUVIDPROCPARAMS* pVPP) {
  using Fn = CUresult(CUDAAPI*)(CUvideodecoder, int, unsigned long long*,
                                unsigned int*, CUVIDPROCPARAMS*);
  LK_CUVID_LOAD(Fn, cuvidMapVideoFrame64);
  return lk_fn_cuvidMapVideoFrame64(hDecoder, nPicIdx, pDevPtr, pPitch, pVPP);
}

CUresult CUDAAPI cuvidUnmapVideoFrame64(CUvideodecoder hDecoder,
                                        unsigned long long DevPtr) {
  using Fn = CUresult(CUDAAPI*)(CUvideodecoder, unsigned long long);
  LK_CUVID_LOAD(Fn, cuvidUnmapVideoFrame64);
  return lk_fn_cuvidUnmapVideoFrame64(hDecoder, DevPtr);
}
#else
CUresult CUDAAPI cuvidMapVideoFrame(CUvideodecoder hDecoder,
                                    int nPicIdx,
                                    unsigned int* pDevPtr,
                                    unsigned int* pPitch,
                                    CUVIDPROCPARAMS* pVPP) {
  using Fn = CUresult(CUDAAPI*)(CUvideodecoder, int, unsigned int*,
                                unsigned int*, CUVIDPROCPARAMS*);
  LK_CUVID_LOAD(Fn, cuvidMapVideoFrame);
  return lk_fn_cuvidMapVideoFrame(hDecoder, nPicIdx, pDevPtr, pPitch, pVPP);
}

CUresult CUDAAPI cuvidUnmapVideoFrame(CUvideodecoder hDecoder,
                                      unsigned int DevPtr) {
  using Fn = CUresult(CUDAAPI*)(CUvideodecoder, unsigned int);
  LK_CUVID_LOAD(Fn, cuvidUnmapVideoFrame);
  return lk_fn_cuvidUnmapVideoFrame(hDecoder, DevPtr);
}
#endif

CUresult CUDAAPI cuvidCtxLockCreate(CUvideoctxlock* pLock, CUcontext ctx) {
  using Fn = CUresult(CUDAAPI*)(CUvideoctxlock*, CUcontext);
  LK_CUVID_LOAD(Fn, cuvidCtxLockCreate);
  return lk_fn_cuvidCtxLockCreate(pLock, ctx);
}

CUresult CUDAAPI cuvidCtxLockDestroy(CUvideoctxlock lck) {
  using Fn = CUresult(CUDAAPI*)(CUvideoctxlock);
  LK_CUVID_LOAD(Fn, cuvidCtxLockDestroy);
  return lk_fn_cuvidCtxLockDestroy(lck);
}

CUresult CUDAAPI cuvidCreateVideoParser(CUvideoparser* pObj,
                                        CUVIDPARSERPARAMS* pParams) {
  using Fn = CUresult(CUDAAPI*)(CUvideoparser*, CUVIDPARSERPARAMS*);
  LK_CUVID_LOAD(Fn, cuvidCreateVideoParser);
  return lk_fn_cuvidCreateVideoParser(pObj, pParams);
}

CUresult CUDAAPI cuvidParseVideoData(CUvideoparser obj,
                                     CUVIDSOURCEDATAPACKET* pPacket) {
  using Fn = CUresult(CUDAAPI*)(CUvideoparser, CUVIDSOURCEDATAPACKET*);
  LK_CUVID_LOAD(Fn, cuvidParseVideoData);
  return lk_fn_cuvidParseVideoData(obj, pPacket);
}

CUresult CUDAAPI cuvidDestroyVideoParser(CUvideoparser obj) {
  using Fn = CUresult(CUDAAPI*)(CUvideoparser);
  LK_CUVID_LOAD(Fn, cuvidDestroyVideoParser);
  return lk_fn_cuvidDestroyVideoParser(obj);
}

}  // extern "C"

#undef LK_CUVID_LOAD
#undef LK_CUDA_LOAD
#undef LK_CUDA_STR
#undef LK_CUDA_STR_INNER

#endif  // defined(_WIN32)
