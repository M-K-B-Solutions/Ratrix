//! MSC4577 encrypted call soundboard wire protocol, hard E2EE validation,
//! per-user mute check, and per-sender token-bucket anti-spam rate limiter.
//!
//! Pure deterministic logic with zero `livekit`, `cpal`, or `tokio` coupling so all
//! security and anti-spam invariants compile under `--no-default-features` and are unit-tested.

use std::collections::{BTreeSet, HashMap};

use ratrix_core::{validate_mxc_uri, validate_shortcode};
use serde::{Deserialize, Serialize};

use crate::error::RtcValidationError;

/// Reliable LiveKit data channel topic specified by MSC4577.
pub const SOUNDBOARD_DATA_TOPIC: &str = "m.soundboard.play";

/// Maximum serialized UTF-8 JSON payload accepted on `m.soundboard.play` (`1 KiB`).
pub const MAX_SOUNDBOARD_PAYLOAD_BYTES: usize = 1024;

/// Minimum soundboard master volume (`0.0`).
pub const MIN_SOUNDBOARD_VOLUME: f32 = 0.0;

/// Maximum soundboard master volume (`1.0`).
pub const MAX_SOUNDBOARD_VOLUME: f32 = 1.0;

/// Default token-bucket burst capacity per sender (`3` rapid triggers).
pub const DEFAULT_SOUNDBOARD_BURST_TOKENS: f64 = 3.0;

/// Default token-bucket sustained refill rate (`0.5 tokens/sec` = 1 clip every 2 seconds).
pub const DEFAULT_SOUNDBOARD_REFILL_PER_SEC: f64 = 0.5;

/// Upper bound on distinct tracked senders in the rate-limiter map.
pub const MAX_TRACKED_RATE_LIMIT_SENDERS: usize = 256;

/// MSC4577 `m.soundboard.play` reliable data packet payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundboardPlayPayload {
    pub url: String,
    pub shortcode: String,
}

impl SoundboardPlayPayload {
    /// Constructs and validates an outbound/inbound `m.soundboard.play` payload.
    pub fn new(url: String, shortcode: String) -> Result<Self, RtcValidationError> {
        validate_mxc_uri(&url).map_err(RtcValidationError::InvalidSoundboardPayload)?;
        validate_shortcode(&shortcode).map_err(RtcValidationError::InvalidSoundboardPayload)?;
        Ok(Self { url, shortcode })
    }

    /// Parses raw UTF-8 JSON bytes and enforces strict `mxc://` and shortcode rules.
    pub fn parse_and_validate(bytes: &[u8]) -> Result<Self, SoundboardRejectReason> {
        if bytes.is_empty() || bytes.len() > MAX_SOUNDBOARD_PAYLOAD_BYTES {
            return Err(SoundboardRejectReason::PayloadTooLarge);
        }
        let parsed: Self =
            serde_json::from_slice(bytes).map_err(|_| SoundboardRejectReason::InvalidJson)?;
        if validate_mxc_uri(&parsed.url).is_err() {
            return Err(SoundboardRejectReason::InvalidMxcUrl);
        }
        if validate_shortcode(&parsed.shortcode).is_err() {
            return Err(SoundboardRejectReason::InvalidShortcode);
        }
        Ok(parsed)
    }

    /// Serializes the validated payload to compact UTF-8 JSON bytes.
    pub fn to_json_bytes(&self) -> Result<Vec<u8>, RtcValidationError> {
        let bytes = serde_json::to_vec(self)
            .map_err(|e| RtcValidationError::InvalidSoundboardPayload(e.to_string()))?;
        if bytes.len() > MAX_SOUNDBOARD_PAYLOAD_BYTES {
            return Err(RtcValidationError::InvalidSoundboardPayload(format!(
                "serialized payload exceeds {MAX_SOUNDBOARD_PAYLOAD_BYTES} bytes"
            )));
        }
        Ok(bytes)
    }
}

/// Deterministic rejection reasons for incoming `m.soundboard.play` packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundboardRejectReason {
    UnencryptedInEncryptedCall,
    UnreliableTransport,
    PayloadTooLarge,
    InvalidJson,
    InvalidMxcUrl,
    InvalidShortcode,
    SenderMuted,
    RateLimited,
}

