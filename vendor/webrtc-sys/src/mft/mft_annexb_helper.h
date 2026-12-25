// RATRIX PATCH (v0.4.11): Portable Annex-B SPS/PPS extraction, caching, and
// IDR prepending helper shared between MftH264EncoderImpl (Windows) and Linux
// unit tests.

#ifndef WEBRTC_SYS_MFT_ANNEXB_HELPER_H_
#define WEBRTC_SYS_MFT_ANNEXB_HELPER_H_

#include <cstddef>
#include <cstdint>
#include <span>
#include <vector>

#include "common_video/h264/h264_common.h"

namespace webrtc {
namespace mft_detail {

struct AnnexBFrameSummary {
  bool has_sps = false;
  bool has_pps = false;
  bool has_idr = false;
  // Byte offset immediately following the last SPS NALU payload, used to insert
  // a missing PPS after SPS while preserving SPS -> PPS -> IDR order.
  size_t sps_end_offset = 0;
};

// Caches the latest H.264 Annex-B SPS and PPS NALUs (normalized with 4-byte
// start codes 00 00 00 01) from either MF_MT_MPEG_SEQUENCE_HEADER or encoded
// frames, and injects missing parameter sets onto subsequent IDR access units.
class MftAnnexBSpsPpsCache {
 public:
  void Clear() {
    sps_.clear();
    pps_.clear();
  }

  bool HasSps() const { return !sps_.empty(); }
  bool HasPps() const { return !pps_.empty(); }
  bool HasSpsAndPps() const { return !sps_.empty() && !pps_.empty(); }

  const std::vector<uint8_t>& sps() const { return sps_; }
  const std::vector<uint8_t>& pps() const { return pps_; }

  // Extracts and caches any SPS/PPS NALUs present in an Annex-B byte span.
  AnnexBFrameSummary UpdateFromAnnexB(std::span<const uint8_t> data) {
    AnnexBFrameSummary summary;
    if (data.empty()) {
      return summary;
    }

    const std::vector<H264::NaluIndex> nalus = H264::FindNaluIndices(data);
    for (const H264::NaluIndex& nalu : nalus) {
      if (nalu.payload_size == 0 ||
          nalu.payload_start_offset + nalu.payload_size > data.size()) {
        continue;
      }
      const H264::NaluType type =
          H264::ParseNaluType(data[nalu.payload_start_offset]);
      if (type == H264::kSps) {
        summary.has_sps = true;
        summary.sps_end_offset = nalu.payload_start_offset + nalu.payload_size;
        StoreNormalizedNalu(
            data.subspan(nalu.payload_start_offset, nalu.payload_size), &sps_);
      } else if (type == H264::kPps) {
        summary.has_pps = true;
        StoreNormalizedNalu(
            data.subspan(nalu.payload_start_offset, nalu.payload_size), &pps_);
      } else if (type == H264::kIdr) {
        summary.has_idr = true;
      }
    }
    return summary;
  }

  // Updates cached SPS/PPS from `frame_bytes` and, if the frame contains an IDR
  // slice missing SPS and/or PPS, injects the cached parameter sets in valid
  // SPS -> PPS -> IDR order. Returns true when `frame_bytes` was modified.
  bool EnsureSpsPpsOnIdr(std::vector<uint8_t>& frame_bytes,
                         bool* is_idr_out = nullptr) {
    const AnnexBFrameSummary summary = UpdateFromAnnexB(frame_bytes);
    if (is_idr_out) {
      *is_idr_out = summary.has_idr;
    }
    if (!summary.has_idr) {
      return false;
    }

    const bool need_sps = !summary.has_sps && !sps_.empty();
    const bool need_pps = !summary.has_pps && !pps_.empty();
    if (!need_sps && !need_pps) {
      return false;
    }

    if (need_sps && need_pps) {
      std::vector<uint8_t> out;
      out.reserve(sps_.size() + pps_.size() + frame_bytes.size());
      out.insert(out.end(), sps_.begin(), sps_.end());
      out.insert(out.end(), pps_.begin(), pps_.end());
      out.insert(out.end(), frame_bytes.begin(), frame_bytes.end());
      frame_bytes.swap(out);
      return true;
    }

    if (need_sps) {
      // PPS is already present (or not yet cached); prepend SPS before it.
      std::vector<uint8_t> out;
      out.reserve(sps_.size() + frame_bytes.size());
      out.insert(out.end(), sps_.begin(), sps_.end());
      out.insert(out.end(), frame_bytes.begin(), frame_bytes.end());
      frame_bytes.swap(out);
      return true;
    }

    // SPS is already present in frame_bytes, PPS is missing: insert PPS right
    // after the SPS NALU so decoders always see SPS -> PPS -> IDR.
    const size_t insert_pos =
        summary.sps_end_offset <= frame_bytes.size() ? summary.sps_end_offset : 0;
    std::vector<uint8_t> out;
    out.reserve(pps_.size() + frame_bytes.size());
    out.insert(out.end(), frame_bytes.begin(), frame_bytes.begin() + insert_pos);
    out.insert(out.end(), pps_.begin(), pps_.end());
    out.insert(out.end(), frame_bytes.begin() + insert_pos, frame_bytes.end());
    frame_bytes.swap(out);
    return true;
  }

 private:
  static void StoreNormalizedNalu(std::span<const uint8_t> payload,
                                  std::vector<uint8_t>* out) {
    out->clear();
    out->reserve(4 + payload.size());
    out->push_back(0x00);
    out->push_back(0x00);
    out->push_back(0x00);
    out->push_back(0x01);
    out->insert(out->end(), payload.begin(), payload.end());
  }

  std::vector<uint8_t> sps_;
  std::vector<uint8_t> pps_;
};

}  // namespace mft_detail
}  // namespace webrtc

#endif  // WEBRTC_SYS_MFT_ANNEXB_HELPER_H_
