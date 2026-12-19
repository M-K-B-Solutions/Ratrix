#ifndef WEBRTC_NVIDIA_NVDEC_SURFACE_SIZE_H_
#define WEBRTC_NVIDIA_NVDEC_SURFACE_SIZE_H_

#include <algorithm>

#include "api/video_codecs/video_decoder.h"

namespace webrtc {

// RATRIX PATCH (v0.4.1): compute the initial NVDEC max surface dimensions from
// VideoDecoder::Settings::max_render_resolution(). Returns 0x0 when the
// resolution hint is unset so NvDecoder sizes its surface pool to the incoming
// stream on the first sequence header instead of always allocating a 4096x4096
// pool. Otherwise the hint is aligned up to a multiple of 16 and clamped to
// [640x360, 4096x4096].
inline void ComputeNvdecMaxDimensions(const VideoDecoder::Settings& settings,
                                      int* max_width,
                                      int* max_height) {
  const RenderResolution resolution = settings.max_render_resolution();
  if (!resolution.Valid()) {
    *max_width = 0;
    *max_height = 0;
    return;
  }
  auto align16 = [](int value) { return (value + 15) & ~15; };
  *max_width = std::clamp(align16(resolution.Width()), 640, 4096);
  *max_height = std::clamp(align16(resolution.Height()), 360, 4096);
}

}  // namespace webrtc

#endif  // WEBRTC_NVIDIA_NVDEC_SURFACE_SIZE_H_
