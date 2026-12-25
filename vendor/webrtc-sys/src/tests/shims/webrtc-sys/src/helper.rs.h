// Minimal test-only shim matching cxxbridge output for src/helper.rs.

#ifndef WEBRTC_SYS_TEST_SHIM_HELPER_RS_H_
#define WEBRTC_SYS_TEST_SHIM_HELPER_RS_H_

#include <memory>

namespace livekit_ffi {

struct MediaStreamPtr {
  std::shared_ptr<MediaStream> ptr;
};
struct CandidatePtr {
  std::shared_ptr<Candidate> ptr;
};
struct AudioTrackPtr {
  std::shared_ptr<AudioTrack> ptr;
};
struct VideoTrackPtr {
  std::shared_ptr<VideoTrack> ptr;
};
struct RtpSenderPtr {
  std::shared_ptr<RtpSender> ptr;
};
struct RtpReceiverPtr {
  std::shared_ptr<RtpReceiver> ptr;
};
struct RtpTransceiverPtr {
  std::shared_ptr<RtpTransceiver> ptr;
};

}  // namespace livekit_ffi

#endif  // WEBRTC_SYS_TEST_SHIM_HELPER_RS_H_
