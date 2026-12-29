//! `matrix-sdk` (`0.20`) implementation of [`MatrixRtcSignalling`] (MSC4143 + MSC4140 + OpenID +
//! `vodozemac` Olm-encrypted `to_device` E2EE key distribution).

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[cfg(test)]
use matrix_sdk::ruma::events::call::member::MembershipData;
use matrix_sdk::{
    deserialized_responses::{EncryptionInfo, RawAnySyncOrStrippedState},
    ruma::{
        api::client::rtc::{transports, RtcTransport},
        events::{
            call::member::{
                ActiveFocus, ActiveLivekitFocus, Application, CallApplicationContent,
                CallMemberEventContent, CallScope, Focus, LivekitFocus,
            },
            AnySyncStateEvent, AnyToDeviceEvent, AnyToDeviceEventContent, StateEventType,
            ToDeviceEventType,
        },
        serde::Raw,
        to_device::DeviceIdOrAllDevices,
        DeviceId, OwnedDeviceId, OwnedUserId, RoomId, TransactionId, UserId,
    },
    Client, EncryptionState,
};
use ratrix_core::MatrixSdkBackend;
use serde::{Deserialize, Serialize};

use crate::{
    error::RtcError,
    signalling::{
        build_well_known_client_urls, extract_safe_matrix_errcode, format_call_member_state_key,
        is_encryption_keys_to_device_type, is_msc4140_unsupported_response,
        is_valid_livekit_service_url, parse_call_member_state_key_device_id,
        parse_rtc_transports_json, parse_well_known_livekit_foci,
        resolve_authoritative_member_created_ts, CallMemberRecord, EncryptionKeysPayload,
        LivekitFocusSpec, OpenIdTokenPayload, CALL_MEMBER_EVENT_TYPE, DEFAULT_MATRIX_RTC_SLOT_ID,
        ENCRYPTION_KEYS_TO_DEVICE_TYPE, ROOM_CALL_ID,
    },
    tls::ensure_rustls_crypto_provider,
    traits::{MatrixRtcSignalling, SignallingEvent, SignallingSubscription},
};

const CALL_MEMBER_STABLE_EVENT_TYPE: &str = "m.call.member";
const RTC_MEMBER_EVENT_TYPE: &str = "m.rtc.member";
const MSC4143_RTC_MEMBER_EVENT_TYPE: &str = "org.matrix.msc4143.rtc.member";
const DEFAULT_CALL_MEMBER_EXPIRES_MS: u64 = 14_400_000;
const FALLBACK_CALL_MEMBER_TTL_MS: u64 = 120_000;

/// Computes the clock-skew-safe expiry deadline (`expires_at_ms`) for an `m.call.member` /
/// `m.rtc.member` record using the earlier of `origin_server_ts` and client `created_ts`
/// plus a bounded `origin_server_ts` floor (capped at `FALLBACK_CALL_MEMBER_TTL_MS`).
#[inline]
fn compute_call_member_expires_at_ms(
    origin_ts_ms: u64,
    client_created_ts_ms: Option<u64>,
    expires_ms: u64,
) -> u64 {
    let expiry_base_ms = match (origin_ts_ms, client_created_ts_ms) {
        (o, Some(c)) if o > 0 && c > 0 => c.min(o),
        (o, _) if o > 0 => o,
        (_, Some(c)) => c,
        _ => 0,
    };
    let spec_deadline_ms = expiry_base_ms.saturating_add(expires_ms);
    let origin_floor_ms = if origin_ts_ms > 0 {
        origin_ts_ms.saturating_add(expires_ms.min(FALLBACK_CALL_MEMBER_TTL_MS))
    } else {
        0
    };
    spec_deadline_ms.max(origin_floor_ms)
}

#[inline]
fn is_call_member_state_event_type(ev_type: &str) -> bool {
    matches!(
        ev_type,
        CALL_MEMBER_EVENT_TYPE
            | CALL_MEMBER_STABLE_EVENT_TYPE
            | RTC_MEMBER_EVENT_TYPE
            | MSC4143_RTC_MEMBER_EVENT_TYPE
    )
}

type MembershipCreatedTsCache = Arc<StdMutex<HashMap<(String, String, String), u64>>>;

/// Wire dialect used by a homeserver implementing MSC4140 delayed events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Msc4140Dialect {
    /// Latest MSC4140 (`PUT /_matrix/client/unstable/org.matrix.msc4140/rooms/{roomId}/delayed_event/{eventType}/{txnId}`
    /// + `POST /_matrix/client/unstable/org.matrix.msc4140/delayed_events/{delayId}/{action}`).
    V2DelayedEventEndpoint,
    /// Synapse / MSC4140 v1 (`PUT /_matrix/client/v3/rooms/{roomId}/state/{eventType}/{stateKey}?org.matrix.msc4140.delay={ms}`
    /// + `POST /_matrix/client/unstable/org.matrix.msc4140/delayed_events/{delayId}` with `{"action": "..."}`).
    V1QueryDelayActionBody,
}

/// Production [`MatrixRtcSignalling`] backed by the shared [`MatrixSdkBackend`] session.
#[derive(Clone)]
pub struct MatrixSdkSignalling {
    backend: Arc<MatrixSdkBackend>,
    http: reqwest::Client,
    cached_foci_by_homeserver: Arc<StdMutex<HashMap<String, Vec<LivekitFocusSpec>>>>,
    msc4140_unavailable_homeservers: Arc<StdMutex<HashSet<String>>>,
    msc4140_dialect_by_homeserver: Arc<StdMutex<HashMap<String, Msc4140Dialect>>>,
    active_membership_created_ts: MembershipCreatedTsCache,
}

impl MatrixSdkSignalling {
    pub fn new(backend: Arc<MatrixSdkBackend>) -> Result<Self, RtcError> {
        ensure_rustls_crypto_provider();
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| RtcError::Signalling(format!("HTTP client build failed: {e}")))?;
        Ok(Self {
            backend,
            http,
            cached_foci_by_homeserver: Arc::new(StdMutex::new(HashMap::new())),
            msc4140_unavailable_homeservers: Arc::new(StdMutex::new(HashSet::new())),
            msc4140_dialect_by_homeserver: Arc::new(StdMutex::new(HashMap::new())),
            active_membership_created_ts: Arc::new(StdMutex::new(HashMap::new())),
        })
    }

    async fn client(&self) -> Result<Client, RtcError> {
        self.backend
            .sdk_client()
            .await
            .ok_or_else(|| RtcError::Signalling("Matrix session is not authenticated".to_owned()))
    }

    fn is_msc4140_unavailable(&self, homeserver_key: &str) -> bool {
        self.msc4140_unavailable_homeservers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(homeserver_key)
    }

    fn mark_msc4140_unavailable(&self, homeserver_key: &str, status: u16, body: &str) {
        let newly_marked = self
            .msc4140_unavailable_homeservers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(homeserver_key.to_owned());
        if newly_marked {
            let errcode = extract_safe_matrix_errcode(body);
            tracing::info!(
                homeserver = %homeserver_key,
                status,
                errcode = ?errcode,
                body_len = body.len(),
                "MSC4140 delayed events unavailable on homeserver; using m.call.member TTL renewal + explicit leave"
            );
        }
    }

    fn cached_msc4140_dialect(&self, homeserver_key: &str) -> Option<Msc4140Dialect> {
        self.msc4140_dialect_by_homeserver
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(homeserver_key)
            .copied()
    }

    fn record_msc4140_dialect(&self, homeserver_key: &str, dialect: Msc4140Dialect) {
        self.msc4140_dialect_by_homeserver
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(homeserver_key.to_owned(), dialect);
    }

    async fn update_delayed_leave(&self, delay_id: &str, action: &str) -> Result<(), RtcError> {
        let client = self.client().await?;
        let hs_key = client
            .homeserver()
            .as_str()
            .trim_end_matches('/')
            .to_owned();
        if self.is_msc4140_unavailable(&hs_key) {
            return Ok(());
        }
        let Some(access_token) = client.access_token() else {
            return Ok(());
        };
        let dialect = self
            .cached_msc4140_dialect(&hs_key)
            .unwrap_or(Msc4140Dialect::V2DelayedEventEndpoint);
        let (url, payload) = match dialect {
            Msc4140Dialect::V2DelayedEventEndpoint => (
                build_msc4140_update_url(client.homeserver().as_str(), delay_id, action)?,
                serde_json::json!({}),
            ),
            Msc4140Dialect::V1QueryDelayActionBody => (
                build_msc4140_v1_update_url(client.homeserver().as_str(), delay_id)?,
                serde_json::to_value(Msc4140UpdateBody {
                    action: action.to_owned(),
                })
                .unwrap_or_else(|_| serde_json::json!({ "action": action })),
            ),
        };
        match self
            .http
            .post(url)
            .bearer_auth(&access_token)
            .json(&payload)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {}
            Ok(resp) => {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                if is_msc4140_unsupported_response(status.as_u16(), &body) {
                    self.mark_msc4140_unavailable(&hs_key, status.as_u16(), &body);
                } else {
                    let errcode = extract_safe_matrix_errcode(&body);
                    tracing::debug!(
                        status = %status,
                        errcode = ?errcode,
                        body_len = body.len(),
                        delay_id,
                        action,
                        "MSC4140 delayed leave update returned non-2xx"
                    );
                }
            }
            Err(err) => {
                tracing::debug!(
                    ?err,
                    delay_id,
                    action,
                    "Failed updating MSC4140 delayed leave"
                );
            }
        }
        Ok(())
    }
}

/// Request body for `PUT /_matrix/client/unstable/org.matrix.msc4140/rooms/{roomId}/delayed_event/{eventType}/{txnId}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Msc4140DelayedEventBody {
    delay_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    state_key: Option<String>,
    content: serde_json::Value,
}

/// Request body for Synapse / MSC4140 v1 `POST /_matrix/client/unstable/org.matrix.msc4140/delayed_events/{delayId}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Msc4140UpdateBody {
    action: String,
}

#[derive(Debug, Deserialize)]
struct Msc4140DelayedEventResponse {
    delay_id: String,
}

#[derive(Debug, Default, Deserialize)]
struct Msc4140DelayedEventsResponse {
    #[serde(default)]
    delayed_events: Vec<Msc4140DelayedEventEntry>,
}

#[derive(Debug, Clone, Deserialize)]
struct Msc4140DelayedEventEntry {
    delay_id: String,
    #[serde(default)]
    room_id: String,
    #[serde(rename = "type", default)]
    event_type: String,
    #[serde(default)]
    state_key: Option<String>,
    #[serde(default)]
    finalised_ts: Option<serde_json::Value>,
}

fn select_stale_delayed_leave_ids(
    response: &Msc4140DelayedEventsResponse,
    room_id: &str,
    state_key: &str,
) -> Vec<String> {
    response
        .delayed_events
        .iter()
        .filter(|ev| {
            ev.finalised_ts.is_none()
                && ev.room_id == room_id
                && is_call_member_state_event_type(&ev.event_type)
                && ev.state_key.as_deref() == Some(state_key)
        })
        .map(|ev| ev.delay_id.clone())
        .collect()
}

