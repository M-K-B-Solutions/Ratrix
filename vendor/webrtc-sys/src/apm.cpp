/*
 * Copyright 2025 LiveKit, Inc.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#include "livekit/apm.h"

#include "api/audio/builtin_audio_processing_builder.h"
#include "api/environment/environment_factory.h"

#include <iostream>
#include <memory>

namespace livekit_ffi {

namespace {

// RATRIX PATCH (v0.4.11): validate APM handle, pointers, stream geometry, and
// caller buffer lengths before forwarding to WebRTC AudioProcessing.
int ValidateApmStreamArgs(
    const webrtc::scoped_refptr<webrtc::AudioProcessing>& apm,
    const int16_t* src,
    size_t src_len,
    int16_t* dst,
    size_t dst_len,
    int sample_rate,
    int num_channels,
    webrtc::StreamConfig* stream_cfg) {
  if (!apm) {
    return webrtc::AudioProcessing::kCreationFailedError;
  }
  if (!src || !dst) {
    return webrtc::AudioProcessing::kNullPointerError;
  }
  if (sample_rate < 8000 || sample_rate > 384000) {
    return webrtc::AudioProcessing::kBadSampleRateError;
  }
  if (num_channels < 1 || num_channels > 8) {
    return webrtc::AudioProcessing::kBadNumberChannelsError;
  }
  const webrtc::StreamConfig cfg(sample_rate,
                                 static_cast<size_t>(num_channels));
  const size_t required = cfg.num_samples();
  if (required == 0 || src_len < required || dst_len < required) {
    return webrtc::AudioProcessing::kBadDataLengthError;
  }
  if (stream_cfg) {
    *stream_cfg = cfg;
  }
  return webrtc::AudioProcessing::kNoError;
}

}  // namespace

AudioProcessingModule::AudioProcessingModule(
    const AudioProcessingConfig& config) {
  apm_ = webrtc::BuiltinAudioProcessingBuilder()
             .Build(webrtc::CreateEnvironment());

  if (apm_) {
    apm_->ApplyConfig(config.ToWebrtcConfig());
    apm_->Initialize();
  }
}

int AudioProcessingModule::process_stream(const int16_t* src,
                                          size_t src_len,
                                          int16_t* dst,
                                          size_t dst_len,
                                          int sample_rate,
                                          int num_channels) {
  webrtc::StreamConfig stream_cfg;
  const int err = ValidateApmStreamArgs(
      apm_, src, src_len, dst, dst_len, sample_rate, num_channels, &stream_cfg);
  if (err != webrtc::AudioProcessing::kNoError) {
    return err;
  }
  return apm_->ProcessStream(src, stream_cfg, stream_cfg, dst);
}

int AudioProcessingModule::process_reverse_stream(const int16_t* src,
                                                  size_t src_len,
                                                  int16_t* dst,
                                                  size_t dst_len,
                                                  int sample_rate,
                                                  int num_channels) {
  webrtc::StreamConfig stream_cfg;
  const int err = ValidateApmStreamArgs(
      apm_, src, src_len, dst, dst_len, sample_rate, num_channels, &stream_cfg);
  if (err != webrtc::AudioProcessing::kNoError) {
    return err;
  }
  return apm_->ProcessReverseStream(src, stream_cfg, stream_cfg, dst);
}

int AudioProcessingModule::set_stream_delay_ms(int delay_ms) {
  if (!apm_) {
    return webrtc::AudioProcessing::kCreationFailedError;
  }
  return apm_->set_stream_delay_ms(delay_ms);
}

std::unique_ptr<AudioProcessingModule> create_apm(
    bool echo_canceller_enabled,
    bool gain_controller_enabled,
    bool high_pass_filter_enabled,
    bool noise_suppression_enabled) {
  AudioProcessingConfig config;
  config.echo_canceller_enabled = echo_canceller_enabled;
  config.gain_controller_enabled = gain_controller_enabled;
  config.high_pass_filter_enabled = high_pass_filter_enabled;
  config.noise_suppression_enabled = noise_suppression_enabled;
  return std::make_unique<AudioProcessingModule>(config);
}

}  // namespace livekit_ffi
