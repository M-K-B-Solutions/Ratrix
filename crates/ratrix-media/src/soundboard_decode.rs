#![forbid(unsafe_code)]

//! Pure-Rust, strictly permissive (`MIT OR Apache-2.0` / `Apache-2.0` / `BSD-3-Clause`)
//! off-thread audio decoder for MSC4577 soundboard clips.
//!
//! Normalizes OGG/Opus, OGG/Vorbis, WAV, FLAC, and MP3 into canonical `48 kHz` interleaved
//! stereo `f32` PCM with strict compressed-byte, decoded-duration, and packet/frame bounds
//! against decompression bombs and corrupt-stream CPU spins.

use std::{io::Cursor, sync::Arc};

use ogg::PacketReader;
use opus_decoder::{OpusDecoder, OpusMultistreamDecoder};
use thiserror::Error;

use crate::audio::{
    downmix_to_stereo, pcm_i16_to_f32, AudioChannels, LinearResampler,
    CANONICAL_AUDIO_SAMPLE_RATE_HZ,
};

/// Maximum compressed soundboard asset bytes accepted for decoding (`2 MiB`).
pub const MAX_SOUNDBOARD_COMPRESSED_BYTES: usize = 2 * 1024 * 1024;

/// Maximum decoded soundboard clip duration (`15 s`).
pub const MAX_SOUNDBOARD_DURATION_SECS: usize = 15;

/// Maximum decoded frames per channel at `48 kHz` (`720_000` frames = `1_440_000` stereo samples).
pub const MAX_SOUNDBOARD_OUTPUT_FRAMES_48K: usize =
    CANONICAL_AUDIO_SAMPLE_RATE_HZ as usize * MAX_SOUNDBOARD_DURATION_SECS;

/// Hard packet cap for OGG (Opus/Vorbis) streams so corrupt/looping pages cannot spin CPU.
pub const MAX_OGG_PACKETS: usize = 4_096;

/// Hard frame cap for MP3 streams so malformed streams cannot spin CPU.
pub const MAX_MP3_FRAMES: usize = 4_096;

/// Hard block cap for FLAC streams.
pub const MAX_FLAC_BLOCKS: usize = 8_192;

/// Maximum compressed chat audio attachment bytes accepted for decoding (`32 MiB`).
pub const MAX_CHAT_AUDIO_COMPRESSED_BYTES: usize = 32 * 1024 * 1024;

/// Maximum decoded chat audio attachment duration (`15 minutes`).
pub const MAX_CHAT_AUDIO_DURATION_SECS: usize = 15 * 60;

/// Maximum decoded chat audio frames per channel at `48 kHz`.
pub const MAX_CHAT_AUDIO_OUTPUT_FRAMES_48K: usize =
    CANONICAL_AUDIO_SAMPLE_RATE_HZ as usize * MAX_CHAT_AUDIO_DURATION_SECS;

/// Hard packet cap for chat OGG (Opus/Vorbis) attachments.
pub const MAX_CHAT_AUDIO_OGG_PACKETS: usize = 96_000;

/// Hard frame cap for chat MP3 attachments.
pub const MAX_CHAT_AUDIO_MP3_FRAMES: usize = 65_536;

/// Hard block cap for chat FLAC attachments.
pub const MAX_CHAT_AUDIO_FLAC_BLOCKS: usize = 131_072;

#[derive(Clone, Copy)]
struct DecodeLimits {
    max_compressed_bytes: usize,
    max_output_frames_48k: usize,
    max_ogg_packets: usize,
    max_mp3_frames: usize,
    max_flac_blocks: usize,
}

const SOUNDBOARD_LIMITS: DecodeLimits = DecodeLimits {
    max_compressed_bytes: MAX_SOUNDBOARD_COMPRESSED_BYTES,
    max_output_frames_48k: MAX_SOUNDBOARD_OUTPUT_FRAMES_48K,
    max_ogg_packets: MAX_OGG_PACKETS,
    max_mp3_frames: MAX_MP3_FRAMES,
    max_flac_blocks: MAX_FLAC_BLOCKS,
};

const CHAT_AUDIO_LIMITS: DecodeLimits = DecodeLimits {
    max_compressed_bytes: MAX_CHAT_AUDIO_COMPRESSED_BYTES,
    max_output_frames_48k: MAX_CHAT_AUDIO_OUTPUT_FRAMES_48K,
    max_ogg_packets: MAX_CHAT_AUDIO_OGG_PACKETS,
    max_mp3_frames: MAX_CHAT_AUDIO_MP3_FRAMES,
    max_flac_blocks: MAX_CHAT_AUDIO_FLAC_BLOCKS,
};

/// Minimum supported source sample rate (`8 kHz`).
pub const MIN_DECODE_SAMPLE_RATE_HZ: u32 = 8_000;