impl SoundboardRejectReason {
    #[inline]
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::UnencryptedInEncryptedCall => "unencrypted_in_encrypted_call",
            Self::UnreliableTransport => "unreliable_transport",
            Self::PayloadTooLarge => "payload_too_large",
            Self::InvalidJson => "invalid_json",
            Self::InvalidMxcUrl => "invalid_mxc_url",
            Self::InvalidShortcode => "invalid_shortcode",
            Self::SenderMuted => "sender_muted",
            Self::RateLimited => "rate_limited",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct SenderBucket {
    tokens: f64,
    last_ms: u64,
}

/// Per-sender token-bucket anti-spam rate limiter for soundboard triggers.
#[derive(Debug, Clone)]
pub struct SoundboardRateLimiter {
    burst: f64,
    refill_per_sec: f64,
    buckets: HashMap<String, SenderBucket>,
}

impl Default for SoundboardRateLimiter {
    fn default() -> Self {
        Self::new(
            DEFAULT_SOUNDBOARD_BURST_TOKENS,
            DEFAULT_SOUNDBOARD_REFILL_PER_SEC,
        )
    }
}

impl SoundboardRateLimiter {
    pub fn new(burst: f64, refill_per_sec: f64) -> Self {
        Self {
            burst: burst.max(1.0),
            refill_per_sec: refill_per_sec.max(0.01),
            buckets: HashMap::new(),
        }
    }

    pub fn clear(&mut self) {
        self.buckets.clear();
    }