fn extract_livekit_focus_from_transport(transport: &RtcTransport) -> Option<LivekitFocusSpec> {
    #[allow(deprecated)]
    let (service_url, url) = match transport {
        RtcTransport::LiveKit(lk) => (lk.service_url.as_deref(), Some(lk.url.as_str())),
        RtcTransport::LegacyLiveKit(lk) => (lk.service_url.as_deref(), lk.url.as_deref()),
        _ => return None,
    };
    let valid_url = service_url
        .filter(|u| is_valid_livekit_service_url(u))
        .or_else(|| url.filter(|u| is_valid_livekit_service_url(u)))?;
    Some(LivekitFocusSpec {
        alias: String::new(),
        service_url: valid_url.trim().to_owned(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusDiscoveryStage {
    WellKnownClient,
    SdkCachedWellKnown,
    RtcTransportsV1,
    RtcTransportsMsc4143Unstable,
}

async fn discover_livekit_foci_with_cache<F, Fut>(
    cache: &StdMutex<HashMap<String, Vec<LivekitFocusSpec>>>,
    cache_key: &str,
    mut probe_stage: F,
) -> Result<Vec<LivekitFocusSpec>, RtcError>
where
    F: FnMut(FocusDiscoveryStage) -> Fut,
    Fut: Future<Output = Vec<LivekitFocusSpec>>,
{
    if let Some(cached) = cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(cache_key)
        .filter(|v| !v.is_empty())
        .cloned()
    {
        return Ok(cached);
    }

    // Check `.well-known` (server_name + homeserver + SDK cache) BEFORE `/rtc/transports`
    // so real homeservers like `matrix.org` don't incur 404 probe latency on Join Call.
    for stage in [
        FocusDiscoveryStage::WellKnownClient,
        FocusDiscoveryStage::SdkCachedWellKnown,
        FocusDiscoveryStage::RtcTransportsV1,
        FocusDiscoveryStage::RtcTransportsMsc4143Unstable,
    ] {
        let foci = probe_stage(stage).await;
        if !foci.is_empty() {
            cache
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(cache_key.to_owned(), foci.clone());
            return Ok(foci);
        }
    }

    Err(RtcError::Signalling(
        "homeserver advertised no MSC4143 LiveKit RTC focus".to_owned(),
    ))
}

fn build_msc4143_unstable_transports_url(homeserver: &str) -> Result<reqwest::Url, RtcError> {
    let mut url = reqwest::Url::parse(homeserver)
        .map_err(|e| RtcError::Signalling(format!("invalid homeserver URL `{homeserver}`: {e}")))?;
    {
        let mut segs = url
            .path_segments_mut()
            .map_err(|_| RtcError::Signalling("homeserver URL cannot be a base".to_owned()))?;
        segs.pop_if_empty();
        segs.extend([
            "_matrix",
            "client",
            "unstable",
            "org.matrix.msc4143",
            "rtc",
            "transports",
        ]);
    }
    Ok(url)
}

fn build_msc4140_schedule_url(
    homeserver: &str,
    room_id: &str,
    event_type: &str,
    txn_id: &str,
) -> Result<reqwest::Url, RtcError> {
    let mut url = reqwest::Url::parse(homeserver)
        .map_err(|e| RtcError::Signalling(format!("invalid homeserver URL `{homeserver}`: {e}")))?;
    {
        let mut segs = url
            .path_segments_mut()
            .map_err(|_| RtcError::Signalling("homeserver URL cannot be a base".to_owned()))?;
        segs.pop_if_empty();
        segs.extend([
            "_matrix",
            "client",
            "unstable",
            "org.matrix.msc4140",
            "rooms",
            room_id,
            "delayed_event",
            event_type,
            txn_id,
        ]);
    }
    Ok(url)
}

fn build_msc4140_list_url(homeserver: &str) -> Result<reqwest::Url, RtcError> {
    let mut url = reqwest::Url::parse(homeserver)
        .map_err(|e| RtcError::Signalling(format!("invalid homeserver URL `{homeserver}`: {e}")))?;
    {
        let mut segs = url
            .path_segments_mut()
            .map_err(|_| RtcError::Signalling("homeserver URL cannot be a base".to_owned()))?;
        segs.pop_if_empty();
        segs.extend([
            "_matrix",
            "client",
            "unstable",
            "org.matrix.msc4140",
            "delayed_events",
        ]);
    }
    Ok(url)
}

fn build_msc4140_v1_schedule_url(
    homeserver: &str,
    room_id: &str,
    event_type: &str,
    state_key: &str,
    delay_ms: u64,
) -> Result<reqwest::Url, RtcError> {
    let mut url = reqwest::Url::parse(homeserver)
        .map_err(|e| RtcError::Signalling(format!("invalid homeserver URL `{homeserver}`: {e}")))?;
    {
        let mut segs = url
            .path_segments_mut()
            .map_err(|_| RtcError::Signalling("homeserver URL cannot be a base".to_owned()))?;
        segs.pop_if_empty();
        segs.extend([
            "_matrix", "client", "v3", "rooms", room_id, "state", event_type, state_key,
        ]);
    }
    url.query_pairs_mut()
        .append_pair("org.matrix.msc4140.delay", &delay_ms.max(1).to_string());
    Ok(url)
}

fn build_msc4140_v1_update_url(homeserver: &str, delay_id: &str) -> Result<reqwest::Url, RtcError> {
    let mut url = reqwest::Url::parse(homeserver)
        .map_err(|e| RtcError::Signalling(format!("invalid homeserver URL `{homeserver}`: {e}")))?;
    {
        let mut segs = url
            .path_segments_mut()
            .map_err(|_| RtcError::Signalling("homeserver URL cannot be a base".to_owned()))?;
        segs.pop_if_empty();
        segs.extend([
            "_matrix",
            "client",
            "unstable",
            "org.matrix.msc4140",
            "delayed_events",
            delay_id,
        ]);
    }
    Ok(url)
}

fn build_msc4140_update_url(
    homeserver: &str,
    delay_id: &str,
    action: &str,
) -> Result<reqwest::Url, RtcError> {
    let mut url = reqwest::Url::parse(homeserver)
        .map_err(|e| RtcError::Signalling(format!("invalid homeserver URL `{homeserver}`: {e}")))?;
    {
        let mut segs = url
            .path_segments_mut()
            .map_err(|_| RtcError::Signalling("homeserver URL cannot be a base".to_owned()))?;
        segs.pop_if_empty();
        segs.extend([
            "_matrix",
            "client",
            "unstable",
            "org.matrix.msc4140",
            "delayed_events",
            delay_id,
            action,
        ]);
    }
    Ok(url)
}

impl MatrixRtcSignalling for MatrixSdkSignalling {
    async fn local_identity(&self) -> Result<(String, String), RtcError> {
        let client = self.client().await?;
        let user_id = client
            .user_id()
            .ok_or_else(|| RtcError::Signalling("missing local user_id".to_owned()))?
            .to_string();
        let device_id = client
            .device_id()
            .ok_or_else(|| RtcError::Signalling("missing local device_id".to_owned()))?
            .to_string();
        Ok((user_id, device_id))
    }

    async fn is_room_encrypted(&self, room_id: &str) -> Result<bool, RtcError> {
        let client = self.client().await?;
        let parsed_room = RoomId::parse(room_id)
            .map_err(|e| RtcError::Signalling(format!("invalid room_id `{room_id}`: {e}")))?;
        let room = client
            .get_room(&parsed_room)
            .ok_or_else(|| RtcError::Signalling(format!("room `{room_id}` not found")))?;

        let state = match room.encryption_state() {
            EncryptionState::Unknown => room
                .latest_encryption_state()
                .await
                .unwrap_or(EncryptionState::Unknown),
            known => known,
        };
        let encrypted = resolve_room_encryption_for_call(&state);
        tracing::debug!(
            room_id = %room_id,
            encryption_state = ?state,
            call_e2ee_enabled = encrypted,
            "Resolved Matrix room encryption state for RTC call"
        );
        Ok(encrypted)
    }

    async fn discover_livekit_foci(&self) -> Result<Vec<LivekitFocusSpec>, RtcError> {
        let client = self.client().await?;
        let user_server_name = client
            .user_id()
            .map(|u| u.server_name().as_str().to_owned());
        let homeserver_url = client
            .homeserver()
            .as_str()
            .trim_end_matches('/')
            .to_owned();
        let cache_key = format!(
            "{}|{}",
            user_server_name.as_deref().unwrap_or(""),
            homeserver_url
        );

        discover_livekit_foci_with_cache(&self.cached_foci_by_homeserver, &cache_key, |stage| {
            let client = client.clone();
            let http = self.http.clone();
            let user_server_name = user_server_name.clone();
            let homeserver_url = homeserver_url.clone();
            async move {
                match stage {
                    FocusDiscoveryStage::WellKnownClient => {
                        let candidate_urls = build_well_known_client_urls(
                            user_server_name.as_deref(),
                            &homeserver_url,
                        );
                        for well_known_url in candidate_urls {
                            match http.get(&well_known_url).send().await {
                                Ok(resp) if resp.status().is_success() => {
                                    if let Ok(json) = resp.json::<serde_json::Value>().await {
                                        let parsed = parse_well_known_livekit_foci(&json);
                                        if !parsed.is_empty() {
                                            return parsed;
                                        }
                                    }
                                }
                                Ok(resp) => {
                                    tracing::debug!(
                                        url = %well_known_url,
                                        status = %resp.status(),
                                        "Well-known MatrixRTC discovery returned non-2xx"
                                    );
                                }
                                Err(err) => {
                                    tracing::debug!(
                                        url = %well_known_url,
                                        ?err,
                                        "Well-known MatrixRTC discovery request failed"
                                    );
                                }
                            }
                        }
                        Vec::new()
                    }
                    FocusDiscoveryStage::SdkCachedWellKnown => {
                        let mut foci = Vec::new();
                        if let Ok(transports) = client.well_known_rtc_transports().await {
                            for transport in &transports {
                                if let Some(spec) = extract_livekit_focus_from_transport(transport)
                                {
                                    foci.push(spec);
                                }
                            }
                        }
                        foci
                    }
                    FocusDiscoveryStage::RtcTransportsV1 => {
                        let mut foci = Vec::new();
                        if let Ok(resp) = client.send(transports::v1::Request::new()).await {
                            for transport in &resp.transports {
                                if let Some(spec) = extract_livekit_focus_from_transport(transport)
                                {
                                    foci.push(spec);
                                }
                            }
                        }
                        foci
                    }
                    FocusDiscoveryStage::RtcTransportsMsc4143Unstable => {
                        let Some(access_token) = client.access_token() else {
                            return Vec::new();
                        };
                        let Ok(url) = build_msc4143_unstable_transports_url(&homeserver_url) else {
                            return Vec::new();
                        };
                        if let Ok(resp) = http.get(url).bearer_auth(access_token).send().await {
                            if resp.status().is_success() {
                                if let Ok(json) = resp.json::<serde_json::Value>().await {
                                    return parse_rtc_transports_json(&json);
                                }
                            }
                        }
                        Vec::new()
                    }
                }
            }
        })
        .await
    }

    async fn fetch_room_members(&self, room_id: &str) -> Result<Vec<CallMemberRecord>, RtcError> {
        let client = self.client().await?;
        let parsed_room = RoomId::parse(room_id)
            .map_err(|e| RtcError::Signalling(format!("invalid room_id `{room_id}`: {e}")))?;
        let room = client
            .get_room(&parsed_room)
            .ok_or_else(|| RtcError::Signalling(format!("room `{room_id}` not found")))?;

        collect_room_call_members(&room).await
    }

    async fn publish_membership(
        &self,
        room_id: &str,
        foci_preferred: Vec<LivekitFocusSpec>,
        created_ts_ms: Option<u64>,
        expires_ms: u64,
    ) -> Result<(), RtcError> {
        let client = self.client().await?;
        let parsed_room = RoomId::parse(room_id)
            .map_err(|e| RtcError::Signalling(format!("invalid room_id `{room_id}`: {e}")))?;
        let room = client
            .get_room(&parsed_room)
            .ok_or_else(|| RtcError::Signalling(format!("room `{room_id}` not found")))?;
        let user_id = client
            .user_id()
            .ok_or_else(|| RtcError::Signalling("missing local user_id".to_owned()))?;
        let device_id = client
            .device_id()
            .ok_or_else(|| RtcError::Signalling("missing local device_id".to_owned()))?
            .to_owned();

        let state_key = format_call_member_state_key(user_id.as_str(), device_id.as_str());
        let preserved_created_ts = resolve_preserved_created_ts(
            &self.active_membership_created_ts,
            room_id,
            user_id.as_str(),
            device_id.as_str(),
            created_ts_ms,
        );
        let effective_expires_ms = match (preserved_created_ts, created_ts_ms) {
            (Some(base), Some(req)) if req > base => req
                .saturating_sub(base)
                .saturating_add(expires_ms)
                .max(expires_ms),
            _ => expires_ms,
        };
        let content = build_call_member_content(
            device_id,
            foci_preferred,
            preserved_created_ts,
            effective_expires_ms,
        );

        let raw_json = serde_json::value::to_raw_value(&content)
            .map_err(|e| RtcError::Signalling(format!("serialize call.member failed: {e}")))?;

        self.backend.set_local_call_room(Some(room_id.to_owned()));
        room.send_state_event_raw(CALL_MEMBER_EVENT_TYPE, &state_key, raw_json)
            .await
            .map_err(|e| RtcError::Signalling(format!("send call.member failed: {e}")))?;

        Ok(())
    }

    async fn clear_membership(&self, room_id: &str) -> Result<(), RtcError> {
        if self.backend.active_local_call_room().as_deref() == Some(room_id) {
            self.backend.set_local_call_room(None);
        }
        let client = self.client().await?;
        let parsed_room = RoomId::parse(room_id)
            .map_err(|e| RtcError::Signalling(format!("invalid room_id `{room_id}`: {e}")))?;
        let Some(room) = client.get_room(&parsed_room) else {
            return Ok(());
        };
        let Some(user_id) = client.user_id() else {
            return Ok(());
        };
        let Some(device_id) = client.device_id() else {
            return Ok(());
        };

        self.active_membership_created_ts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&(
                room_id.to_owned(),
                user_id.to_string(),
                device_id.to_string(),
            ));

        let state_key = format_call_member_state_key(user_id.as_str(), device_id.as_str());
        let empty = CallMemberEventContent::new_empty(None);
        let raw_json = serde_json::value::to_raw_value(&empty).map_err(|e| {
            RtcError::Signalling(format!("serialize empty call.member failed: {e}"))
        })?;

        room.send_state_event_raw(CALL_MEMBER_EVENT_TYPE, &state_key, raw_json)
            .await
            .map_err(|e| RtcError::Signalling(format!("clear call.member failed: {e}")))?;

        Ok(())
    }

    async fn supports_delayed_leave(&self) -> bool {
        if !self.backend.supports_msc4140_delayed_events().await {
            return false;
        }
        let Ok(client) = self.client().await else {
            return false;
        };
        let hs_key = client
            .homeserver()
            .as_str()
            .trim_end_matches('/')
            .to_owned();
        !self.is_msc4140_unavailable(&hs_key)
    }

    async fn schedule_delayed_leave(
        &self,
        room_id: &str,
        delay_ms: u64,
    ) -> Result<Option<String>, RtcError> {
        if !self.backend.supports_msc4140_delayed_events().await {
            return Ok(None);
        }
        let client = self.client().await?;
        let hs_key = client
            .homeserver()
            .as_str()
            .trim_end_matches('/')
            .to_owned();
        if self.is_msc4140_unavailable(&hs_key) {
            return Ok(None);
        }
        let _parsed_room = RoomId::parse(room_id)
            .map_err(|e| RtcError::Signalling(format!("invalid room_id `{room_id}`: {e}")))?;
        let user_id = client
            .user_id()
            .ok_or_else(|| RtcError::Signalling("missing local user_id".to_owned()))?;
        let device_id = client
            .device_id()
            .ok_or_else(|| RtcError::Signalling("missing local device_id".to_owned()))?;
        let access_token = client
            .access_token()
            .ok_or_else(|| RtcError::Signalling("missing local access_token".to_owned()))?;

        let state_key = format_call_member_state_key(user_id.as_str(), device_id.as_str());
        let empty = CallMemberEventContent::new_empty(None);
        let content = serde_json::to_value(&empty)
            .map_err(|e| RtcError::Signalling(format!("serialize delayed leave failed: {e}")))?;
        let delay_clamped = delay_ms.max(1);
        let cached_dialect = self.cached_msc4140_dialect(&hs_key);

        let mut try_v1_fallback = cached_dialect == Some(Msc4140Dialect::V1QueryDelayActionBody);

        if cached_dialect != Some(Msc4140Dialect::V1QueryDelayActionBody) {
            let txn_id = TransactionId::new();
            let url = build_msc4140_schedule_url(
                client.homeserver().as_str(),
                room_id,
                CALL_MEMBER_EVENT_TYPE,
                txn_id.as_str(),
            )?;
            let body = Msc4140DelayedEventBody {
                delay_ms: delay_clamped,
                state_key: Some(state_key.clone()),
                content: content.clone(),
            };

            match self
                .http
                .put(url)
                .bearer_auth(&access_token)
                .json(&body)
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {
                    if let Ok(parsed) = resp.json::<Msc4140DelayedEventResponse>().await {
                        if !parsed.delay_id.trim().is_empty() {
                            self.record_msc4140_dialect(
                                &hs_key,
                                Msc4140Dialect::V2DelayedEventEndpoint,
                            );
                            return Ok(Some(parsed.delay_id));
                        }
                    }
                    return Ok(None);
                }
                Ok(resp) => {
                    let status = resp.status();
                    let err_body = resp.text().await.unwrap_or_default();
                    let errcode = extract_safe_matrix_errcode(&err_body);
                    if errcode.as_deref() == Some("M_UNSUPPORTED_ROOM_VERSION") {
                        tracing::debug!(
                            room_id = %room_id,
                            status = %status,
                            "MSC4140 delayed leave unsupported for room version; falling back to short TTL"
                        );
                        return Ok(None);
                    }
                    if cached_dialect.is_none()
                        && (status.as_u16() == 404 || errcode.as_deref() == Some("M_UNRECOGNIZED"))
                    {
                        try_v1_fallback = true;
                    } else if is_msc4140_unsupported_response(status.as_u16(), &err_body) {
                        self.mark_msc4140_unavailable(&hs_key, status.as_u16(), &err_body);
                        return Ok(None);
                    } else {
                        tracing::debug!(
                            status = %status,
                            errcode = ?errcode,
                            body_len = err_body.len(),
                            "MSC4140 delayed_event rejected; falling back to short TTL"
                        );
                        return Ok(None);
                    }
                }
                Err(err) => {
                    tracing::debug!(
                        ?err,
                        "MSC4140 delayed_event HTTP request failed; falling back to short TTL"
                    );
                    return Ok(None);
                }
            }
        }

        if try_v1_fallback {
            let v1_url = build_msc4140_v1_schedule_url(
                client.homeserver().as_str(),
                room_id,
                CALL_MEMBER_EVENT_TYPE,
                &state_key,
                delay_clamped,
            )?;
            match self
                .http
                .put(v1_url)
                .bearer_auth(&access_token)
                .json(&content)
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {
                    if let Ok(parsed) = resp.json::<Msc4140DelayedEventResponse>().await {
                        if !parsed.delay_id.trim().is_empty() {
                            self.record_msc4140_dialect(
                                &hs_key,
                                Msc4140Dialect::V1QueryDelayActionBody,
                            );
                            return Ok(Some(parsed.delay_id));
                        }
                    }
                    self.mark_msc4140_unavailable(&hs_key, 200, "missing delay_id");
                    return Ok(None);
                }
                Ok(resp) => {
                    let status = resp.status();
                    let err_body = resp.text().await.unwrap_or_default();
                    let errcode = extract_safe_matrix_errcode(&err_body);
                    if errcode.as_deref() == Some("M_UNSUPPORTED_ROOM_VERSION") {
                        tracing::debug!(
                            room_id = %room_id,
                            status = %status,
                            "MSC4140 v1 delayed leave unsupported for room version; falling back to short TTL"
                        );
                        return Ok(None);
                    }
                    if is_msc4140_unsupported_response(status.as_u16(), &err_body) {
                        self.mark_msc4140_unavailable(&hs_key, status.as_u16(), &err_body);
                    } else {
                        tracing::debug!(
                            status = %status,
                            errcode = ?errcode,
                            body_len = err_body.len(),
                            "MSC4140 v1 delayed leave rejected; falling back to short TTL"
                        );
                    }
                    return Ok(None);
                }
                Err(err) => {
                    tracing::debug!(
                        ?err,
                        "MSC4140 v1 delayed leave HTTP request failed; falling back to short TTL"
                    );
                    return Ok(None);
                }
            }
        }

        Ok(None)
    }

    async fn restart_delayed_leave(&self, delay_id: &str) -> Result<(), RtcError> {
        self.update_delayed_leave(delay_id, "restart").await
    }

    async fn cancel_delayed_leave(&self, delay_id: &str) -> Result<(), RtcError> {
        self.update_delayed_leave(delay_id, "cancel").await
    }

    async fn cancel_stale_delayed_leaves(
        &self,
        room_id: &str,
        state_key: &str,
    ) -> Result<usize, RtcError> {
        if !self.backend.supports_msc4140_delayed_events().await {
            return Ok(0);
        }
        let client = self.client().await?;
        let hs_key = client
            .homeserver()
            .as_str()
            .trim_end_matches('/')
            .to_owned();
        if self.is_msc4140_unavailable(&hs_key) {
            return Ok(0);
        }
        let Some(access_token) = client.access_token() else {
            return Ok(0);
        };
        let url = match build_msc4140_list_url(client.homeserver().as_str()) {
            Ok(url) => url,
            Err(err) => {
                tracing::debug!(?err, "Failed building MSC4140 delayed_events list URL");
                return Ok(0);
            }
        };
        let resp = match self.http.get(url).bearer_auth(&access_token).send().await {
            Ok(resp) => resp,
            Err(err) => {
                tracing::debug!(
                    ?err,
                    room_id,
                    "Failed querying MSC4140 delayed_events for stale leave cleanup"
                );
                return Ok(0);
            }
        };
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            // Do not mark MSC4140 scheduling unavailable solely because the list endpoint
            // is unsupported on this homeserver.
            tracing::debug!(
                status = %status,
                errcode = ?extract_safe_matrix_errcode(&body),
                body_len = body.len(),
                room_id,
                "MSC4140 delayed_events list unavailable; skipping stale delayed leave cleanup"
            );
            return Ok(0);
        }
        let parsed = match resp.json::<Msc4140DelayedEventsResponse>().await {
            Ok(parsed) => parsed,
            Err(err) => {
                tracing::debug!(
                    ?err,
                    room_id,
                    "Failed parsing MSC4140 delayed_events list; skipping stale cleanup"
                );
                return Ok(0);
            }
        };
        let stale_ids = select_stale_delayed_leave_ids(&parsed, room_id, state_key);
        if stale_ids.is_empty() {
            tracing::debug!(room_id, state_key, "No stale MSC4140 delayed leaves found");
            return Ok(0);
        }
        let mut cancelled = 0usize;
        for delay_id in stale_ids {
            if let Err(err) = self.cancel_delayed_leave(&delay_id).await {
                tracing::debug!(
                    ?err,
                    room_id,
                    delay_id = %delay_id,
                    "Failed cancelling stale MSC4140 delayed leave"
                );
            } else {
                cancelled += 1;
            }
        }
        tracing::debug!(
            room_id,
            state_key,
            cancelled,
            "Cancelled stale MSC4140 delayed leaves before rejoining call"
        );
        Ok(cancelled)
    }

    async fn request_openid_token(&self) -> Result<OpenIdTokenPayload, RtcError> {
        let client = self.client().await?;
        let resp = client
            .account()
            .request_openid_token()
            .await
            .map_err(|e| RtcError::Signalling(format!("request_openid_token failed: {e}")))?;

        Ok(OpenIdTokenPayload {
            access_token: resp.access_token,
            token_type: resp.token_type.as_str().to_owned(),
            matrix_server_name: resp.matrix_server_name.to_string(),
            expires_in: resp.expires_in.as_secs(),
        })
    }

    async fn send_encrypted_call_keys(
        &self,
        room_id: &str,
        recipients: &[(String, String)],
        payload: &EncryptionKeysPayload,
    ) -> Result<Vec<(String, String)>, RtcError> {
        if recipients.is_empty() {
            return Ok(Vec::new());
        }
        let client = self.client().await?;

        // Guard 1: Ensure peer membership and device keys are fetched before encrypting via Olm.
        if let Ok(parsed_room) = RoomId::parse(room_id) {
            if let Some(room) = client.get_room(&parsed_room) {
                let _ = room.sync_members().await;
            }
        }

        let mut target_map: BTreeMap<OwnedUserId, Vec<DeviceIdOrAllDevices>> = BTreeMap::new();
        for (uid_str, dev_str) in recipients {
            let Ok(uid) = UserId::parse(uid_str) else {
                continue;
            };
            let dev_id: &DeviceId = dev_str.as_str().into();

            // If OlmMachine doesn't know this device yet, query the homeserver for its keys.
            let known = client
                .encryption()
                .get_device(&uid, dev_id)
                .await
                .ok()
                .flatten()
                .is_some();
            if !known {
                let _ = client.encryption().request_user_identity(&uid).await;
                let _ = client.encryption().get_user_devices(&uid).await;
            }

            target_map
                .entry(uid)
                .or_default()
                .push(DeviceIdOrAllDevices::DeviceId(OwnedDeviceId::from(dev_id)));
        }

        if target_map.is_empty() {
            return Ok(Vec::new());
        }

        let local_user_id = client
            .user_id()
            .ok_or_else(|| RtcError::E2ee("missing local user_id for call keys".to_owned()))?;
        let raw_json = payload
            .to_element_call_wire_json(local_user_id.as_str())
            .map_err(|e| RtcError::E2ee(format!("serialize encryption_keys failed: {e}")))?;
        let raw_content: Raw<AnyToDeviceEventContent> = Raw::from_json_string(raw_json)
            .map_err(|e| RtcError::E2ee(format!("build raw encryption_keys failed: {e}")))?;

        let key_indices: Vec<u8> = payload.keys.iter().map(|k| k.index).collect();
        let recipient_count: usize = target_map.values().map(Vec::len).sum();
        let event_type = ToDeviceEventType::from(ENCRYPTION_KEYS_TO_DEVICE_TYPE);
        tracing::debug!(
            room_id = %room_id,
            event_type = ENCRYPTION_KEYS_TO_DEVICE_TYPE,
            recipient_count,
            ?key_indices,
            "Sending Olm-encrypted RTC encryption_keys to-device event"
        );
        let failures = client
            .send_encrypted_to_device(&event_type, target_map.clone(), raw_content.clone())
            .await
            .map_err(|e| RtcError::E2ee(format!("send_encrypted_to_device failed: {e}")))?;

        // If any newly joined devices were still unknown on first pass, refresh keys once & retry.
        if !failures.is_empty() {
            let initial_failed_count: usize = failures.values().map(Vec::len).sum();
            tracing::warn!(
                room_id = %room_id,
                failed_count = initial_failed_count,
                ?key_indices,
                "Initial Olm encryption_keys delivery had unknown/failed peer devices; refreshing keys and retrying"
            );
            let mut retry_map: BTreeMap<OwnedUserId, Vec<DeviceIdOrAllDevices>> = BTreeMap::new();
            for (uid, devs) in &failures {
                let _ = client.encryption().request_user_identity(uid).await;
                retry_map.insert(
                    uid.clone(),
                    devs.iter()
                        .cloned()
                        .map(DeviceIdOrAllDevices::DeviceId)
                        .collect(),
                );
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
            let retry_failures = client
                .send_encrypted_to_device(&event_type, retry_map, raw_content)
                .await
                .map_err(|e| {
                    RtcError::E2ee(format!("retry send_encrypted_to_device failed: {e}"))
                })?;

            let mut failed_out = Vec::new();
            for (uid, devs) in retry_failures {
                for dev in devs {
                    failed_out.push((uid.to_string(), dev.to_string()));
                }
            }
            if !failed_out.is_empty() {
                tracing::warn!(
                    room_id = %room_id,
                    failed_count = failed_out.len(),
                    ?key_indices,
                    "Olm encryption_keys retry still failed for some peer devices"
                );
            }
            return Ok(failed_out);
        }

        Ok(Vec::new())
    }

    async fn subscribe_signalling_events(
        &self,
        room_id: &str,
    ) -> Result<SignallingSubscription, RtcError> {
        let client = self.client().await?;
        let parsed_room = RoomId::parse(room_id)
            .map_err(|e| RtcError::Signalling(format!("invalid room_id `{room_id}`: {e}")))?;

        let (tx, rx) = flume::bounded::<SignallingEvent>(256);

        let room_id_owned = room_id.to_owned();
        let tx_state = tx.clone();
        let state_handle = client.add_room_event_handler(
            &parsed_room,
            move |ev: Raw<AnySyncStateEvent>, room: matrix_sdk::Room| {
                let tx_state = tx_state.clone();
                let room_id_owned = room_id_owned.clone();
                async move {
                    let is_call_member = serde_json::from_str::<serde_json::Value>(ev.json().get())
                        .ok()
                        .and_then(|v| {
                            v.get("type")
                                .and_then(|t| t.as_str())
                                .map(is_call_member_state_event_type)
                        })
                        .unwrap_or(false);
                    if !is_call_member {
                        return;
                    }
                    if let Ok(members) = collect_room_call_members(&room).await {
                        let _ = tx_state
                            .send_async(SignallingEvent::MembersSnapshot {
                                room_id: room_id_owned,
                                members,
                            })
                            .await;
                    }
                }
            },
        );

        let tx_keys = tx.clone();
        let keys_handle = client.add_event_handler(
            move |ev: Raw<AnyToDeviceEvent>, encryption_info: Option<EncryptionInfo>| {
                let tx_keys = tx_keys.clone();
                async move {
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(ev.json().get()) else {
                        return;
                    };
                    let ev_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if !is_encryption_keys_to_device_type(ev_type) {
                        return;
                    }
                    let sender = val
                        .get("sender")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_owned();

                    // Hard security rule: strictly reject unencrypted or device-spoofed call key payloads.
                    let Some(content_val) = val.get("content") else {
                        return;
                    };
                    let (mut payload, explicit_device_id) =
                        match EncryptionKeysPayload::parse_wire_json(content_val) {
                            Ok(parsed) => parsed,
                            Err(err) => {
                                let schema =
                                    crate::signalling::summarize_json_schema_sanitized(content_val);
                                tracing::warn!(
                                    sender = %sender,
                                    event_type = %ev_type,
                                    error = %err,
                                    payload_schema = %schema,
                                    "Malformed RTC encryption_keys payload"
                                );
                                return;
                            }
                        };

                    let resolved_device_id = match resolve_encrypted_to_device_sender(
                        &sender,
                        encryption_info.as_ref(),
                        explicit_device_id.as_deref(),
                    ) {
                        Ok(dev) => dev,
                        Err(reason) => {
                            tracing::warn!(
                                sender = %sender,
                                event_type = %ev_type,
                                reason,
                                "Rejected RTC encryption_keys to-device event"
                            );
                            return;
                        }
                    };
                    payload.device_id = resolved_device_id;
                    let key_indices: Vec<u8> = payload.keys.iter().map(|k| k.index).collect();
                    tracing::debug!(
                        sender = %sender,
                        device_id = %payload.device_id,
                        event_type = %ev_type,
                        room_id = ?payload.room_id,
                        ?key_indices,
                        "Received Olm-verified RTC encryption_keys to-device event"
                    );

                    let _ = tx_keys
                        .send_async(SignallingEvent::EncryptedCallKeysReceived {
                            sender_user_id: sender,
                            payload,
                        })
                        .await;
                }
            },
        );

        let client_for_cleanup = client.clone();
        let cleanup: Box<dyn FnOnce() + Send> = Box::new(move || {
            client_for_cleanup.remove_event_handler(state_handle);
            client_for_cleanup.remove_event_handler(keys_handle);
        });

        Ok(SignallingSubscription::new(rx, Some(cleanup)))
    }
}

/// Maps a Matrix room's [`EncryptionState`] to whether LiveKit call E2EE must be enabled.
///
/// Strictly fail-closed: only `EncryptionState::NotEncrypted` disables LiveKit E2EE; both
/// `Encrypted` and `Unknown` enforce E2EE so encrypted rooms are never downgraded to plaintext.
#[inline]
pub(crate) fn resolve_room_encryption_for_call(state: &EncryptionState) -> bool {
    !matches!(state, EncryptionState::NotEncrypted)
}

/// Validates an Olm-encrypted to-device event sender and resolves the sender's authoritative
/// `device_id`.
///
/// - Unencrypted events (`encryption_info == None`) are ALWAYS rejected.
/// - Mismatched Olm `sender` or missing Olm `sender_device` are ALWAYS rejected.
/// - When `explicit_payload_device_id` is `None` (omitted/`null` in JSON), returns the Olm-verified
///   `encryption_info.sender_device`.
/// - When `explicit_payload_device_id` is `Some(id)`, strictly verifies `id` via
///   [`validate_encrypted_to_device_sender`] so spoofed, empty, or padded IDs are always rejected.
fn resolve_encrypted_to_device_sender(
    event_sender: &str,
    encryption_info: Option<&EncryptionInfo>,
    explicit_payload_device_id: Option<&str>,
) -> Result<String, &'static str> {
    let Some(info) = encryption_info else {
        return Err("missing Olm encryption_info");
    };
    if event_sender.trim().is_empty() || info.sender.as_str() != event_sender {
        return Err("to-device sender does not match Olm sender");
    }
    let Some(actual_device) = info
        .sender_device
        .as_deref()
        .map(DeviceId::as_str)
        .filter(|d| !d.trim().is_empty() && d.trim() == *d)
    else {
        return Err("missing Olm sender_device");
    };
    if let Some(payload_device_id) = explicit_payload_device_id {
        validate_encrypted_to_device_sender(event_sender, Some(info), payload_device_id)?;
    }
    Ok(actual_device.to_owned())
}