/// Maximum supported source sample rate (`192 kHz`).
pub const MAX_DECODE_SAMPLE_RATE_HZ: u32 = 192_000;

/// Maximum supported source channel count (`8` / 7.1 surround).
pub const MAX_DECODE_CHANNELS: usize = 8;

/// Decoded soundboard clip ready for zero-allocation lock-free playback at `48 kHz` stereo.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedSoundClip {
    /// Interleaved stereo `f32` PCM at `48_000 Hz`.
    pub samples_48k_stereo: Arc<[f32]>,
    pub duration_ms: u64,
}

impl DecodedSoundClip {
    #[inline]
    pub fn frame_count(&self) -> usize {
        self.samples_48k_stereo.len() / 2
    }
}

/// Errors produced when validating or decoding soundboard audio blobs.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SoundboardDecodeError {
    #[error("soundboard audio payload is empty")]
    EmptyInput,
    #[error("soundboard audio payload exceeds {MAX_SOUNDBOARD_COMPRESSED_BYTES} byte cap")]
    InputTooLarge,
    #[error("soundboard audio exceeds {MAX_SOUNDBOARD_DURATION_SECS}s maximum duration")]
    DurationExceeded,
    #[error("soundboard audio exceeded maximum packet/frame limit")]
    PacketLimitExceeded,
    #[error("unsupported soundboard audio format")]
    UnsupportedFormat,
    #[error("unsupported audio sample rate {0} Hz (expected 8000..=192000 Hz)")]
    UnsupportedSampleRate(u32),
    #[error("unsupported channel count {0} (expected 1..=8)")]
    UnsupportedChannels(usize),
    #[error("corrupt or unreadable audio stream: {0}")]
    CorruptStream(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioContainerFormat {
    Wav,
    Flac,
    OggOpus,
    OggVorbis,
    Mp3,
}

/// Parsed RFC 7845 `OpusHead` header fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedOpusHead {
    pub channels: usize,
    pub pre_skip: usize,
    pub input_sample_rate: u32,
    pub output_gain_q78: i16,
    pub mapping_family: u8,
    pub nb_streams: usize,
    pub nb_coupled: usize,
    pub channel_mapping: Vec<u8>,
}

impl ParsedOpusHead {
    /// Converts RFC 7845 Q7.8 `output_gain` (in dB) to a linear multiplier.
    #[inline]
    pub fn output_gain_linear(&self) -> f32 {
        if self.output_gain_q78 == 0 {
            1.0
        } else {
            10.0_f64
                .powf(f64::from(self.output_gain_q78) / (256.0 * 20.0))
                .clamp(0.0, 16.0) as f32
        }
    }
}

/// Parses an RFC 7845 `OpusHead` identification packet.
pub fn parse_opus_head(packet: &[u8]) -> Result<ParsedOpusHead, SoundboardDecodeError> {
    if packet.len() < 19 || &packet[0..8] != b"OpusHead" {
        return Err(SoundboardDecodeError::CorruptStream(
            "invalid OpusHead magic or length".to_owned(),
        ));
    }
    let version = packet[8];
    if (version & 0xF0) != 0 {
        return Err(SoundboardDecodeError::UnsupportedFormat);
    }
    let channels = usize::from(packet[9]);
    if channels == 0 || channels > MAX_DECODE_CHANNELS {
        return Err(SoundboardDecodeError::UnsupportedChannels(channels));
    }
    let pre_skip = usize::from(u16::from_le_bytes([packet[10], packet[11]]));
    let input_sample_rate = u32::from_le_bytes([packet[12], packet[13], packet[14], packet[15]]);
    let output_gain_q78 = i16::from_le_bytes([packet[16], packet[17]]);
    let mapping_family = packet[18];

    let (nb_streams, nb_coupled, channel_mapping) = match mapping_family {
        0 => {
            if channels > 2 {
                return Err(SoundboardDecodeError::UnsupportedChannels(channels));
            }
            (1, usize::from(channels == 2), Vec::new())
        }
        1 | 255 => {
            if packet.len() < 21 + channels {
                return Err(SoundboardDecodeError::CorruptStream(
                    "truncated OpusHead multistream mapping table".to_owned(),
                ));
            }
            let nb_streams = usize::from(packet[19]);
            let nb_coupled = usize::from(packet[20]);
            if nb_streams == 0 || nb_coupled > nb_streams {
                return Err(SoundboardDecodeError::CorruptStream(
                    "invalid OpusHead stream counts".to_owned(),
                ));
            }
            (nb_streams, nb_coupled, packet[21..21 + channels].to_vec())
        }
        _ => return Err(SoundboardDecodeError::UnsupportedFormat),
    };

    Ok(ParsedOpusHead {
        channels,
        pre_skip,
        input_sample_rate,
        output_gain_q78,
        mapping_family,
        nb_streams,
        nb_coupled,
        channel_mapping,
    })
}