    /// Consumes 1 token for `sender_key` at `now_ms`, returning `false` when rate-limited.
    pub fn allow(&mut self, sender_key: &str, now_ms: u64) -> bool {
        if !self.buckets.contains_key(sender_key)
            && self.buckets.len() >= MAX_TRACKED_RATE_LIMIT_SENDERS
        {
            if let Some(oldest_key) = self
                .buckets
                .iter()
                .min_by_key(|(_, b)| b.last_ms)
                .map(|(k, _)| k.clone())
            {
                self.buckets.remove(&oldest_key);
            }
        }

        let bucket = self
            .buckets
            .entry(sender_key.to_owned())
            .or_insert(SenderBucket {
                tokens: self.burst,
                last_ms: now_ms,
            });

        let elapsed_secs = now_ms.saturating_sub(bucket.last_ms) as f64 / 1_000.0;
        bucket.tokens = (bucket.tokens + elapsed_secs * self.refill_per_sec).min(self.burst);
        bucket.last_ms = now_ms;

        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Validates and gates an incoming `m.soundboard.play` LiveKit data packet.
///
/// **HARD SECURITY RULE:** Any unencrypted packet received inside an encrypted call is
/// unconditionally rejected BEFORE parsing JSON, touching rate limits, or fetching `mxc://` URLs.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_incoming_soundboard_packet(
    call_is_encrypted: bool,
    reliable: bool,
    was_encrypted: bool,
    raw_payload: &[u8],
    sender_user_id: &str,
    sender_participant_id: Option<&str>,
    muted_users: &BTreeSet<String>,
    rate_limiter: &mut SoundboardRateLimiter,
    now_ms: u64,
) -> Result<SoundboardPlayPayload, SoundboardRejectReason> {
    if call_is_encrypted && !was_encrypted {
        return Err(SoundboardRejectReason::UnencryptedInEncryptedCall);
    }
    if !reliable {
        return Err(SoundboardRejectReason::UnreliableTransport);
    }

    let payload = SoundboardPlayPayload::parse_and_validate(raw_payload)?;

    if (!sender_user_id.is_empty() && muted_users.contains(sender_user_id))
        || sender_participant_id.is_some_and(|pid| muted_users.contains(pid))
    {
        return Err(SoundboardRejectReason::SenderMuted);
    }

    let rate_key = if !sender_user_id.is_empty() {
        sender_user_id
    } else {
        sender_participant_id.unwrap_or("__unknown__")
    };
    if !rate_limiter.allow(rate_key, now_ms) {
        return Err(SoundboardRejectReason::RateLimited);
    }

    Ok(payload)
}

/// Validates a master soundboard volume (`0.0..=1.0`, finite).
pub fn validate_soundboard_volume(volume: f32) -> Result<f32, RtcValidationError> {
    if !volume.is_finite() || !(MIN_SOUNDBOARD_VOLUME..=MAX_SOUNDBOARD_VOLUME).contains(&volume) {
        return Err(RtcValidationError::InvalidSoundboardVolume(volume));
    }
    Ok(volume)
}

/// Computes a deterministic 64-bit FNV-1a sender key for zero-allocation audio mute commands.
pub fn sender_audio_key(user_id: &str, participant_id: &str) -> u64 {
    let source = if !user_id.is_empty() {
        user_id
    } else {
        participant_id
    };
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in source.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_msc4577_json_payloads_strictly() {
        let valid = br#"{"url":"mxc://homeserver.example/abc_123","shortcode":"airhorn-1"}"#;
        let parsed = SoundboardPlayPayload::parse_and_validate(valid).expect("valid payload");
        assert_eq!(parsed.url, "mxc://homeserver.example/abc_123");
        assert_eq!(parsed.shortcode, "airhorn-1");

        // Invalid MXC schemes, whitespace, and path traversal must be rejected.
        for bad in [
            br#"{"url":"https://evil.example/a.ogg","shortcode":"horn"}"#.as_slice(),
            br#"{"url":"mxc://hs/../secret","shortcode":"horn"}"#.as_slice(),
            br#"{"url":"mxc://hs/a b","shortcode":"horn"}"#.as_slice(),
            br#"{"url":"mxc://hs/ok","shortcode":"bad:colon"}"#.as_slice(),
            br#"{"url":"mxc://hs/ok","shortcode":""}"#.as_slice(),
            b"not json".as_slice(),
        ] {
            assert!(SoundboardPlayPayload::parse_and_validate(bad).is_err());
        }

        // > 64-char shortcode rejected.
        let long_sc = "a".repeat(65);
        let over = serde_json::json!({ "url": "mxc://hs/id", "shortcode": long_sc })
            .to_string()
            .into_bytes();
        assert_eq!(
            SoundboardPlayPayload::parse_and_validate(&over),
            Err(SoundboardRejectReason::InvalidShortcode)
        );
    }

    #[test]
    fn strictly_rejects_unencrypted_packet_inside_encrypted_call() {
        let mut limiter = SoundboardRateLimiter::default();
        let muted = BTreeSet::new();
        let valid = br#"{"url":"mxc://hs/horn","shortcode":"airhorn"}"#;

        let res = evaluate_incoming_soundboard_packet(
            true,  // call_is_encrypted
            true,  // reliable
            false, // was_encrypted == FALSE!
            valid,
            "@eve:hs",
            Some("@eve:hs:EDEV"),
            &muted,
            &mut limiter,
            1_000,
        );
        assert_eq!(res, Err(SoundboardRejectReason::UnencryptedInEncryptedCall));

        // Rate limiter must NOT have been touched by the rejected unencrypted packet.
        assert!(limiter.allow("@eve:hs", 1_000));
    }

    #[test]
    fn enforces_per_user_mute_and_token_bucket_rate_limit() {
        let mut limiter = SoundboardRateLimiter::new(2.0, 0.5);
        let mut muted = BTreeSet::new();
        let valid = br#"{"url":"mxc://hs/horn","shortcode":"airhorn"}"#;

        // Burst of 2 succeeds at t=1000ms, 3rd is rate-limited.
        assert!(evaluate_incoming_soundboard_packet(
            true,
            true,
            true,
            valid,
            "@bob:hs",
            None,
            &muted,
            &mut limiter,
            1_000
        )
        .is_ok());
        assert!(evaluate_incoming_soundboard_packet(
            true,
            true,
            true,
            valid,
            "@bob:hs",
            None,
            &muted,
            &mut limiter,
            1_100
        )
        .is_ok());
        assert_eq!(
            evaluate_incoming_soundboard_packet(
                true,
                true,
                true,
                valid,
                "@bob:hs",
                None,
                &muted,
                &mut limiter,
                1_200
            ),
            Err(SoundboardRejectReason::RateLimited)
        );

        // Separate sender (@carol:hs) has independent bucket.
        assert!(evaluate_incoming_soundboard_packet(
            true,
            true,
            true,
            valid,
            "@carol:hs",
            None,
            &muted,
            &mut limiter,
            1_200
        )
        .is_ok());

        // At t=3200ms (2.0s elapsed * 0.5/s = +1.0 token), @bob:hs recovers 1 token.
        assert!(evaluate_incoming_soundboard_packet(
            true,
            true,
            true,
            valid,
            "@bob:hs",
            None,
            &muted,
            &mut limiter,
            3_200
        )
        .is_ok());

        // Muting @bob:hs suppresses playback immediately.
        muted.insert("@bob:hs".to_owned());
        assert_eq!(
            evaluate_incoming_soundboard_packet(
                true,
                true,
                true,
                valid,
                "@bob:hs",
                None,
                &muted,
                &mut limiter,
                10_000
            ),
            Err(SoundboardRejectReason::SenderMuted)
        );
    }
}