fn validate_encrypted_to_device_sender(
    event_sender: &str,
    encryption_info: Option<&EncryptionInfo>,
    payload_device_id: &str,
) -> Result<(), &'static str> {
    let Some(info) = encryption_info else {
        return Err("missing Olm encryption_info");
    };
    if event_sender.trim().is_empty() || info.sender.as_str() != event_sender {
        return Err("to-device sender does not match Olm sender");
    }
    if payload_device_id.trim().is_empty() || payload_device_id.trim() != payload_device_id {
        return Err("invalid empty or padded payload device_id");
    }
    match info.sender_device.as_deref().map(DeviceId::as_str) {
        Some(actual_device) if actual_device == payload_device_id => Ok(()),
        Some(_) => Err("payload device_id does not match Olm sender_device"),
        None => Err("missing Olm sender_device"),
    }
}

fn resolve_preserved_created_ts(
    cache: &StdMutex<HashMap<(String, String, String), u64>>,
    room_id: &str,
    user_id: &str,
    device_id: &str,
    requested_created_ts_ms: Option<u64>,
) -> Option<u64> {
    let key = (room_id.to_owned(), user_id.to_owned(), device_id.to_owned());
    let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(&existing_ts) = guard.get(&key) {
        return Some(existing_ts);
    }
    if let Some(ts) = requested_created_ts_ms.filter(|&ts| ts > 0) {
        guard.insert(key, ts);
        return Some(ts);
    }
    requested_created_ts_ms
}