/// Decodes a soundboard audio file into canonical `48 kHz` interleaved stereo `f32` PCM.
///
/// Must ONLY be called off the real-time audio callback thread and off the GPUI foreground thread.
pub fn decode_soundboard_audio(
    bytes: &[u8],
    mime_hint: Option<&str>,
) -> Result<DecodedSoundClip, SoundboardDecodeError> {
    decode_with_limits(bytes, mime_hint, SOUNDBOARD_LIMITS)
}

/// Decodes a chat audio / voice-note attachment into canonical `48 kHz` interleaved stereo `f32` PCM.
///
/// Enforces chat-appropriate safety caps (`32 MiB` compressed input, `15 minutes` decoded duration)
/// and must ONLY be called off the real-time audio callback thread and off the GPUI foreground thread.
pub fn decode_chat_audio_attachment(
    bytes: &[u8],
    mime_hint: Option<&str>,
) -> Result<DecodedSoundClip, SoundboardDecodeError> {
    decode_with_limits(bytes, mime_hint, CHAT_AUDIO_LIMITS)
}

fn decode_with_limits(
    bytes: &[u8],
    mime_hint: Option<&str>,
    limits: DecodeLimits,
) -> Result<DecodedSoundClip, SoundboardDecodeError> {
    if bytes.is_empty() {
        return Err(SoundboardDecodeError::EmptyInput);
    }
    if bytes.len() > limits.max_compressed_bytes {
        return Err(SoundboardDecodeError::InputTooLarge);
    }

    let format = detect_format(bytes, mime_hint)?;
    let mut stereo_48k = match format {
        AudioContainerFormat::Wav => decode_wav(bytes, limits)?,
        AudioContainerFormat::Flac => decode_flac(bytes, limits)?,
        AudioContainerFormat::OggOpus => decode_ogg_opus(bytes, limits)?,
        AudioContainerFormat::OggVorbis => decode_ogg_vorbis(bytes, limits)?,
        AudioContainerFormat::Mp3 => decode_mp3(bytes, limits)?,
    };

    if stereo_48k.is_empty() {
        return Err(SoundboardDecodeError::CorruptStream(
            "stream produced zero audio frames".to_owned(),
        ));
    }
    if !stereo_48k.len().is_multiple_of(2) {
        stereo_48k.pop();
    }

    let frames = stereo_48k.len() / 2;
    if frames > limits.max_output_frames_48k {
        return Err(SoundboardDecodeError::DurationExceeded);
    }

    for sample in &mut stereo_48k {
        if !sample.is_finite() {
            *sample = 0.0;
        }
    }

    let duration_ms = ((frames as u64) * 1_000) / u64::from(CANONICAL_AUDIO_SAMPLE_RATE_HZ);
    Ok(DecodedSoundClip {
        samples_48k_stereo: Arc::from(stereo_48k),
        duration_ms,
    })
}

fn detect_format(
    bytes: &[u8],
    mime_hint: Option<&str>,
) -> Result<AudioContainerFormat, SoundboardDecodeError> {
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return Ok(AudioContainerFormat::Wav);
    }
    if bytes.starts_with(b"fLaC") {
        return Ok(AudioContainerFormat::Flac);
    }
    if bytes.starts_with(b"OggS") {
        let mut reader = PacketReader::new(Cursor::new(bytes));
        let first = reader
            .read_packet()
            .map_err(|e| SoundboardDecodeError::CorruptStream(e.to_string()))?
            .ok_or_else(|| {
                SoundboardDecodeError::CorruptStream("empty OGG container".to_owned())
            })?;
        if first.data.starts_with(b"OpusHead") {
            return Ok(AudioContainerFormat::OggOpus);
        }
        if first.data.starts_with(b"\x01vorbis") {
            return Ok(AudioContainerFormat::OggVorbis);
        }
        return Err(SoundboardDecodeError::UnsupportedFormat);
    }
    if nanomp3::detect(bytes) || bytes.starts_with(b"ID3") {
        return Ok(AudioContainerFormat::Mp3);
    }

    if let Some(hint) = mime_hint {
        let base = hint.split(';').next().unwrap_or("").trim();
        if base.eq_ignore_ascii_case("audio/wav")
            || base.eq_ignore_ascii_case("audio/x-wav")
            || base.eq_ignore_ascii_case("audio/wave")
        {
            return Ok(AudioContainerFormat::Wav);
        }
        if base.eq_ignore_ascii_case("audio/flac") || base.eq_ignore_ascii_case("audio/x-flac") {
            return Ok(AudioContainerFormat::Flac);
        }
        if base.eq_ignore_ascii_case("audio/mpeg") || base.eq_ignore_ascii_case("audio/mp3") {
            return Ok(AudioContainerFormat::Mp3);
        }
    }

    Err(SoundboardDecodeError::UnsupportedFormat)
}

