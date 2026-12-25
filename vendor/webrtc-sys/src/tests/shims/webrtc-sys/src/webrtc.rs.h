// Minimal test-only shim matching cxxbridge output for src/webrtc.rs.

#ifndef WEBRTC_SYS_TEST_SHIM_WEBRTC_RS_H_
#define WEBRTC_SYS_TEST_SHIM_WEBRTC_RS_H_

#include <cstdint>

namespace livekit_ffi {

enum class MediaType : std::int32_t {
  Audio = 0,
  Video = 1,
  Data = 2,
  Unsupported = 3,
};

enum class Priority : std::int32_t {
  VeryLow = 0,
  Low = 1,
  Medium = 2,
  High = 3,
};

enum class RtpTransceiverDirection : std::int32_t {
  SendRecv = 0,
  SendOnly = 1,
  RecvOnly = 2,
  Inactive = 3,
  Stopped = 4,
};

enum class LoggingSeverity : std::int32_t {
  Verbose = 0,
  Info = 1,
  Warning = 2,
  Error = 3,
  None = 4,
};

enum class VideoEncoderBackend : std::int32_t {
  Auto = 0,
  Software = 1,
  Hardware = 2,
  Nvenc = 3,
  Vaapi = 4,
  VideoToolbox = 5,
  PreEncoded = 6,
};

}  // namespace livekit_ffi

#endif  // WEBRTC_SYS_TEST_SHIM_WEBRTC_RS_H_