fn build_call_member_content(
    device_id: OwnedDeviceId,
    foci_preferred: Vec<LivekitFocusSpec>,
    created_ts_ms: Option<u64>,
    expires_ms: u64,
) -> CallMemberEventContent {
    let ruma_foci: Vec<Focus> = foci_preferred
        .into_iter()
        .map(|f| {
            #[allow(deprecated)]
            {
                let mut lk = LivekitFocus::with_service_url(f.service_url);
                lk.alias = Some(f.alias);
                Focus::LegacyLivekit(lk)
            }
        })
        .collect();

    let created_ts = created_ts_ms.and_then(|ms| {
        matrix_sdk::ruma::MilliSecondsSinceUnixEpoch::from_system_time(
            UNIX_EPOCH + Duration::from_millis(ms),
        )
    });

    CallMemberEventContent::new(
        Application::Call(CallApplicationContent::new(
            ROOM_CALL_ID.to_owned(),
            CallScope::Room,
        )),
        device_id,
        ActiveFocus::Livekit(ActiveLivekitFocus::new()),
        ruma_foci,
        created_ts,
        Some(Duration::from_millis(expires_ms)),
    )
}

async fn collect_room_call_members(
    room: &matrix_sdk::Room,
) -> Result<Vec<CallMemberRecord>, RtcError> {
    let raw_primary_events = room
        .get_state_events(StateEventType::from(CALL_MEMBER_EVENT_TYPE))
        .await
        .map_err(|e| RtcError::Signalling(format!("failed reading call.member state: {e}")))?;

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    let mut out = Vec::new();
    let mut seen_keys: HashSet<(String, String, String)> = HashSet::new();

    collect_raw_call_member_events(&raw_primary_events, now_ms, &mut seen_keys, &mut out);

    for alias_type in [
        CALL_MEMBER_STABLE_EVENT_TYPE,
        RTC_MEMBER_EVENT_TYPE,
        MSC4143_RTC_MEMBER_EVENT_TYPE,
    ] {
        if let Ok(raw_alias_events) = room
            .get_state_events(StateEventType::from(alias_type))
            .await
        {
            collect_raw_call_member_events(&raw_alias_events, now_ms, &mut seen_keys, &mut out);
        }
    }

    tracing::debug!(
        room_id = %room.room_id(),
        active_member_count = out.len(),
        "Collected active MatrixRTC call memberships from room state"
    );
    Ok(out)
}