fn validate_stream_params(channels: usize, sample_rate: u32) -> Result<(), SoundboardDecodeError> {
    if channels == 0 || channels > MAX_DECODE_CHANNELS {
        return Err(SoundboardDecodeError::UnsupportedChannels(channels));
    }
    if !(MIN_DECODE_SAMPLE_RATE_HZ..=MAX_DECODE_SAMPLE_RATE_HZ).contains(&sample_rate) {
        return Err(SoundboardDecodeError::UnsupportedSampleRate(sample_rate));
    }
    Ok(())
}

fn push_converted_chunk(
    chunk: &[f32],
    src_channels: usize,
    resampler: &mut LinearResampler,
    out_stereo_48k: &mut Vec<f32>,
    max_output_frames_48k: usize,
) -> Result<(), SoundboardDecodeError> {
    if chunk.is_empty() {
        return Ok(());
    }
    let stereo = downmix_to_stereo(chunk, src_channels)
        .map_err(|e| SoundboardDecodeError::CorruptStream(e.to_string()))?;
    let resampled = resampler
        .process(&stereo)
        .map_err(|e| SoundboardDecodeError::CorruptStream(e.to_string()))?;
    let projected_frames = (out_stereo_48k.len() + resampled.len()) / 2;
    if projected_frames > max_output_frames_48k {
        return Err(SoundboardDecodeError::DurationExceeded);
    }
    out_stereo_48k.extend_from_slice(&resampled);
    Ok(())
}

fn decode_wav(bytes: &[u8], limits: DecodeLimits) -> Result<Vec<f32>, SoundboardDecodeError> {
    let mut reader = hound::WavReader::new(Cursor::new(bytes))
        .map_err(|e| SoundboardDecodeError::CorruptStream(e.to_string()))?;
    let spec = reader.spec();
    let channels = usize::from(spec.channels);
    validate_stream_params(channels, spec.sample_rate)?;

    let estimated_frames = usize::try_from(reader.duration()).unwrap_or(usize::MAX);
    if estimated_frames != usize::MAX {
        let out_est = (estimated_frames as u128 * u128::from(CANONICAL_AUDIO_SAMPLE_RATE_HZ))
            / u128::from(spec.sample_rate);
        if out_est > limits.max_output_frames_48k as u128 {
            return Err(SoundboardDecodeError::DurationExceeded);
        }
    }

    let mut resampler = LinearResampler::new(
        AudioChannels::Stereo,
        spec.sample_rate,
        CANONICAL_AUDIO_SAMPLE_RATE_HZ,
    )
    .map_err(|e| SoundboardDecodeError::CorruptStream(e.to_string()))?;
    let mut out_stereo_48k = Vec::new();
    let chunk_cap = 1024 * channels;
    let mut chunk = Vec::with_capacity(chunk_cap);

    match spec.sample_format {
        hound::SampleFormat::Float => {
            if spec.bits_per_sample != 32 {
                return Err(SoundboardDecodeError::UnsupportedFormat);
            }
            for s in reader.samples::<f32>() {
                let sample = s.map_err(|e| SoundboardDecodeError::CorruptStream(e.to_string()))?;
                chunk.push(if sample.is_finite() { sample } else { 0.0 });
                if chunk.len() >= chunk_cap {
                    push_converted_chunk(
                        &chunk,
                        channels,
                        &mut resampler,
                        &mut out_stereo_48k,
                        limits.max_output_frames_48k,
                    )?;
                    chunk.clear();
                }
            }
        }
        hound::SampleFormat::Int => {
            if spec.bits_per_sample == 0 || spec.bits_per_sample > 32 {
                return Err(SoundboardDecodeError::UnsupportedFormat);
            }
            let scale = 1.0_f64 / ((1_u64 << (spec.bits_per_sample - 1)) as f64);
            for s in reader.samples::<i32>() {
                let sample = s.map_err(|e| SoundboardDecodeError::CorruptStream(e.to_string()))?;
                chunk.push((f64::from(sample) * scale) as f32);
                if chunk.len() >= chunk_cap {
                    push_converted_chunk(
                        &chunk,
                        channels,
                        &mut resampler,
                        &mut out_stereo_48k,
                        limits.max_output_frames_48k,
                    )?;
                    chunk.clear();
                }
            }
        }
    }

    if !chunk.is_empty() {
        let aligned = (chunk.len() / channels) * channels;
        push_converted_chunk(
            &chunk[..aligned],
            channels,
            &mut resampler,
            &mut out_stereo_48k,
            limits.max_output_frames_48k,
        )?;
    }
    Ok(out_stereo_48k)
}

