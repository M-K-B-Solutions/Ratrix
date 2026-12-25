// RATRIX PATCH (v0.4.11): Pure VA-API rate-control math and dirty-state
// helpers shared between vaapi_h264_encoder_wrapper.{h,cpp} and unit tests.

#ifndef VAAPI_RC_HELPER_H_
#define VAAPI_RC_HELPER_H_

#include <cstdint>

namespace livekit_ffi {

inline constexpr uint32_t kVaapiNumUnitsInTick = 1u;
inline constexpr uint32_t kVaapiRcWindowSizeMs = 1000u;
inline constexpr uint32_t kVaapiMaxQp = 51u;

inline int ClampVaapiFrameRate(int frame_rate) {
  return frame_rate < 1 ? 1 : frame_rate;
}

inline uint32_t ClampVaapiBitrate(int bitrate) {
  return bitrate < 1 ? 1u : static_cast<uint32_t>(bitrate);
}

// H.264 VUI / VA-API timing: fps = time_scale / (2 * num_units_in_tick).
inline uint32_t ComputeVaapiTimeScale(int frame_rate) {
  return static_cast<uint32_t>(ClampVaapiFrameRate(frame_rate)) * 2u;
}

inline uint32_t ComputeVaapiTargetPercentage(int rc_mode, int va_rc_cbr) {
  return rc_mode == va_rc_cbr ? 100u : 80u;
}

inline uint32_t ComputeVaapiHrdBufferSize(uint32_t bitrate_bps) {
  return bitrate_bps < 1u ? 1u : bitrate_bps;
}

inline uint32_t ComputeVaapiHrdInitialFullness(uint32_t buffer_size) {
  return buffer_size / 2u;
}

// Updates stored VA-API frame rate and bitrate with >= 1 clamping and marks
// `rc_params_dirty = true` whenever either value changes.
inline bool ApplyVaapiRateUpdate(int& current_frame_rate,
                                 uint32_t& current_bitrate,
                                 bool& rc_params_dirty,
                                 int new_frame_rate,
                                 int new_bitrate) {
  const int clamped_fps = ClampVaapiFrameRate(new_frame_rate);
  const uint32_t clamped_bps = ClampVaapiBitrate(new_bitrate);
  if (current_frame_rate != clamped_fps || current_bitrate != clamped_bps) {
    current_frame_rate = clamped_fps;
    current_bitrate = clamped_bps;
    rc_params_dirty = true;
    return true;
  }
  return false;
}

}  // namespace livekit_ffi

#endif  // VAAPI_RC_HELPER_H_