fn collect_raw_call_member_events(
    raw_events: &[RawAnySyncOrStrippedState],
    now_ms: u64,
    seen_keys: &mut HashSet<(String, String, String)>,
    out: &mut Vec<CallMemberRecord>,
) {
    for raw_ev in raw_events {
        let RawAnySyncOrStrippedState::Sync(raw) = raw_ev else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(raw.json().get()) else {
            continue;
        };
        let Some(sender) = val.get("sender").and_then(|v| v.as_str()) else {
            continue;
        };
        let state_key = val.get("state_key").and_then(|v| v.as_str()).unwrap_or("");
        let origin_ts_ms = val
            .get("origin_server_ts")
            .and_then(json_u64_lenient)
            .unwrap_or(0);
        let Some(content_val) = val.get("content") else {
            continue;
        };
        parse_call_member_state_event_json(
            sender,
            state_key,
            origin_ts_ms,
            content_val,
            now_ms,
            seen_keys,
            out,
        );
    }
}

fn json_u64_lenient(val: &serde_json::Value) -> Option<u64> {
    if let Some(u) = val.as_u64() {
        return Some(u);
    }
    let f = val.as_f64()?;
    if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= (u64::MAX as f64) {
        Some(f as u64)
    } else {
        None
    }
}

fn is_room_call_membership_entry(entry: &serde_json::Map<String, serde_json::Value>) -> bool {
    if let Some(slot_id) = entry.get("slot_id").and_then(|v| v.as_str()) {
        return slot_id.eq_ignore_ascii_case(DEFAULT_MATRIX_RTC_SLOT_ID);
    }
    let Some(app) = entry.get("application").and_then(|v| v.as_str()) else {
        return false;
    };
    if app != "m.call" {
        return false;
    }
    match entry.get("scope").and_then(|v| v.as_str()) {
        Some("m.room") => true,
        Some(_) => false,
        None => match entry.get("call_id").and_then(|v| v.as_str()) {
            None | Some(ROOM_CALL_ID) => true,
            Some(other) => other.eq_ignore_ascii_case(DEFAULT_MATRIX_RTC_SLOT_ID),
        },
    }
}

fn extract_livekit_foci_from_json(
    entry: &serde_json::Map<String, serde_json::Value>,
) -> Vec<LivekitFocusSpec> {
    let mut foci = Vec::new();
    for field in ["foci_preferred", "foci_active", "rtc_transports"] {
        let Some(arr) = entry.get(field).and_then(|v| v.as_array()) else {
            continue;
        };
        for item in arr {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let focus_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if !matches!(
                focus_type,
                "livekit" | "m.livekit" | "livekit_multi_sfu" | "m.livekit_multi_sfu"
            ) {
                continue;
            }
            let candidate_url = obj
                .get("livekit_service_url")
                .and_then(|v| v.as_str())
                .or_else(|| obj.get("url").and_then(|v| v.as_str()));
            if let Some(raw_url) = candidate_url.filter(|u| is_valid_livekit_service_url(u)) {
                let alias = obj
                    .get("livekit_alias")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                let spec = LivekitFocusSpec {
                    alias,
                    service_url: raw_url.trim().to_owned(),
                };
                if !foci.contains(&spec) {
                    foci.push(spec);
                }
            }
        }
    }
    foci
}

fn parse_call_member_entry_json(
    sender: &str,
    state_key: &str,
    origin_ts_ms: u64,
    entry: &serde_json::Map<String, serde_json::Value>,
    now_ms: u64,
    seen_keys: &mut HashSet<(String, String, String)>,
    out: &mut Vec<CallMemberRecord>,
) {
    if !is_room_call_membership_entry(entry) {
        return;
    }

    let device_id = entry
        .get("device_id")
        .and_then(|v| v.as_str())
        .filter(|d| !d.trim().is_empty() && d.trim() == *d)
        .map(str::to_owned)
        .or_else(|| {
            entry
                .get("member")
                .and_then(|m| {
                    m.get("claimed_device_id")
                        .or_else(|| m.get("device_id"))
                        .and_then(|v| v.as_str())
                })
                .filter(|d| !d.trim().is_empty() && d.trim() == *d)
                .map(str::to_owned)
        })
        .or_else(|| parse_call_member_state_key_device_id(sender, state_key));

    let Some(device_id) = device_id else {
        return;
    };

    let client_created_ts_ms = entry.get("created_ts").and_then(json_u64_lenient);
    let created_ts_ms = resolve_authoritative_member_created_ts(origin_ts_ms, client_created_ts_ms);
    let raw_expires_ms = if let Some(exp) = entry.get("expires").and_then(json_u64_lenient) {
        exp
    } else if let Some(exp_ts) = entry.get("expires_ts").and_then(json_u64_lenient) {
        let expiry_base_ms = match (origin_ts_ms, client_created_ts_ms) {
            (o, Some(c)) if o > 0 && c > 0 => c.min(o),
            (o, _) if o > 0 => o,
            (_, Some(c)) => c,
            _ => 0,
        };
        exp_ts.saturating_sub(expiry_base_ms)
    } else {
        DEFAULT_CALL_MEMBER_EXPIRES_MS
    };
    let expires_at_ms =
        compute_call_member_expires_at_ms(origin_ts_ms, client_created_ts_ms, raw_expires_ms);
    if now_ms > expires_at_ms {
        return;
    }
    let expires_ms = expires_at_ms.saturating_sub(created_ts_ms);

    let foci = extract_livekit_foci_from_json(entry);
    let dedup_key = (sender.to_owned(), device_id.clone(), state_key.to_owned());
    if seen_keys.insert(dedup_key) {
        out.push(CallMemberRecord {
            user_id: sender.to_owned(),
            device_id,
            state_key: state_key.to_owned(),
            created_ts_ms,
            expires_ms,
            foci_preferred: foci,
        });
    }
}