fn decode_flac(bytes: &[u8], limits: DecodeLimits) -> Result<Vec<f32>, SoundboardDecodeError> {
    let mut reader = claxon::FlacReader::new(Cursor::new(bytes))
        .map_err(|e| SoundboardDecodeError::CorruptStream(e.to_string()))?;
    let info = reader.streaminfo();
    let channels = usize::try_from(info.channels)
        .map_err(|_| SoundboardDecodeError::UnsupportedChannels(usize::MAX))?;
    validate_stream_params(channels, info.sample_rate)?;
    if info.bits_per_sample == 0 || info.bits_per_sample > 32 {
        return Err(SoundboardDecodeError::UnsupportedFormat);
    }
    if let Some(total_frames) = info.samples {
        let out_est = (u128::from(total_frames) * u128::from(CANONICAL_AUDIO_SAMPLE_RATE_HZ))
            / u128::from(info.sample_rate);
        if out_est > limits.max_output_frames_48k as u128 {
            return Err(SoundboardDecodeError::DurationExceeded);
        }
    }

    let scale = 1.0_f64 / ((1_u64 << (info.bits_per_sample - 1)) as f64);
    let mut resampler = LinearResampler::new(
        AudioChannels::Stereo,
        info.sample_rate,
        CANONICAL_AUDIO_SAMPLE_RATE_HZ,
    )
    .map_err(|e| SoundboardDecodeError::CorruptStream(e.to_string()))?;

    let mut out_stereo_48k = Vec::new();
    let mut block_buf = Vec::new();
    let mut interleaved = Vec::new();
    let mut blocks = reader.blocks();
    let mut block_count = 0usize;

    loop {
        if block_count >= limits.max_flac_blocks {
            return Err(SoundboardDecodeError::PacketLimitExceeded);
        }
        match blocks.read_next_or_eof(block_buf) {
            Ok(Some(block)) => {
                block_count += 1;
                let n_frames = usize::try_from(block.len()).unwrap_or(0);
                interleaved.clear();
                interleaved.reserve(n_frames * channels);
                for f in 0..n_frames {
                    for ch in 0..channels {
                        let s = block.sample(ch as u32, f as u32);
                        interleaved.push((f64::from(s) * scale) as f32);
                    }
                }
                push_converted_chunk(
                    &interleaved,
                    channels,
                    &mut resampler,
                    &mut out_stereo_48k,
                    limits.max_output_frames_48k,
                )?;
                block_buf = block.into_buffer();
            }
            Ok(None) => break,
            Err(e) => return Err(SoundboardDecodeError::CorruptStream(e.to_string())),
        }
    }

    Ok(out_stereo_48k)
}

enum OpusStreamKind {
    Single(Box<OpusDecoder>),
    Multistream(OpusMultistreamDecoder),
}

impl OpusStreamKind {
    fn decode_float(
        &mut self,
        packet: &[u8],
        pcm: &mut [f32],
    ) -> Result<usize, SoundboardDecodeError> {
        match self {
            Self::Single(dec) => dec
                .decode_float(packet, pcm, false)
                .map_err(|e| SoundboardDecodeError::CorruptStream(format!("{e:?}"))),
            Self::Multistream(dec) => dec
                .decode_float(packet, pcm, false)
                .map_err(|e| SoundboardDecodeError::CorruptStream(format!("{e:?}"))),
        }
    }
}

fn decode_ogg_opus(bytes: &[u8], limits: DecodeLimits) -> Result<Vec<f32>, SoundboardDecodeError> {
    let mut reader = PacketReader::new(Cursor::new(bytes));
    let mut packets_read = 0usize;

    let head_pkt = loop {
        if packets_read >= limits.max_ogg_packets {
            return Err(SoundboardDecodeError::PacketLimitExceeded);
        }
        let Some(pck) = reader
            .read_packet()
            .map_err(|e| SoundboardDecodeError::CorruptStream(e.to_string()))?
        else {
            return Err(SoundboardDecodeError::CorruptStream(
                "missing OpusHead packet".to_owned(),
            ));
        };
        packets_read += 1;
        if !pck.data.is_empty() {
            break pck;
        }
    };

    let head = parse_opus_head(&head_pkt.data)?;
    let stream_serial = head_pkt.stream_serial();
    let gain = head.output_gain_linear();
    let mut pre_skip_remaining = head.pre_skip;

    let mut decoder = match head.mapping_family {
        0 => OpusStreamKind::Single(Box::new(
            OpusDecoder::new(CANONICAL_AUDIO_SAMPLE_RATE_HZ, head.channels)
                .map_err(|e| SoundboardDecodeError::CorruptStream(format!("{e:?}")))?,
        )),
        1 | 255 => OpusStreamKind::Multistream(
            OpusMultistreamDecoder::new(
                CANONICAL_AUDIO_SAMPLE_RATE_HZ,
                head.channels,
                head.nb_streams,
                head.nb_coupled,
                &head.channel_mapping,
            )
            .map_err(|e| SoundboardDecodeError::CorruptStream(format!("{e:?}")))?,
        ),
        _ => return Err(SoundboardDecodeError::UnsupportedFormat),
    };

    // Expect mandatory RFC 7845 OpusTags packet before audio packets.
    loop {
        if packets_read >= limits.max_ogg_packets {
            return Err(SoundboardDecodeError::PacketLimitExceeded);
        }
        let Some(pck) = reader
            .read_packet()
            .map_err(|e| SoundboardDecodeError::CorruptStream(e.to_string()))?
        else {
            return Err(SoundboardDecodeError::CorruptStream(
                "missing OpusTags packet".to_owned(),
            ));
        };
        packets_read += 1;
        if pck.stream_serial() != stream_serial {
            continue;
        }
        if !pck.data.starts_with(b"OpusTags") {
            return Err(SoundboardDecodeError::CorruptStream(
                "second Ogg/Opus packet must be OpusTags".to_owned(),
            ));
        }
        break;
    }

    let mut scratch = vec![0.0_f32; OpusDecoder::MAX_FRAME_SIZE_48K * head.channels];
    let mut out_stereo_48k = Vec::new();

    loop {
        if packets_read >= limits.max_ogg_packets {
            return Err(SoundboardDecodeError::PacketLimitExceeded);
        }
        let Some(pck) = reader
            .read_packet()
            .map_err(|e| SoundboardDecodeError::CorruptStream(e.to_string()))?
        else {
            break;
        };
        packets_read += 1;
        if pck.stream_serial() != stream_serial || pck.data.is_empty() {
            continue;
        }

        let frames_decoded = decoder.decode_float(&pck.data, &mut scratch)?;
        let skip = frames_decoded.min(pre_skip_remaining);
        pre_skip_remaining -= skip;
        if skip >= frames_decoded {
            continue;
        }

        let valid_slice = &mut scratch[skip * head.channels..frames_decoded * head.channels];
        if head.output_gain_q78 != 0 {
            for sample in valid_slice.iter_mut() {
                *sample *= gain;
            }
        }

        let stereo = downmix_to_stereo(valid_slice, head.channels)
            .map_err(|e| SoundboardDecodeError::CorruptStream(e.to_string()))?;
        let projected_frames = (out_stereo_48k.len() + stereo.len()) / 2;
        if projected_frames > limits.max_output_frames_48k {
            return Err(SoundboardDecodeError::DurationExceeded);
        }
        out_stereo_48k.extend_from_slice(&stereo);
    }

    Ok(out_stereo_48k)
}

fn decode_ogg_vorbis(
    bytes: &[u8],
    limits: DecodeLimits,
) -> Result<Vec<f32>, SoundboardDecodeError> {
    let mut reader = lewton::inside_ogg::OggStreamReader::new(Cursor::new(bytes))
        .map_err(|e| SoundboardDecodeError::CorruptStream(e.to_string()))?;
    let channels = usize::from(reader.ident_hdr.audio_channels);
    let sample_rate = reader.ident_hdr.audio_sample_rate;
    validate_stream_params(channels, sample_rate)?;

    let mut resampler = LinearResampler::new(
        AudioChannels::Stereo,
        sample_rate,
        CANONICAL_AUDIO_SAMPLE_RATE_HZ,
    )
    .map_err(|e| SoundboardDecodeError::CorruptStream(e.to_string()))?;
    let mut out_stereo_48k = Vec::new();
    let mut packets_read = 0usize;

    loop {
        if packets_read >= limits.max_ogg_packets {
            return Err(SoundboardDecodeError::PacketLimitExceeded);
        }
        match reader.read_dec_packet_itl() {
            Ok(Some(pcm_i16)) => {
                packets_read += 1;
                if pcm_i16.is_empty() {
                    continue;
                }
                let f32_samples = pcm_i16_to_f32(&pcm_i16);
                push_converted_chunk(
                    &f32_samples,
                    channels,
                    &mut resampler,
                    &mut out_stereo_48k,
                    limits.max_output_frames_48k,
                )?;
            }
            Ok(None) => break,
            Err(e) => return Err(SoundboardDecodeError::CorruptStream(e.to_string())),
        }
    }

    Ok(out_stereo_48k)
}