/// Parses both legacy `memberships` arrays and MSC4143 per-device `m.call.member` / `m.rtc.member`
/// state-event `content` objects (including events omitting `expires`, `scope`, or `focus_active`
/// that Ruma's untagged `CallMemberEventContent` would otherwise silently coerce to `Empty`).
pub(crate) fn parse_call_member_state_event_json(
    sender: &str,
    state_key: &str,
    origin_ts_ms: u64,
    content: &serde_json::Value,
    now_ms: u64,
    seen_keys: &mut HashSet<(String, String, String)>,
    out: &mut Vec<CallMemberRecord>,
) {
    let Some(obj) = content.as_object() else {
        return;
    };
    if obj.is_empty() {
        return;
    }
    if let Some(memberships) = obj.get("memberships").and_then(|v| v.as_array()) {
        for item in memberships {
            if let Some(entry) = item.as_object() {
                parse_call_member_entry_json(
                    sender,
                    state_key,
                    origin_ts_ms,
                    entry,
                    now_ms,
                    seen_keys,
                    out,
                );
            }
        }
        return;
    }
    parse_call_member_entry_json(sender, state_key, origin_ts_ms, obj, now_ms, seen_keys, out);
}

#[cfg(test)]
fn push_active_call_memberships(
    sender: &str,
    state_key: &str,
    origin_ts_ms: u64,
    content: &CallMemberEventContent,
    now_ms: u64,
    seen_keys: &mut HashSet<(String, String, String)>,
    out: &mut Vec<CallMemberRecord>,
) {
    for m in content.memberships() {
        if !m.is_room_call() {
            continue;
        }
        let client_created_ts_ms = m.created_ts().map(|t| u64::from(t.0));
        let created_ts_ms =
            resolve_authoritative_member_created_ts(origin_ts_ms, client_created_ts_ms);
        let raw_expires_ms = match m {
            MembershipData::Legacy(data) => {
                u64::try_from(data.expires.as_millis()).unwrap_or(14_400_000)
            }
            MembershipData::Session(data) => {
                u64::try_from(data.expires.as_millis()).unwrap_or(14_400_000)
            }
            #[allow(unreachable_patterns)]
            _ => 14_400_000,
        };
        let expires_at_ms =
            compute_call_member_expires_at_ms(origin_ts_ms, client_created_ts_ms, raw_expires_ms);
        if now_ms > expires_at_ms {
            continue;
        }
        let expires_ms = expires_at_ms.saturating_sub(created_ts_ms);

        let mut foci = Vec::new();
        for focus in m.foci_preferred() {
            #[allow(deprecated, unreachable_patterns)]
            let lk = match focus {
                Focus::Livekit(lk) | Focus::LegacyLivekit(lk) => lk,
                _ => continue,
            };
            #[allow(deprecated)]
            let candidate_url = lk.service_url.as_deref().or(lk.url.as_deref());
            if let Some(raw_url) = candidate_url.filter(|u| is_valid_livekit_service_url(u)) {
                #[allow(deprecated)]
                let alias = lk.alias.clone().unwrap_or_default();
                foci.push(LivekitFocusSpec {
                    alias,
                    service_url: raw_url.trim().to_owned(),
                });
            }
        }

        let device_id = m.device_id().to_string();
        let dedup_key = (sender.to_owned(), device_id.clone(), state_key.to_owned());
        if seen_keys.insert(dedup_key) {
            out.push(CallMemberRecord {
                user_id: sender.to_owned(),
                device_id,
                state_key: state_key.to_owned(),
                created_ts_ms,
                expires_ms,
                foci_preferred: foci,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msc4140_schedule_body_uses_delay_ms_and_state_key() {
        let body = Msc4140DelayedEventBody {
            delay_ms: 12_000,
            state_key: Some("_@alice:localhost:8008_DEV1_m.call".to_owned()),
            content: serde_json::json!({}),
        };
        let val = serde_json::to_value(&body).expect("serialize");
        assert_eq!(val["delay_ms"], serde_json::json!(12_000));
        assert!(val.get("delay").is_none());
        assert_eq!(
            val["state_key"],
            serde_json::json!("_@alice:localhost:8008_DEV1_m.call")
        );
        assert_eq!(val["content"], serde_json::json!({}));
    }

    #[test]
    fn msc4140_urls_encode_paths_cleanly() {
        let sched = build_msc4140_schedule_url(
            "http://localhost:8008/",
            "!room:localhost:8008",
            CALL_MEMBER_EVENT_TYPE,
            "txn123",
        )
        .expect("schedule url");
        assert_eq!(
            sched.as_str(),
            "http://localhost:8008/_matrix/client/unstable/org.matrix.msc4140/rooms/!room:localhost:8008/delayed_event/org.matrix.msc3401.call.member/txn123"
        );

        let restart = build_msc4140_update_url("http://localhost:8008", "delay/id+1", "restart")
            .expect("restart url");
        assert_eq!(
            restart.as_str(),
            "http://localhost:8008/_matrix/client/unstable/org.matrix.msc4140/delayed_events/delay%2Fid+1/restart"
        );

        let list = build_msc4140_list_url("http://localhost:8008/").expect("list url");
        assert_eq!(
            list.as_str(),
            "http://localhost:8008/_matrix/client/unstable/org.matrix.msc4140/delayed_events"
        );

        let v1_sched = build_msc4140_v1_schedule_url(
            "https://matrix.example.org/",
            "!room:example.org",
            CALL_MEMBER_EVENT_TYPE,
            "_@alice:example.org_DEV1_m.call",
            15_000,
        )
        .expect("v1 schedule url");
        assert_eq!(
            v1_sched.as_str(),
            "https://matrix.example.org/_matrix/client/v3/rooms/!room:example.org/state/org.matrix.msc3401.call.member/_@alice:example.org_DEV1_m.call?org.matrix.msc4140.delay=15000"
        );

        let v1_update = build_msc4140_v1_update_url("https://matrix.example.org", "delay/id+1")
            .expect("v1 update url");
        assert_eq!(
            v1_update.as_str(),
            "https://matrix.example.org/_matrix/client/unstable/org.matrix.msc4140/delayed_events/delay%2Fid+1"
        );

        let restart_body = serde_json::to_value(Msc4140UpdateBody {
            action: "restart".to_owned(),
        })
        .expect("serialize restart body");
        assert_eq!(restart_body, serde_json::json!({ "action": "restart" }));

        let cancel_body = serde_json::to_value(Msc4140UpdateBody {
            action: "cancel".to_owned(),
        })
        .expect("serialize cancel body");
        assert_eq!(cancel_body, serde_json::json!({ "action": "cancel" }));

        assert!(is_msc4140_unsupported_response(
            404,
            r#"{"errcode":"M_UNRECOGNIZED"}"#
        ));
        assert!(is_msc4140_unsupported_response(
            400,
            r#"{"errcode":"M_UNSUPPORTED_ROOM_VERSION"}"#
        ));
    }

    #[test]
    fn msc4140_stale_leave_selection_filters_pending_matching_entries() {
        let response: Msc4140DelayedEventsResponse = serde_json::from_str(
            r#"{
                "delayed_events": [
                    {
                        "delay_id": "match-pending",
                        "room_id": "!room:localhost:8008",
                        "type": "org.matrix.msc3401.call.member",
                        "state_key": "_@alice:localhost:8008_ADEV_m.call",
                        "delay": 8000,
                        "running_since": 1000
                    },
                    {
                        "delay_id": "match-finalised",
                        "room_id": "!room:localhost:8008",
                        "type": "m.call.member",
                        "state_key": "_@alice:localhost:8008_ADEV_m.call",
                        "delay": 8000,
                        "running_since": 1000,
                        "finalised_ts": 2000
                    },
                    {
                        "delay_id": "match-null-finalised",
                        "room_id": "!room:localhost:8008",
                        "type": "m.call.member",
                        "state_key": "_@alice:localhost:8008_ADEV_m.call",
                        "delay": 8000,
                        "running_since": 1000,
                        "finalised_ts": null
                    },
                    {
                        "delay_id": "other-room",
                        "room_id": "!other:localhost:8008",
                        "type": "org.matrix.msc3401.call.member",
                        "state_key": "_@alice:localhost:8008_ADEV_m.call",
                        "delay": 8000,
                        "running_since": 1000
                    },
                    {
                        "delay_id": "other-state-key",
                        "room_id": "!room:localhost:8008",
                        "type": "org.matrix.msc3401.call.member",
                        "state_key": "_@alice:localhost:8008_OTHER_m.call",
                        "delay": 8000,
                        "running_since": 1000
                    },
                    {
                        "delay_id": "other-type",
                        "room_id": "!room:localhost:8008",
                        "type": "m.room.message",
                        "state_key": "_@alice:localhost:8008_ADEV_m.call",
                        "delay": 8000,
                        "running_since": 1000
                    }
                ]
            }"#,
        )
        .expect("parse delayed events");

        let ids = select_stale_delayed_leave_ids(
            &response,
            "!room:localhost:8008",
            "_@alice:localhost:8008_ADEV_m.call",
        );
        assert_eq!(
            ids,
            vec![
                "match-pending".to_owned(),
                "match-null-finalised".to_owned()
            ]
        );
    }

    #[tokio::test]
    async fn well_known_discovery_takes_precedence_over_rtc_transports_and_caches() {
        let cache: StdMutex<HashMap<String, Vec<LivekitFocusSpec>>> = StdMutex::new(HashMap::new());
        let mut probed_stages = Vec::new();

        let foci = discover_livekit_foci_with_cache(
            &cache,
            "matrix.org|https://matrix-client.matrix.org",
            |stage| {
                probed_stages.push(stage);
                async move {
                    match stage {
                        FocusDiscoveryStage::WellKnownClient => vec![LivekitFocusSpec {
                            alias: String::new(),
                            service_url: "https://livekit-jwt.call.matrix.org".to_owned(),
                        }],
                        _ => vec![LivekitFocusSpec {
                            alias: String::new(),
                            service_url: "https://should-not-be-probed.example".to_owned(),
                        }],
                    }
                }
            },
        )
        .await
        .expect("well-known should resolve");

        assert_eq!(
            foci,
            vec![LivekitFocusSpec {
                alias: String::new(),
                service_url: "https://livekit-jwt.call.matrix.org".to_owned(),
            }]
        );
        // Critical: RtcTransportsV1 and RtcTransportsMsc4143Unstable must NOT be probed!
        assert_eq!(probed_stages, vec![FocusDiscoveryStage::WellKnownClient]);

        // Second Join Call for the same homeserver hits the in-memory cache with zero probes.
        let mut second_probes = Vec::new();
        let cached = discover_livekit_foci_with_cache(
            &cache,
            "matrix.org|https://matrix-client.matrix.org",
            |stage| {
                second_probes.push(stage);
                async { Vec::new() }
            },
        )
        .await
        .expect("cached focus");
        assert_eq!(cached, foci);
        assert!(second_probes.is_empty());
    }

    #[tokio::test]
    async fn discovery_falls_back_to_rtc_transports_only_when_well_known_empty() {
        let cache: StdMutex<HashMap<String, Vec<LivekitFocusSpec>>> = StdMutex::new(HashMap::new());
        let mut probed_stages = Vec::new();

        let foci = discover_livekit_foci_with_cache(
            &cache,
            "localhost:8008|http://localhost:8008",
            |stage| {
                probed_stages.push(stage);
                async move {
                    match stage {
                        FocusDiscoveryStage::RtcTransportsMsc4143Unstable => {
                            vec![LivekitFocusSpec {
                                alias: String::new(),
                                service_url: "http://localhost:8080".to_owned(),
                            }]
                        }
                        _ => Vec::new(),
                    }
                }
            },
        )
        .await
        .expect("unstable rtc/transports fallback");

        assert_eq!(foci[0].service_url, "http://localhost:8080");
        assert_eq!(
            probed_stages,
            vec![
                FocusDiscoveryStage::WellKnownClient,
                FocusDiscoveryStage::SdkCachedWellKnown,
                FocusDiscoveryStage::RtcTransportsV1,
                FocusDiscoveryStage::RtcTransportsMsc4143Unstable,
            ]
        );
    }

    #[test]
    fn call_member_content_serializes_livekit_focus_active_and_foci_preferred() {
        let content = build_call_member_content(
            OwnedDeviceId::from("DEV1"),
            vec![LivekitFocusSpec {
                alias: "!room:matrix.org".to_owned(),
                service_url: "https://livekit-jwt.call.matrix.org".to_owned(),
            }],
            Some(1_733_130_000_000),
            14_400_000,
        );
        let json = serde_json::to_value(&content).expect("serialize m.call.member");
        assert_eq!(json["application"], "m.call");
        assert_eq!(json["call_id"], "");
        assert_eq!(json["scope"], "m.room");
        assert_eq!(json["device_id"], "DEV1");
        assert_eq!(json["focus_active"]["type"], "livekit");
        assert_eq!(json["focus_active"]["focus_selection"], "oldest_membership");
        assert_eq!(json["foci_preferred"][0]["type"], "livekit");
        assert_eq!(
            json["foci_preferred"][0]["livekit_alias"],
            "!room:matrix.org"
        );
        assert_eq!(
            json["foci_preferred"][0]["livekit_service_url"],
            "https://livekit-jwt.call.matrix.org"
        );
    }

    #[test]
    fn to_device_sender_validation_rejects_unencrypted_missing_or_spoofed_device_id() {
        use matrix_sdk::deserialized_responses::{AlgorithmInfo, VerificationState};

        let alice = UserId::parse("@alice:matrix.org").expect("alice");
        let valid_info = EncryptionInfo {
            sender: alice.clone(),
            sender_device: Some(OwnedDeviceId::from("ALICE_DEV")),
            forwarder: None,
            algorithm_info: AlgorithmInfo::OlmV1Curve25519AesSha2 {
                curve25519_public_key_base64: "abc".to_owned(),
            },
            verification_state: VerificationState::Verified,
        };

        assert!(validate_encrypted_to_device_sender(
            "@alice:matrix.org",
            Some(&valid_info),
            "ALICE_DEV"
        )
        .is_ok());

        // Missing EncryptionInfo (unencrypted) -> rejected.
        assert!(
            validate_encrypted_to_device_sender("@alice:matrix.org", None, "ALICE_DEV").is_err()
        );

        // Spoofed device_id != Olm sender_device -> rejected.
        assert!(validate_encrypted_to_device_sender(
            "@alice:matrix.org",
            Some(&valid_info),
            "SPOOFED_DEV"
        )
        .is_err());

        // Missing Olm sender_device -> rejected.
        let mut missing_dev = valid_info.clone();
        missing_dev.sender_device = None;
        assert!(validate_encrypted_to_device_sender(
            "@alice:matrix.org",
            Some(&missing_dev),
            "ALICE_DEV"
        )
        .is_err());

        // Mismatched sender -> rejected.
        assert!(validate_encrypted_to_device_sender(
            "@mallory:matrix.org",
            Some(&valid_info),
            "ALICE_DEV"
        )
        .is_err());

        // Empty device_id -> rejected.
        assert!(
            validate_encrypted_to_device_sender("@alice:matrix.org", Some(&valid_info), "")
                .is_err()
        );
    }

    #[test]
    fn push_active_call_memberships_prefers_origin_ts_and_strips_non_loopback_http_focus() {
        let now_ms = 1_733_130_010_000;
        let origin_ts_ms = 1_733_130_005_000;
        let content = build_call_member_content(
            OwnedDeviceId::from("MDEV"),
            vec![
                LivekitFocusSpec {
                    alias: "!r:matrix.org".to_owned(),
                    service_url: "http://evil-plaintext.example:8080".to_owned(),
                },
                LivekitFocusSpec {
                    alias: "!r:matrix.org".to_owned(),
                    service_url: "https://livekit-jwt.call.matrix.org".to_owned(),
                },
            ],
            Some(1), // forged client created_ts = 1 ms
            60_000,
        );

        let mut seen = HashSet::new();
        let mut out = Vec::new();
        push_active_call_memberships(
            "@mallory:matrix.org",
            "_@mallory:matrix.org_MDEV_m.call",
            origin_ts_ms,
            &content,
            now_ms,
            &mut seen,
            &mut out,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].created_ts_ms, origin_ts_ms);
        assert_eq!(out[0].foci_preferred.len(), 1);
        assert_eq!(
            out[0].foci_preferred[0].service_url,
            "https://livekit-jwt.call.matrix.org"
        );
    }

    #[test]
    fn preserved_created_ts_stays_fixed_across_renewals_and_resets_on_clear() {
        let cache: StdMutex<HashMap<(String, String, String), u64>> = StdMutex::new(HashMap::new());
        let initial_ts = 1_733_130_000_000u64;
        let renewal_ts = initial_ts + 3_600_000;

        assert_eq!(
            resolve_preserved_created_ts(&cache, "!room:hs", "@alice:hs", "DEV1", Some(initial_ts)),
            Some(initial_ts)
        );
        assert_eq!(
            resolve_preserved_created_ts(&cache, "!room:hs", "@alice:hs", "DEV1", Some(renewal_ts)),
            Some(initial_ts)
        );

        cache.lock().unwrap().remove(&(
            "!room:hs".to_owned(),
            "@alice:hs".to_owned(),
            "DEV1".to_owned(),
        ));
        let rejoin_ts = initial_ts + 7_200_000;
        assert_eq!(
            resolve_preserved_created_ts(&cache, "!room:hs", "@alice:hs", "DEV1", Some(rejoin_ts)),
            Some(rejoin_ts)
        );
    }

    #[test]
    fn resolve_encrypted_to_device_sender_derives_omitted_device_and_rejects_unencrypted_or_spoofed(
    ) {
        use matrix_sdk::deserialized_responses::{AlgorithmInfo, VerificationState};

        let alice = UserId::parse("@alice:matrix.org").expect("alice");
        let valid_info = EncryptionInfo {
            sender: alice,
            sender_device: Some(OwnedDeviceId::from("ALICE_DEV")),
            forwarder: None,
            algorithm_info: AlgorithmInfo::OlmV1Curve25519AesSha2 {
                curve25519_public_key_base64: "abc".to_owned(),
            },
            verification_state: VerificationState::Verified,
        };

        // Omitted device_id in JSON -> derived from Olm-verified `sender_device`.
        assert_eq!(
            resolve_encrypted_to_device_sender("@alice:matrix.org", Some(&valid_info), None),
            Ok("ALICE_DEV".to_owned())
        );

        // Matching explicit device_id -> accepted.
        assert_eq!(
            resolve_encrypted_to_device_sender(
                "@alice:matrix.org",
                Some(&valid_info),
                Some("ALICE_DEV")
            ),
            Ok("ALICE_DEV".to_owned())
        );

        // Unencrypted event even when device_id is omitted -> strictly rejected!
        assert!(resolve_encrypted_to_device_sender("@alice:matrix.org", None, None).is_err());

        // Explicit spoofed device_id -> strictly rejected!
        assert!(resolve_encrypted_to_device_sender(
            "@alice:matrix.org",
            Some(&valid_info),
            Some("SPOOFED_DEV")
        )
        .is_err());

        // Explicit empty device_id -> strictly rejected!
        assert!(resolve_encrypted_to_device_sender(
            "@alice:matrix.org",
            Some(&valid_info),
            Some("")
        )
        .is_err());
    }

    #[test]
    fn room_encryption_resolution_is_fail_closed_for_encrypted_and_unknown_rooms() {
        assert!(resolve_room_encryption_for_call(
            &EncryptionState::Encrypted
        ));
        assert!(resolve_room_encryption_for_call(&EncryptionState::Unknown));
        assert!(!resolve_room_encryption_for_call(
            &EncryptionState::NotEncrypted
        ));
    }

    #[test]
    fn parse_call_member_state_event_json_supports_msc4143_variants_and_outbound_parity() {
        let now_ms = 1_765_870_300_000u64;
        let origin_ts_ms = now_ms - 5_000;

        // 1. Outbound `build_call_member_content` round-trips cleanly through our JSON parser.
        let outbound = build_call_member_content(
            OwnedDeviceId::from("bzkkkyEsqF"),
            vec![LivekitFocusSpec {
                alias: "!enc:localhost".to_owned(),
                service_url: "http://127.0.0.1:8088".to_owned(),
            }],
            Some(origin_ts_ms),
            14_400_000,
        );
        let outbound_val = serde_json::to_value(&outbound).expect("serialize outbound call.member");
        assert_eq!(outbound_val["application"], "m.call");
        assert_eq!(outbound_val["scope"], "m.room");
        assert_eq!(outbound_val["call_id"], "");
        assert_eq!(outbound_val["device_id"], "bzkkkyEsqF");
        assert_eq!(outbound_val["focus_active"]["type"], "livekit");

        let mut seen = HashSet::new();
        let mut out = Vec::new();
        parse_call_member_state_event_json(
            "@alice:localhost",
            "_@alice:localhost_bzkkkyEsqF_m.call",
            origin_ts_ms,
            &outbound_val,
            now_ms,
            &mut seen,
            &mut out,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].user_id, "@alice:localhost");
        assert_eq!(out[0].device_id, "bzkkkyEsqF");
        assert_eq!(out[0].foci_preferred.len(), 1);
        assert_eq!(
            out[0].foci_preferred[0].service_url,
            "http://127.0.0.1:8088"
        );

        // 2. MSC4143 per-device event omitting `expires` (which Ruma's untagged
        //    `CallMemberEventContent` silently coerces to `Empty`!).
        let msc4143_no_expires = serde_json::json!({
            "application": "m.call",
            "call_id": "",
            "scope": "m.room",
            "device_id": "LTf4g1Mn1I",
            "focus_active": {
                "type": "livekit",
                "focus_selection": "oldest_membership"
            },
            "foci_preferred": [
                {
                    "type": "livekit",
                    "livekit_alias": "!enc:localhost",
                    "livekit_service_url": "http://127.0.0.1:8088"
                }
            ]
        });
        assert!(
            matches!(
                serde_json::from_value::<CallMemberEventContent>(msc4143_no_expires.clone())
                    .expect("Ruma silently parses missing expires as Empty"),
                CallMemberEventContent::Empty(_)
            ),
            "regression precondition: Ruma untagged enum drops MSC4143 events omitting `expires`"
        );
        parse_call_member_state_event_json(
            "@bob:localhost",
            "_@bob:localhost_LTf4g1Mn1I_m.call",
            origin_ts_ms,
            &msc4143_no_expires,
            now_ms,
            &mut seen,
            &mut out,
        );
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].user_id, "@bob:localhost");
        assert_eq!(out[1].device_id, "LTf4g1Mn1I");
        assert_eq!(
            out[1].foci_preferred[0].service_url,
            "http://127.0.0.1:8088"
        );

        // 3. MSC4143 `m.rtc.member` style event with `slot_id`, nested `member.claimed_device_id`,
        //    and `rtc_transports` (stripping non-loopback plaintext HTTP).
        let rtc_member = serde_json::json!({
            "slot_id": "m.call#ROOM",
            "member": {
                "id": "@carol:matrix.org:CDEV99",
                "claimed_device_id": "CDEV99"
            },
            "rtc_transports": [
                {
                    "type": "livekit_multi_sfu",
                    "livekit_alias": "!enc:matrix.org",
                    "livekit_service_url": "http://evil-plaintext.example:8080"
                },
                {
                    "type": "livekit_multi_sfu",
                    "livekit_alias": "!enc:matrix.org",
                    "livekit_service_url": "https://jwt.call.matrix.org"
                }
            ]
        });
        parse_call_member_state_event_json(
            "@carol:matrix.org",
            "_@carol:matrix.org_CDEV99_m.call",
            origin_ts_ms,
            &rtc_member,
            now_ms,
            &mut seen,
            &mut out,
        );
        assert_eq!(out.len(), 3);
        assert_eq!(out[2].device_id, "CDEV99");
        assert_eq!(out[2].foci_preferred.len(), 1);
        assert_eq!(
            out[2].foci_preferred[0].service_url,
            "https://jwt.call.matrix.org"
        );

        // 4. Per-device event omitting `device_id` falls back cleanly to MSC4143 `state_key`.
        let state_key_dev_only = serde_json::json!({
            "application": "m.call",
            "call_id": ""
        });
        parse_call_member_state_event_json(
            "@dave:localhost",
            "_@dave:localhost_DDEV42_m.call",
            origin_ts_ms,
            &state_key_dev_only,
            now_ms,
            &mut seen,
            &mut out,
        );
        assert_eq!(out.len(), 4);
        assert_eq!(out[3].device_id, "DDEV42");

        // 5. Legacy `memberships` array + empty leave events `{}` / `{ "leave_reason": ... }`.
        let legacy = serde_json::json!({
            "memberships": [
                {
                    "application": "m.call",
                    "call_id": "",
                    "scope": "m.room",
                    "device_id": "LDEV1",
                    "expires": 60_000,
                    "foci_active": [
                        {
                            "type": "livekit",
                            "livekit_alias": "!enc:localhost",
                            "livekit_service_url": "http://127.0.0.1:8088"
                        }
                    ]
                }
            ]
        });
        parse_call_member_state_event_json(
            "@erin:localhost",
            "@erin:localhost",
            origin_ts_ms,
            &legacy,
            now_ms,
            &mut seen,
            &mut out,
        );
        assert_eq!(out.len(), 5);
        assert_eq!(out[4].device_id, "LDEV1");

        // Empty / leave events must produce zero additional members.
        parse_call_member_state_event_json(
            "@frank:localhost",
            "_@frank:localhost_FDEV_m.call",
            origin_ts_ms,
            &serde_json::json!({}),
            now_ms,
            &mut seen,
            &mut out,
        );
        parse_call_member_state_event_json(
            "@frank:localhost",
            "_@frank:localhost_FDEV_m.call",
            origin_ts_ms,
            &serde_json::json!({ "leave_reason": "m.lost_connection" }),
            now_ms,
            &mut seen,
            &mut out,
        );
        assert_eq!(out.len(), 5);

        // Event type recognition includes legacy, stable, and MSC4143 types.
        assert!(is_call_member_state_event_type(
            "org.matrix.msc3401.call.member"
        ));
        assert!(is_call_member_state_event_type("m.call.member"));
        assert!(is_call_member_state_event_type("m.rtc.member"));
        assert!(is_call_member_state_event_type(
            "org.matrix.msc4143.rtc.member"
        ));
        assert!(!is_call_member_state_event_type("m.room.member"));
    }

    #[test]
    fn call_member_cumulative_renewal_non_dedup_and_clock_skew_expiry_bounds() {
        let cache: StdMutex<HashMap<(String, String, String), u64>> = StdMutex::new(HashMap::new());
        let t0 = 1_770_000_000_000u64;
        let ttl = FALLBACK_CALL_MEMBER_TTL_MS;
        let focus = vec![LivekitFocusSpec {
            alias: "!room:matrix.org".to_owned(),
            service_url: "https://livekit-jwt.call.matrix.org".to_owned(),
        }];

        // 1. Consecutive 60 s renewals keep `created_ts` constant while strictly increasing
        //    `content.expires`, so serialized JSON differs on every PUT (no Synapse dedup).
        let mut prev_json: Option<String> = None;
        let mut prev_expires = 0u64;
        for step in 0..=3u64 {
            let renewal_now = t0 + step * 60_000;
            let cumulative_expires = renewal_now.saturating_sub(t0).saturating_add(ttl).max(ttl);
            let preserved = resolve_preserved_created_ts(
                &cache,
                "!room:matrix.org",
                "@alice:matrix.org",
                "DEV1",
                Some(t0),
            );
            assert_eq!(preserved, Some(t0));
            let content = build_call_member_content(
                OwnedDeviceId::from("DEV1"),
                focus.clone(),
                preserved,
                cumulative_expires,
            );
            let val = serde_json::to_value(&content).expect("serialize renewal");
            assert_eq!(val["created_ts"], t0);
            let exp = val["expires"].as_u64().expect("expires u64");
            assert!(
                exp > prev_expires,
                "expires must strictly increase across renewals: prev={prev_expires}, cur={exp}"
            );
            let serialized = serde_json::to_string(&val).expect("json string");
            if let Some(prev) = &prev_json {
                assert_ne!(
                    prev, &serialized,
                    "serialized call.member JSON must differ across renewals to prevent Synapse dedup"
                );
            }
            prev_expires = exp;
            prev_json = Some(serialized);
        }

        // 2. Renewed at t = 180 s (expires = 300 s): live at t = 250 s, live at t = 300 s,
        //    expired at t = 300_001 ms (exact last_renewal + 120 s).
        let renewed_180s = serde_json::json!({
            "application": "m.call",
            "scope": "m.room",
            "call_id": "",
            "device_id": "DEV1",
            "created_ts": t0,
            "expires": 300_000u64
        });
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        parse_call_member_state_event_json(
            "@alice:matrix.org",
            "_@alice:matrix.org_DEV1_m.call",
            t0 + 180_000,
            &renewed_180s,
            t0 + 250_000,
            &mut seen,
            &mut out,
        );
        assert_eq!(out.len(), 1, "renewed member must stay live at t = 250 s");
        assert!(!out[0].is_expired(t0 + 300_000));
        assert!(out[0].is_expired(t0 + 300_001));

        // 3. After a 1-hour call (last_renewal = t0 + 3_600_000, expires = 3_720_000):
        //    live at last_renewal + 120 s, expired at exact last_renewal + 120_001 ms.
        let last_renewal_1h = t0 + 3_600_000;
        let renewed_1h = serde_json::json!({
            "application": "m.call",
            "scope": "m.room",
            "call_id": "",
            "device_id": "DEV1",
            "created_ts": t0,
            "expires": 3_720_000u64
        });
        seen.clear();
        out.clear();
        parse_call_member_state_event_json(
            "@alice:matrix.org",
            "_@alice:matrix.org_DEV1_m.call",
            last_renewal_1h,
            &renewed_1h,
            last_renewal_1h + 120_000,
            &mut seen,
            &mut out,
        );
        assert_eq!(out.len(), 1, "1h renewed member must be live at +120 s");
        seen.clear();
        out.clear();
        parse_call_member_state_event_json(
            "@alice:matrix.org",
            "_@alice:matrix.org_DEV1_m.call",
            last_renewal_1h,
            &renewed_1h,
            last_renewal_1h + 120_001,
            &mut seen,
            &mut out,
        );
        assert!(
            out.is_empty(),
            "crashed peer after 1h call must expire at exact last_renewal + 120 s"
        );

        // 4. Slow local clock (3 min behind server on join) must NOT instantly expire on join.
        let slow_clock_join = serde_json::json!({
            "application": "m.call",
            "scope": "m.room",
            "call_id": "",
            "device_id": "SLOWDEV",
            "created_ts": t0 - 180_000,
            "expires": 120_000u64
        });
        seen.clear();
        out.clear();
        parse_call_member_state_event_json(
            "@bob:matrix.org",
            "_@bob:matrix.org_SLOWDEV_m.call",
            t0,
            &slow_clock_join,
            t0,
            &mut seen,
            &mut out,
        );
        assert_eq!(
            out.len(),
            1,
            "3-min slow-clock peer must not be instantly expired on join"
        );
        assert!(out[0].is_expired(t0 + 120_001));

        // 5. Forged future `created_ts` cannot extend expiry beyond `origin_ts + expires`.
        let forged_future = serde_json::json!({
            "application": "m.call",
            "scope": "m.room",
            "call_id": "",
            "device_id": "EVILDEV",
            "created_ts": t0 + 600_000,
            "expires": 120_000u64
        });
        seen.clear();
        out.clear();
        parse_call_member_state_event_json(
            "@mallory:matrix.org",
            "_@mallory:matrix.org_EVILDEV_m.call",
            t0,
            &forged_future,
            t0 + 120_001,
            &mut seen,
            &mut out,
        );
        assert!(
            out.is_empty(),
            "forged future created_ts must not extend expiry beyond origin_ts + expires"
        );
    }
}