fn decode_mp3(bytes: &[u8], limits: DecodeLimits) -> Result<Vec<f32>, SoundboardDecodeError> {
    let mut reader = nanomp3::SliceReader::<f32>::new(bytes);
    let sample_rate = reader.sample_rate();
    let Some(ch_enum) = reader.channels() else {
        return Err(SoundboardDecodeError::CorruptStream(
            "MP3 contains no valid audio frames".to_owned(),
        ));
    };
    let channels = match ch_enum {
        nanomp3::Channels::Mono => 1,
        nanomp3::Channels::Stereo => 2,
    };
    validate_stream_params(channels, sample_rate)?;

    let mut resampler = LinearResampler::new(
        AudioChannels::Stereo,
        sample_rate,
        CANONICAL_AUDIO_SAMPLE_RATE_HZ,
    )
    .map_err(|e| SoundboardDecodeError::CorruptStream(e.to_string()))?;

    let mut out_stereo_48k = Vec::new();
    let mut frame_count = 0usize;

    loop {
        if frame_count >= limits.max_mp3_frames {
            return Err(SoundboardDecodeError::PacketLimitExceeded);
        }
        match reader.read_frame() {
            Ok(Some(samples)) => {
                frame_count += 1;
                push_converted_chunk(
                    samples,
                    channels,
                    &mut resampler,
                    &mut out_stereo_48k,
                    limits.max_output_frames_48k,
                )?;
            }
            Ok(None) => break,
            Err(e) => return Err(SoundboardDecodeError::CorruptStream(e.to_string())),
        }
    }

    Ok(out_stereo_48k)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_wav_i16(channels: u16, sample_rate: u32, samples: &[i16]) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let spec = hound::WavSpec {
                channels,
                sample_rate,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut w = hound::WavWriter::new(&mut cursor, spec).expect("wav writer");
            for &s in samples {
                w.write_sample(s).expect("write sample");
            }
            w.finalize().expect("finalize wav");
        }
        cursor.into_inner()
    }

    fn build_ogg_container(packets: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut pw = ogg::PacketWriter::new(&mut out);
            for (idx, pkt) in packets.iter().enumerate() {
                let inf = if idx == 0 {
                    ogg::PacketWriteEndInfo::EndPage
                } else if idx + 1 == packets.len() {
                    ogg::PacketWriteEndInfo::EndStream
                } else {
                    ogg::PacketWriteEndInfo::NormalPacket
                };
                pw.write_packet(pkt.to_vec().into(), 1, inf, idx as u64 * 960)
                    .expect("write ogg packet");
            }
        }
        out
    }

    #[test]
    fn decodes_wav_and_resamples_to_48khz_stereo() {
        let mono_44k: Vec<i16> = (0..4410)
            .map(|i| {
                (((i as f32 / 44100.0) * 440.0 * std::f32::consts::TAU).sin() * 16000.0) as i16
            })
            .collect();
        let wav = build_wav_i16(1, 44_100, &mono_44k);

        let clip = decode_soundboard_audio(&wav, Some("audio/wav")).expect("decode wav");
        assert_eq!(clip.samples_48k_stereo.len() % 2, 0);
        assert!(clip.frame_count() >= 4750 && clip.frame_count() <= 4850);
        assert!(clip.duration_ms >= 95 && clip.duration_ms <= 105);
        // Mono duplicated to L/R identically.
        assert!((clip.samples_48k_stereo[10] - clip.samples_48k_stereo[11]).abs() < 1e-6);
    }

    #[test]
    fn rejects_compressed_size_and_duration_bombs() {
        let too_big = vec![0u8; MAX_SOUNDBOARD_COMPRESSED_BYTES + 1];
        assert_eq!(
            decode_soundboard_audio(&too_big, Some("audio/wav")),
            Err(SoundboardDecodeError::InputTooLarge)
        );

        // 16 seconds of 8 kHz mono i16 WAV (~256 KiB compressed, > 15s cap).
        let samples = vec![1000i16; 8_000 * 16];
        let long_wav = build_wav_i16(1, 8_000, &samples);
        assert!(long_wav.len() < MAX_SOUNDBOARD_COMPRESSED_BYTES);
        assert_eq!(
            decode_soundboard_audio(&long_wav, Some("audio/wav")),
            Err(SoundboardDecodeError::DurationExceeded)
        );
    }

    #[test]
    fn parses_opus_head_pre_skip_and_output_gain_and_caps_ogg_packets() {
        // RFC 7845 OpusHead: 2ch, pre_skip=312, rate=48000, gain=-6.0 dB (-1536 in Q7.8), family=0
        let mut head = Vec::new();
        head.extend_from_slice(b"OpusHead");
        head.push(1); // version
        head.push(2); // channels
        head.extend_from_slice(&312u16.to_le_bytes());
        head.extend_from_slice(&48_000u32.to_le_bytes());
        head.extend_from_slice(&(-1536i16).to_le_bytes()); // -6.0 dB
        head.push(0); // mapping family 0

        let parsed = parse_opus_head(&head).expect("valid OpusHead");
        assert_eq!(parsed.channels, 2);
        assert_eq!(parsed.pre_skip, 312);
        assert_eq!(parsed.output_gain_q78, -1536);
        assert!((parsed.output_gain_linear() - 0.501_187_2).abs() < 0.001);

        // Valid Ogg/Opus silence frame (TOC 0xF8 = 20ms CELT stereo FB, empty/DTX-like or 3-byte frame)
        // Use a valid CELT stereo 20ms silence packet: TOC byte 0xFC + 2 zero bytes.
        let mut tags = Vec::new();
        tags.extend_from_slice(b"OpusTags");
        tags.extend_from_slice(&6u32.to_le_bytes());
        tags.extend_from_slice(b"ratrix");
        tags.extend_from_slice(&0u32.to_le_bytes());

        // 20ms @ 48kHz = 960 frames; with pre_skip=312 we should get 960 - 312 = 648 frames!
        let opus_pkt = [0xFCu8, 0x00, 0x00];
        let ogg_opus = build_ogg_container(&[&head, &tags, &opus_pkt]);
        let decoded =
            decode_soundboard_audio(&ogg_opus, Some("audio/ogg")).expect("decode ogg opus");
        assert_eq!(decoded.frame_count(), 960 - 312);

        // Exceeding MAX_OGG_PACKETS via empty/stale OGG packets triggers PacketLimitExceeded without spinning.
        let mut spam_ogg = Vec::new();
        {
            let mut pw = ogg::PacketWriter::new(&mut spam_ogg);
            pw.write_packet(head.clone().into(), 1, ogg::PacketWriteEndInfo::EndPage, 0)
                .unwrap();
            pw.write_packet(tags.clone().into(), 1, ogg::PacketWriteEndInfo::EndPage, 0)
                .unwrap();
            for idx in 0..=MAX_OGG_PACKETS {
                let inf = if idx == MAX_OGG_PACKETS {
                    ogg::PacketWriteEndInfo::EndStream
                } else {
                    ogg::PacketWriteEndInfo::NormalPacket
                };
                pw.write_packet(Vec::new().into(), 1, inf, idx as u64)
                    .unwrap();
            }
        }
        assert_eq!(
            decode_soundboard_audio(&spam_ogg, Some("audio/ogg")),
            Err(SoundboardDecodeError::PacketLimitExceeded)
        );
    }

    #[test]
    fn rejects_empty_and_corrupt_streams_cleanly() {
        assert_eq!(
            decode_soundboard_audio(&[], None),
            Err(SoundboardDecodeError::EmptyInput)
        );
        assert!(decode_soundboard_audio(b"not an audio file", None).is_err());
        assert!(decode_soundboard_audio(b"OggS\x00\x02garbage", Some("audio/ogg")).is_err());
    }

    #[test]
    fn decode_chat_audio_attachment_accepts_longer_voice_note_and_rejects_bombs() {
        // 16 seconds of 8 kHz mono i16 WAV: rejected by soundboard (15s cap), accepted by chat audio (15m cap).
        let samples = vec![1000i16; 8_000 * 16];
        let long_wav = build_wav_i16(1, 8_000, &samples);
        assert_eq!(
            decode_soundboard_audio(&long_wav, Some("audio/wav")),
            Err(SoundboardDecodeError::DurationExceeded)
        );
        let chat_clip =
            decode_chat_audio_attachment(&long_wav, Some("audio/wav")).expect("decode 16s wav");
        assert!(chat_clip.duration_ms >= 15_900 && chat_clip.duration_ms <= 16_100);

        assert_eq!(
            decode_chat_audio_attachment(&[], None),
            Err(SoundboardDecodeError::EmptyInput)
        );

        // WAV header claiming > 15 minutes at 48 kHz must fail immediately with DurationExceeded.
        let mut fake_long_wav = build_wav_i16(1, 48_000, &[0i16; 16]);
        let over_limit_frames = (MAX_CHAT_AUDIO_OUTPUT_FRAMES_48K as u32) + 1000;
        let data_bytes = over_limit_frames.saturating_mul(2);
        let len = fake_long_wav.len();
        fake_long_wav[len - 4 - 32..len - 32].copy_from_slice(&data_bytes.to_le_bytes());
        assert_eq!(
            decode_chat_audio_attachment(&fake_long_wav, Some("audio/wav")),
            Err(SoundboardDecodeError::DurationExceeded)
        );
    }
}
