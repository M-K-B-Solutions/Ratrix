//! Layout A — Classic 3-Pane Split (`SPEC.md` §5.4, Default).
//!
//! Structure:
//! `[Narrow Space Icon Rail (56px)] | [Room & Voice Tree + Bottom User Bar (240px)] | [Wide Main Chat Pane]`

use std::{
    cell::RefCell,
    collections::{hash_map::DefaultHasher, BTreeMap, HashMap, HashSet},
    hash::{Hash, Hasher},
    sync::{Arc, Weak},
};

use gpui::{
    div, img, prelude::*, px, relative, AnyElement, ClickEvent, Context, Entity, EntityId,
    FontWeight, ImageSource, MouseButton, MouseDownEvent, ObjectFit, SharedString, StyleRefinement,
    WeakEntity, Window,
};
use ratrix_core::{
    state::{current_unix_ms, IncomingCallState},
    AppState, CoreCommand, DmPeerStatus, PendingInvite, RoomItem, RoomJoinRuleMode, RoomKind,
    RoomNotificationMode, SpaceChildPreview, SpaceItem, SYNTHETIC_DM_SPACE_ID,
};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    composer_state::should_show_room_draft_badge,
    layouts::shared::{
        count_direct_pending_invites, dedupe_dm_rooms_by_peer, format_room_label,
        render_bottom_user_bar, render_pending_invites_section, render_room_chat_pane,
        render_sidebar_active_call_pill, render_sidebar_incoming_call_badge,
        render_sidebar_nested_call_participants, render_sidebar_quick_join_button,
        render_sidebar_quick_switcher_trigger, render_sidebar_section, sort_dm_rooms_three_tier,
        CallUiVisibility,
    },
    rtc_bridge::UiRtcState,
    shell::RatrixShell,
    style::{
        mono_avatar_tile, mono_cta_button, mono_ghost_button, mono_rgb, mono_toggle_button,
        render_status_square,
    },
    timeline_state::derive_monogram_initials,
    views::call_stage::{
        cached_room_call_participants, clear_room_call_participants_cache, CallParticipantBadge,
    },
};

/// Computes a deterministic, zero-allocation content fingerprint covering every input that
/// affects `ordered_rooms_for_space`, `dedupe_dm_rooms_by_peer`, and `sort_dm_rooms_three_tier`.
#[allow(clippy::too_many_arguments)]
fn compute_sidebar_room_list_fingerprint(
    active_space_id: &str,
    active_space: Option<&SpaceItem>,
    is_dm_view: bool,
    rooms: &[RoomItem],
    pending_invites: &[PendingInvite],
    dm_peer_statuses: &BTreeMap<String, DmPeerStatus>,
    incoming_call: Option<&IncomingCallState>,
    call_active: bool,
    active_call_room_id: Option<&str>,
    active_call_count: &impl Fn(&str) -> usize,
) -> u64 {
    let mut h = DefaultHasher::new();
    active_space_id.hash(&mut h);
    is_dm_view.hash(&mut h);
    if let Some(space) = active_space {
        space.id.hash(&mut h);
        space.is_synthetic_dm_bucket.hash(&mut h);
        space.child_room_ids.len().hash(&mut h);
        for child_id in &space.child_room_ids {
            child_id.hash(&mut h);
        }
    } else {
        0_u8.hash(&mut h);
    }
    rooms.len().hash(&mut h);
    for room in rooms {
        room.id.hash(&mut h);
        room.space_id.hash(&mut h);
        room.is_direct.hash(&mut h);
        room.dm_peer_mxid.hash(&mut h);
        room.is_invited.hash(&mut h);
        room.unread_count.hash(&mut h);
        room.last_activity_ts.hash(&mut h);
        room.active_participants.hash(&mut h);
        active_call_count(&room.id).hash(&mut h);
    }
    pending_invites.len().hash(&mut h);
    for inv in pending_invites {
        inv.room_id.hash(&mut h);
    }
    dm_peer_statuses.len().hash(&mut h);
    for (rid, status) in dm_peer_statuses {
        rid.hash(&mut h);
        std::mem::discriminant(status).hash(&mut h);
    }
    if let Some(inc) = incoming_call {
        1_u8.hash(&mut h);
        inc.room_id.hash(&mut h);
        inc.received_ts_ms.hash(&mut h);
    } else {
        0_u8.hash(&mut h);
    }
    call_active.hash(&mut h);
    active_call_room_id.hash(&mut h);
    h.finish()
}

/// Revision-keyed memoization cache for the sidebar room list pipeline
/// (`ordered_rooms_for_space` -> `dedupe_dm_rooms_by_peer` -> `sort_dm_rooms_three_tier`).
///
/// Stores indices into `state.rooms` inside an `Arc<[usize]>` so 60 Hz video frames perform
/// O(1) ABA-safe `Weak` pointer checks with zero `Vec` allocations and zero re-sorting.
#[derive(Default)]
pub struct SidebarRoomListCache {
    revision: u64,
    hits: u64,
    misses: u64,
    last_fingerprint: Option<u64>,
    last_state_weak: Weak<AppState>,
    last_rtc_weak: Weak<UiRtcState>,
    last_expiry_bucket: u64,
    cached_indices: Arc<[usize]>,
}

impl SidebarRoomListCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Monotonic revision incremented only when the cached room ordering is recomputed.
    #[inline]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    #[inline]
    pub const fn hits(&self) -> u64 {
        self.hits
    }

    #[inline]
    pub const fn misses(&self) -> u64 {
        self.misses
    }

    pub fn clear(&mut self) {
        self.last_fingerprint = None;
        self.last_state_weak = Weak::new();
        self.last_rtc_weak = Weak::new();
        self.last_expiry_bucket = 0;
        self.cached_indices = Arc::from([]);
    }

    /// Resolves memoized indices into `state.rooms` using an O(1) ABA-safe `Weak` pointer
    /// fast-path before falling back to a zero-allocation content fingerprint check.
    pub fn resolve_indices_for_arc(
        &mut self,
        state: &Arc<AppState>,
        rtc: &Arc<UiRtcState>,
        active_space_id: &str,
        is_dm_view: bool,
        now_ms: u64,
    ) -> Arc<[usize]> {
        let expiry_bucket = if state.active_call_members.is_empty() {
            0
        } else {
            now_ms / 1_000
        };
        if self.last_fingerprint.is_some()
            && self.last_expiry_bucket == expiry_bucket
            && self.last_state_weak.strong_count() > 0
            && self.last_rtc_weak.strong_count() > 0
            && std::ptr::eq(self.last_state_weak.as_ptr(), Arc::as_ptr(state))
            && std::ptr::eq(self.last_rtc_weak.as_ptr(), Arc::as_ptr(rtc))
        {
            self.hits += 1;
            return Arc::clone(&self.cached_indices);
        }

        let call_active = rtc.connection.is_active();
        let active_call_room_id = rtc.active_room_id.as_deref();
        let indices = self.resolve_indices(
            active_space_id,
            state.active_space(),
            is_dm_view,
            &state.rooms,
            &state.pending_invites,
            &state.dm_peer_statuses,
            state.incoming_call.as_ref(),
            call_active,
            active_call_room_id,
            |rid| {
                let live = state.active_call_member_count_at(rid, now_ms);
                if call_active && active_call_room_id == Some(rid) {
                    live.max(1)
                } else {
                    live
                }
            },
        );
        self.last_state_weak = Arc::downgrade(state);
        self.last_rtc_weak = Arc::downgrade(rtc);
        self.last_expiry_bucket = expiry_bucket;
        indices
    }

    /// Resolves memoized indices into `rooms`, recomputing only when the deterministic
    /// content fingerprint changes.
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_indices(
        &mut self,
        active_space_id: &str,
        active_space: Option<&SpaceItem>,
        is_dm_view: bool,
        rooms: &[RoomItem],
        pending_invites: &[PendingInvite],
        dm_peer_statuses: &BTreeMap<String, DmPeerStatus>,
        incoming_call: Option<&IncomingCallState>,
        call_active: bool,
        active_call_room_id: Option<&str>,
        active_call_count: impl Fn(&str) -> usize,
    ) -> Arc<[usize]> {
        let fingerprint = compute_sidebar_room_list_fingerprint(
            active_space_id,
            active_space,
            is_dm_view,
            rooms,
            pending_invites,
            dm_peer_statuses,
            incoming_call,
            call_active,
            active_call_room_id,
            &active_call_count,
        );
        if self.last_fingerprint == Some(fingerprint) {
            self.hits += 1;
            return Arc::clone(&self.cached_indices);
        }

        self.misses += 1;
        self.revision = self.revision.wrapping_add(1);
        self.last_fingerprint = Some(fingerprint);

        let pending_invite_ids: HashSet<&str> = pending_invites
            .iter()
            .map(|inv| inv.room_id.as_str())
            .collect();
        let ordered = sort_dm_rooms_three_tier(
            dedupe_dm_rooms_by_peer(
                ordered_rooms_for_space(active_space_id, active_space, rooms, is_dm_view)
                    .into_iter()
                    .filter(|r| !(r.is_invited && pending_invite_ids.contains(r.id.as_str()))),
                dm_peer_statuses,
            ),
            incoming_call,
            &active_call_count,
        );
        let base_ptr = rooms.as_ptr() as usize;
        let stride = std::mem::size_of::<RoomItem>();
        let indices: Vec<usize> = ordered
            .into_iter()
            .filter_map(|room| {
                let ptr = (room as *const RoomItem) as usize;
                if stride > 0 && ptr >= base_ptr {
                    let idx = (ptr - base_ptr) / stride;
                    if idx < rooms.len() {
                        return Some(idx);
                    }
                }
                rooms.iter().position(|r| r.id == room.id)
            })
            .collect();
        self.cached_indices = Arc::from(indices);
        Arc::clone(&self.cached_indices)
    }
}

/// O(1) non-`AppState`/non-`UiRtcState` shell UI snapshot checked before running the full
/// sidebar content fingerprint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SidebarUiSnapshot {
    pub local_speaking: bool,
    pub dm_modal_open: bool,
    pub create_space_modal_open: bool,
    pub room_modal_open: bool,
    pub quick_switcher_open: bool,
    pub space_header_active: bool,
    pub voice_details_open: bool,
    pub open_mixer_participant_hash: u64,
    pub media_assets_len: usize,
    pub media_assets_bytes: usize,
}

#[inline]
fn hash_optional_str(value: Option<&str>) -> u64 {
    let mut h = DefaultHasher::new();
    value.hash(&mut h);
    h.finish()
}

pub(crate) fn capture_shell_sidebar_ui_snapshot(shell: &RatrixShell) -> SidebarUiSnapshot {
    let state = shell.state();
    let rtc = shell.rtc_state();
    let active_space_id = &state.active_space_id;
    let space_header_active = shell.is_space_header_actions_menu_open(active_space_id)
        || shell.is_space_settings_modal_open();
    SidebarUiSnapshot {
        local_speaking: rtc.connection.is_active() && shell.mic_meter().gate_open,
        dm_modal_open: shell.is_dm_modal_open(),
        create_space_modal_open: shell.is_create_space_modal_open(),
        room_modal_open: shell.is_room_modal_open(),
        quick_switcher_open: shell.is_quick_jump_open(),
        space_header_active,
        voice_details_open: shell.voice_details_popover.is_some(),
        open_mixer_participant_hash: hash_optional_str(
            shell
                .participant_mixer_popover
                .as_ref()
                .map(|p| p.participant_id.as_str()),
        ),
        media_assets_len: shell.media_assets.len(),
        media_assets_bytes: shell.media_assets.total_bytes(),
    }
}

/// Pure invalidation gate for [`CachedLayoutASidebar`] and [`CachedLayoutBSidebar`].
///
/// Uses an O(1) ABA-safe `Weak<AppState>` / `Weak<UiRtcState>` + [`SidebarUiSnapshot`] fast-path
/// before hashing the full sidebar content fingerprint, and stores the fingerprint computed in
/// `observe` so `render()` reuses it without computing a duplicate fingerprint.
#[derive(Debug, Default)]
pub(crate) struct SidebarCacheGate {
    last_fingerprint: Option<u64>,
    last_state_weak: Weak<AppState>,
    last_rtc_weak: Weak<UiRtcState>,
    last_ui: Option<SidebarUiSnapshot>,
    next_call_member_expiry_ms: Option<u64>,
    fast_path_hits: u64,
    invalidations: u64,
    skips: u64,
}

impl SidebarCacheGate {
    #[inline]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Records the fingerprint just rendered so the first shell notify compares against it.
    #[cfg(test)]
    #[inline]
    pub(crate) fn record_rendered(&mut self, fingerprint: u64) {
        self.last_fingerprint = Some(fingerprint);
    }

    /// Returns `true` (and updates `last_fingerprint`) only when `fingerprint` differs from the
    /// last rendered/observed sidebar state.
    #[inline]
    pub(crate) fn observe_fingerprint(&mut self, fingerprint: u64) -> bool {
        if self.last_fingerprint == Some(fingerprint) {
            self.skips = self.skips.saturating_add(1);
            false
        } else {
            self.last_fingerprint = Some(fingerprint);
            self.invalidations = self.invalidations.saturating_add(1);
            true
        }
    }

    /// O(1) fast-path observer comparing `(Weak<AppState>, Weak<UiRtcState>, SidebarUiSnapshot)`
    /// and active-call member expiration before invoking `compute_fingerprint`.
    pub(crate) fn observe_with_fast_path(
        &mut self,
        state: &Arc<AppState>,
        rtc: &Arc<UiRtcState>,
        ui: SidebarUiSnapshot,
        now_ms: u64,
        compute_fingerprint: impl FnOnce() -> (u64, Option<u64>),
    ) -> bool {
        let expiry_still_valid = self
            .next_call_member_expiry_ms
            .is_none_or(|expiry_ms| now_ms <= expiry_ms);
        if self.last_fingerprint.is_some()
            && expiry_still_valid
            && self.last_ui.as_ref() == Some(&ui)
            && self.last_state_weak.strong_count() > 0
            && self.last_rtc_weak.strong_count() > 0
            && std::ptr::eq(self.last_state_weak.as_ptr(), Arc::as_ptr(state))
            && std::ptr::eq(self.last_rtc_weak.as_ptr(), Arc::as_ptr(rtc))
        {
            self.fast_path_hits = self.fast_path_hits.saturating_add(1);
            self.skips = self.skips.saturating_add(1);
            return false;
        }

        let (fingerprint, next_expiry_ms) = compute_fingerprint();
        self.last_state_weak = Arc::downgrade(state);
        self.last_rtc_weak = Arc::downgrade(rtc);
        self.last_ui = Some(ui);
        self.next_call_member_expiry_ms = next_expiry_ms;
        self.observe_fingerprint(fingerprint)
    }

    /// Observes a live [`RatrixShell`] using the O(1) pointer fast-path and stores the resulting
    /// fingerprint for `render()` to reuse.
    pub(crate) fn observe_shell(&mut self, shell: &RatrixShell, now_ms: u64) -> bool {
        let state = shell.state_arc();
        let rtc = shell.rtc_state_arc();
        let ui = capture_shell_sidebar_ui_snapshot(shell);
        self.observe_with_fast_path(&state, &rtc, ui, now_ms, || {
            compute_shell_sidebar_fingerprint_with_expiry(shell, now_ms)
        })
    }

    /// Seeds the initial fingerprint on first render only; subsequent renders reuse the
    /// fingerprint already stored by [`Self::observe_shell`].
    pub(crate) fn seed_from_shell_if_needed(&mut self, shell: &RatrixShell, now_ms: u64) {
        if self.last_fingerprint.is_some() {
            return;
        }
        let state = shell.state_arc();
        let rtc = shell.rtc_state_arc();
        let ui = capture_shell_sidebar_ui_snapshot(shell);
        let (fingerprint, next_expiry_ms) =
            compute_shell_sidebar_fingerprint_with_expiry(shell, now_ms);
        self.last_fingerprint = Some(fingerprint);
        self.last_state_weak = Arc::downgrade(&state);
        self.last_rtc_weak = Arc::downgrade(&rtc);
        self.last_ui = Some(ui);
        self.next_call_member_expiry_ms = next_expiry_ms;
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn fast_path_hits(&self) -> u64 {
        self.fast_path_hits
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn invalidations(&self) -> u64 {
        self.invalidations
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn skips(&self) -> u64 {
        self.skips
    }
}

/// Pure, zero-allocation input snapshot for [`compute_sidebar_cache_fingerprint`].
pub(crate) struct SidebarFingerprintInputs<'a> {
    pub state: &'a AppState,
    pub rtc: &'a UiRtcState,
    pub local_speaking: bool,
    pub dm_modal_open: bool,
    pub create_space_modal_open: bool,
    pub room_modal_open: bool,
    pub quick_switcher_open: bool,
    pub space_header_active: bool,
    pub voice_details_open: bool,
    pub open_mixer_participant_id: Option<&'a str>,
    pub now_ms: u64,
    pub avatar_state_tag: &'a dyn Fn(&str) -> u8,
}

/// Computes a deterministic, zero-allocation content fingerprint over every field rendered by
/// `CachedLayoutASidebar` and `CachedLayoutBSidebar`, along with the earliest expiration timestamp
/// among currently live `active_call_members`.
///
/// Deliberately excludes video frame ticks, `VideoViewport` state, composer input, timeline
/// content, and volatile 1 Hz telemetry (`rtt_ms` / `packet_loss_pct` / FPS / bitrate — live RTT
/// renders in the tiny uncached bottom user bar outside the cached room tree).
pub(crate) fn compute_sidebar_cache_fingerprint_with_expiry(
    inputs: &SidebarFingerprintInputs<'_>,
) -> (u64, Option<u64>) {
    let state = inputs.state;
    let rtc = inputs.rtc;
    let mut h = DefaultHasher::new();
    let mut next_call_member_expiry_ms: Option<u64> = None;

    std::mem::discriminant(&state.layout).hash(&mut h);
    state.auth.user_id().hash(&mut h);
    state.active_space_id.hash(&mut h);
    state.active_room_id.hash(&mut h);

    if let Some(uid) = state.auth.user_id() {
        state
            .known_display_name_for_sender(&state.active_room_id, uid)
            .hash(&mut h);
        if let Some(mxc) = state.known_avatar_url_for_user(&state.active_room_id, uid) {
            mxc.hash(&mut h);
            (inputs.avatar_state_tag)(mxc).hash(&mut h);
        }
    }

    state.spaces.len().hash(&mut h);
    for space in state.spaces.iter() {
        space.id.hash(&mut h);
        space.code.hash(&mut h);
        space.name.hash(&mut h);
        space.is_synthetic_dm_bucket.hash(&mut h);
        space.child_room_ids.len().hash(&mut h);
        for cid in &space.child_room_ids {
            cid.hash(&mut h);
        }
        if !space.is_synthetic_dm_bucket {
            if let Some(mxc) = state.space_avatar_url(&space.id) {
                mxc.hash(&mut h);
                (inputs.avatar_state_tag)(mxc).hash(&mut h);
            }
        }
    }

    state.rooms.len().hash(&mut h);
    for room in state.rooms.iter() {
        room.id.hash(&mut h);
        room.name.hash(&mut h);
        room.space_id.hash(&mut h);
        std::mem::discriminant(&room.kind).hash(&mut h);
        room.is_direct.hash(&mut h);
        room.dm_peer_mxid.hash(&mut h);
        if room.is_direct {
            room.dm_peer_mxid
                .as_deref()
                .and_then(|uid| state.user_presence.get(uid).copied())
                .hash(&mut h);
        }
        room.is_invited.hash(&mut h);
        room.unread_count.hash(&mut h);
        room.last_activity_ts.hash(&mut h);
        room.active_participants.hash(&mut h);
        std::mem::discriminant(&state.room_notification_mode_for(&room.id)).hash(&mut h);
        should_show_room_draft_badge(
            &room.id,
            &state.active_room_id,
            room.is_invited,
            state.room_draft_for(&room.id),
        )
        .hash(&mut h);
    }

    state.pending_invites.len().hash(&mut h);
    for inv in &state.pending_invites {
        inv.room_id.hash(&mut h);
        inv.name.hash(&mut h);
        inv.inviter.hash(&mut h);
        inv.is_direct.hash(&mut h);
    }

    state.dm_peer_statuses.len().hash(&mut h);
    for (rid, status) in &state.dm_peer_statuses {
        rid.hash(&mut h);
        std::mem::discriminant(status).hash(&mut h);
    }

    if let Some(inc) = &state.incoming_call {
        1_u8.hash(&mut h);
        inc.room_id.hash(&mut h);
        inc.received_ts_ms.hash(&mut h);
    } else {
        0_u8.hash(&mut h);
    }

    state.knocked_room_ids.len().hash(&mut h);
    for rid in &state.knocked_room_ids {
        rid.hash(&mut h);
    }

    let unjoined = state.unjoined_rooms_for_space(&state.active_space_id);
    unjoined.len().hash(&mut h);
    for preview in unjoined {
        preview.room_id.hash(&mut h);
        preview.name.hash(&mut h);
        preview.is_voice.hash(&mut h);
        std::mem::discriminant(&preview.join_rule).hash(&mut h);
    }

    state.active_call_members.len().hash(&mut h);
    for (rid, members) in &state.active_call_members {
        rid.hash(&mut h);
        for m in members {
            if m.is_live_at(inputs.now_ms) {
                let expiry_ms = m.created_ts_ms.saturating_add(m.expires_ms);
                next_call_member_expiry_ms =
                    Some(next_call_member_expiry_ms.map_or(expiry_ms, |cur| cur.min(expiry_ms)));
                m.user_id.hash(&mut h);
                m.display_name.hash(&mut h);
                m.avatar_url.hash(&mut h);
                state
                    .known_display_name_for_sender(rid, &m.user_id)
                    .hash(&mut h);
                if let Some(mxc) = state.known_avatar_url_for_user(rid, &m.user_id) {
                    mxc.hash(&mut h);
                    (inputs.avatar_state_tag)(mxc).hash(&mut h);
                }
            }
        }
    }

    // Track per-room server-mute state (`power_level < events_default`) so sidebar call rows
    // and moderation badges react immediately when moderators mute/unmute room members.
    state.room_members.len().hash(&mut h);
    for (rid, snap) in state.room_members.iter() {
        rid.hash(&mut h);
        snap.events_default.hash(&mut h);
        let mut muted_count = 0usize;
        for member in &snap.members {
            if snap.is_member_muted(member) {
                muted_count += 1;
                member.user_id.hash(&mut h);
            }
        }
        muted_count.hash(&mut h);
    }

    let call_active = rtc.connection.is_active();
    std::mem::discriminant(&rtc.connection).hash(&mut h);
    rtc.active_room_id.hash(&mut h);
    rtc.mic_muted.hash(&mut h);
    rtc.mic_force_muted_by_room.hash(&mut h);
    rtc.deafened.hash(&mut h);
    rtc.active_screenshare.is_some().hash(&mut h);
    rtc.local_screenshare_audio_active.hash(&mut h);
    rtc.local_testing_mic.hash(&mut h);
    if call_active {
        inputs.local_speaking.hash(&mut h);
    }
    rtc.remote_departed_at_ms.len().hash(&mut h);
    for (uid, ts) in &rtc.remote_departed_at_ms {
        uid.hash(&mut h);
        ts.hash(&mut h);
    }
    rtc.participants.len().hash(&mut h);
    for (key, p) in &rtc.participants {
        key.hash(&mut h);
        p.participant_id.hash(&mut h);
        p.user_id.hash(&mut h);
        p.display_name.hash(&mut h);
        p.is_speaking.hash(&mut h);
        p.mic_muted_remotely.hash(&mut h);
        p.voice_locally_muted().hash(&mut h);
        p.voice_gain().to_bits().hash(&mut h);
        p.has_screenshare_video.hash(&mut h);
        p.screenshare_video_track_ids.hash(&mut h);
        p.screenshare_video_subscribed.hash(&mut h);
        p.has_screenshare_audio.hash(&mut h);
        p.screenshare_audio_subscribed.hash(&mut h);
        p.screenshare_audio_locally_muted().hash(&mut h);
        p.screenshare_audio_gain().to_bits().hash(&mut h);
        p.testing_mic.hash(&mut h);
        if let Some(ref active_rid) = rtc.active_room_id {
            state
                .known_display_name_for_sender(active_rid, &p.participant_id)
                .hash(&mut h);
            if let Some(mxc) = state.known_avatar_url_for_user(active_rid, &p.participant_id) {
                mxc.hash(&mut h);
                (inputs.avatar_state_tag)(mxc).hash(&mut h);
            }
        }
    }

    inputs.dm_modal_open.hash(&mut h);
    inputs.create_space_modal_open.hash(&mut h);
    inputs.room_modal_open.hash(&mut h);
    inputs.quick_switcher_open.hash(&mut h);
    inputs.space_header_active.hash(&mut h);
    inputs.voice_details_open.hash(&mut h);
    inputs.open_mixer_participant_id.hash(&mut h);
    (h.finish(), next_call_member_expiry_ms)
}

#[cfg(test)]
pub(crate) fn compute_sidebar_cache_fingerprint(inputs: &SidebarFingerprintInputs<'_>) -> u64 {
    compute_sidebar_cache_fingerprint_with_expiry(inputs).0
}

/// Computes the sidebar cache fingerprint and next active-call member expiry directly from a live
/// [`RatrixShell`].
pub(crate) fn compute_shell_sidebar_fingerprint_with_expiry(
    shell: &RatrixShell,
    now_ms: u64,
) -> (u64, Option<u64>) {
    let state = shell.state();
    let rtc = shell.rtc_state();
    let active_space_id = &state.active_space_id;
    let space_header_active = shell.is_space_header_actions_menu_open(active_space_id)
        || shell.is_space_settings_modal_open();
    let avatar_state_tag = |mxc: &str| shell.media_assets.state_tag(mxc);
    compute_sidebar_cache_fingerprint_with_expiry(&SidebarFingerprintInputs {
        state,
        rtc,
        local_speaking: shell.mic_meter().gate_open,
        dm_modal_open: shell.is_dm_modal_open(),
        create_space_modal_open: shell.is_create_space_modal_open(),
        room_modal_open: shell.is_room_modal_open(),
        quick_switcher_open: shell.is_quick_jump_open(),
        space_header_active,
        voice_details_open: shell.voice_details_popover.is_some(),
        open_mixer_participant_id: shell
            .participant_mixer_popover
            .as_ref()
            .map(|p| p.participant_id.as_str()),
        now_ms,
        avatar_state_tag: &avatar_state_tag,
    })
}

/// Pure invalidation gate for Layout A's Space Rail (`AppState` + modal/avatar state only).
/// Never misses its O(1) pointer fast-path on `UiRtcState` telemetry/call updates.
#[derive(Debug, Default)]
struct SpaceRailCacheGate {
    last_fingerprint: Option<u64>,
    last_state_weak: Weak<AppState>,
    last_create_space_modal_open: bool,
    last_media_assets_len: usize,
    last_media_assets_bytes: usize,
}

impl SpaceRailCacheGate {
    fn compute_fingerprint(shell: &RatrixShell) -> u64 {
        let state = shell.state();
        let mut h = DefaultHasher::new();
        state.active_space_id.hash(&mut h);
        shell.is_create_space_modal_open().hash(&mut h);
        state.pending_invites.len().hash(&mut h);
        count_direct_pending_invites(&state.pending_invites).hash(&mut h);
        state.spaces.len().hash(&mut h);
        for space in state.spaces.iter() {
            space.id.hash(&mut h);
            space.code.hash(&mut h);
            space.is_synthetic_dm_bucket.hash(&mut h);
            if !space.is_synthetic_dm_bucket {
                if let Some(mxc) = state.space_avatar_url(&space.id) {
                    mxc.hash(&mut h);
                    shell.media_assets.state_tag(mxc).hash(&mut h);
                }
            }
        }
        for room in state.rooms.iter() {
            room.space_id.hash(&mut h);
            room.is_invited.hash(&mut h);
            (room.unread_count > 0
                && state.room_notification_mode_for(&room.id) != RoomNotificationMode::Muted)
                .hash(&mut h);
        }
        h.finish()
    }

    fn observe_shell(&mut self, shell: &RatrixShell) -> bool {
        let state = shell.state_arc();
        let create_open = shell.is_create_space_modal_open();
        let media_len = shell.media_assets.len();
        let media_bytes = shell.media_assets.total_bytes();
        if self.last_fingerprint.is_some()
            && self.last_create_space_modal_open == create_open
            && self.last_media_assets_len == media_len
            && self.last_media_assets_bytes == media_bytes
            && self.last_state_weak.strong_count() > 0
            && std::ptr::eq(self.last_state_weak.as_ptr(), Arc::as_ptr(&state))
        {
            return false;
        }
        let fp = Self::compute_fingerprint(shell);
        self.last_state_weak = Arc::downgrade(&state);
        self.last_create_space_modal_open = create_open;
        self.last_media_assets_len = media_len;
        self.last_media_assets_bytes = media_bytes;
        if self.last_fingerprint == Some(fp) {
            false
        } else {
            self.last_fingerprint = Some(fp);
            true
        }
    }

    fn seed_from_shell_if_needed(&mut self, shell: &RatrixShell) {
        if self.last_fingerprint.is_some() {
            return;
        }
        let state = shell.state_arc();
        self.last_fingerprint = Some(Self::compute_fingerprint(shell));
        self.last_state_weak = Arc::downgrade(&state);
        self.last_create_space_modal_open = shell.is_create_space_modal_open();
        self.last_media_assets_len = shell.media_assets.len();
        self.last_media_assets_bytes = shell.media_assets.total_bytes();
    }
}

/// Cached GPUI 0.3 view wrapping Layout A's narrow Space Rail.
struct CachedLayoutASpaceRail {
    shell: WeakEntity<RatrixShell>,
    gate: SpaceRailCacheGate,
}

impl gpui::Render for CachedLayoutASpaceRail {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(shell) = self.shell.upgrade() else {
            return div().into_any_element();
        };
        self.gate.seed_from_shell_if_needed(shell.read(cx));
        shell.update(cx, |shell, shell_cx| {
            render_layout_a_space_rail_contents(shell, shell_cx)
        })
    }
}

/// Cached GPUI 0.3 view wrapping Layout A's non-focused Room & Voice Tree (excluding the tiny
/// uncached bottom user/RTT bar so 1 Hz RTT jitter never invalidates the room tree).
///
/// Subscribes to `RatrixShell` via `cx.observe` gated by [`SidebarCacheGate`] so `VideoViewport`
/// 60 Hz ticks and unrelated shell/telemetry updates never dirty or rebuild this subtree.
struct CachedLayoutASidebar {
    shell: WeakEntity<RatrixShell>,
    gate: SidebarCacheGate,
}

impl gpui::Render for CachedLayoutASidebar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(shell) = self.shell.upgrade() else {
            return div().into_any_element();
        };
        self.gate
            .seed_from_shell_if_needed(shell.read(cx), current_unix_ms());
        shell.update(cx, |shell, shell_cx| {
            render_layout_a_sidebar_contents(shell, shell_cx)
        })
    }
}

fn layout_a_space_rail_cached_style() -> StyleRefinement {
    let mut style = StyleRefinement {
        flex_shrink: Some(0.0),
        ..Default::default()
    };
    style.size.width = Some(px(spacing::SPACE_RAIL_WIDTH).into());
    style.size.height = Some(relative(1.0).into());
    style
}

fn layout_a_sidebar_cached_style() -> StyleRefinement {
    let mut style = StyleRefinement::default();
    style.size.width = Some(relative(1.0).into());
    style.size.height = Some(relative(1.0).into());
    style
}

#[derive(Clone)]
struct LayoutACachedChrome {
    space_rail: Entity<CachedLayoutASpaceRail>,
    room_tree: Entity<CachedLayoutASidebar>,
}

thread_local! {
    static SIDEBAR_ROOM_LIST_CACHE: RefCell<SidebarRoomListCache> =
        RefCell::new(SidebarRoomListCache::new());
    static LAYOUT_A_CACHED_SIDEBARS: RefCell<HashMap<EntityId, LayoutACachedChrome>> =
        RefCell::new(HashMap::new());
}

/// Returns memoized room indices for the active Space sidebar on the GPUI foreground thread.
pub(crate) fn cached_sidebar_room_indices(
    state: &Arc<AppState>,
    rtc: &Arc<UiRtcState>,
    active_space_id: &str,
    is_dm_view: bool,
    now_ms: u64,
) -> Arc<[usize]> {
    SIDEBAR_ROOM_LIST_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .resolve_indices_for_arc(state, rtc, active_space_id, is_dm_view, now_ms)
    })
}

/// Releases any retained `Weak` state references and cached indices on logout or shell teardown.
pub(crate) fn clear_sidebar_room_list_cache() {
    SIDEBAR_ROOM_LIST_CACHE.with(|cache| {
        cache.borrow_mut().clear();
    });
}

/// Forces Layout A's cached Space Rail and Room Tree entities to re-render after a live theme
/// reload without perturbing the O(1) `SidebarCacheGate` / `SpaceRailCacheGate` fast-paths.
pub(crate) fn notify_layout_a_cached_sidebars(shell_id: EntityId, cx: &mut gpui::App) {
    let chrome = LAYOUT_A_CACHED_SIDEBARS.with(|map| map.borrow().get(&shell_id).cloned());
    if let Some(chrome) = chrome {
        chrome.space_rail.update(cx, |_, cx| cx.notify());
        chrome.room_tree.update(cx, |_, cx| cx.notify());
    }
}

fn get_or_create_layout_a_chrome(cx: &mut Context<RatrixShell>) -> LayoutACachedChrome {
    let shell_id = cx.entity_id();
    if let Some(existing) =
        LAYOUT_A_CACHED_SIDEBARS.with(|map| map.borrow().get(&shell_id).cloned())
    {
        return existing;
    }
    let shell_entity = cx.entity();
    let shell_weak_rail = shell_entity.downgrade();
    let shell_weak_tree = shell_entity.downgrade();
    let shell_entity_for_rail = shell_entity.clone();

    let space_rail = cx.new(move |rail_cx| {
        rail_cx
            .observe(
                &shell_entity_for_rail,
                |rail: &mut CachedLayoutASpaceRail, shell, cx| {
                    if rail.gate.observe_shell(shell.read(cx)) {
                        cx.notify();
                    }
                },
            )
            .detach();
        CachedLayoutASpaceRail {
            shell: shell_weak_rail,
            gate: SpaceRailCacheGate::default(),
        }
    });

    let room_tree = cx.new(move |sidebar_cx| {
        sidebar_cx
            .observe(
                &shell_entity,
                |sidebar: &mut CachedLayoutASidebar, shell, cx| {
                    if sidebar
                        .gate
                        .observe_shell(shell.read(cx), current_unix_ms())
                    {
                        cx.notify();
                    }
                },
            )
            .detach();
        CachedLayoutASidebar {
            shell: shell_weak_tree,
            gate: SidebarCacheGate::new(),
        }
    });

    let chrome = LayoutACachedChrome {
        space_rail,
        room_tree,
    };
    LAYOUT_A_CACHED_SIDEBARS.with(|map| {
        map.borrow_mut().insert(shell_id, chrome.clone());
    });
    cx.on_release(move |_, _| {
        LAYOUT_A_CACHED_SIDEBARS.with(|map| {
            map.borrow_mut().remove(&shell_id);
        });
        clear_sidebar_room_list_cache();
        clear_room_call_participants_cache();
    })
    .detach();
    chrome
}

pub fn render_layout_a(
    shell: &mut RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let chrome = get_or_create_layout_a_chrome(cx);

    let state = shell.state_arc();
    let rtc = shell.rtc_state_arc();
    let is_voice_room = state
        .active_room()
        .is_some_and(|r| r.kind == RoomKind::Voice);
    let call_vis = CallUiVisibility::compute_with_media(
        state.layout,
        rtc.connection.is_active(),
        shell.call_stage_override,
        shell.has_active_call_video(),
        &state.active_room_id,
        rtc.active_room_id.as_deref(),
        is_voice_room,
    );
    // Keep the bottom user / mini call status bar uncached so live 1 Hz RTT updates cleanly
    // without invalidating or rebuilding the cached Space Rail or Room & Voice Tree.
    let bottom_bar = render_bottom_user_bar(shell, "layout-a", call_vis, cx);

    // Keep main chat pane (and focused composer input) uncached so GPUI focus/IME nodes stay intact.
    let main_chat_pane = render_room_chat_pane(shell, false, window, cx);

    div()
        .flex()
        .flex_row()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .w_full()
        .child(chrome.space_rail.cached(layout_a_space_rail_cached_style()))
        .child(
            div()
                .w(px(spacing::ROOM_TREE_WIDTH))
                .flex_shrink_0()
                .h_full()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_r_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .child(chrome.room_tree.cached(layout_a_sidebar_cached_style())),
                )
                .child(bottom_bar),
        )
        .child(main_chat_pane)
        .into_any_element()
}

fn render_layout_a_space_rail_contents(
    shell: &mut RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state_arc();
    let active_space_id = state.active_space_id.clone();
    let has_pending_invites = !state.pending_invites.is_empty();
    let direct_invite_count = count_direct_pending_invites(&state.pending_invites);
    let create_space_modal_open = shell.is_create_space_modal_open();

    struct SpaceTileSpec {
        space_id: String,
        code: String,
        is_synthetic_dm_bucket: bool,
        is_active: bool,
        has_attention: bool,
        avatar_url: Option<String>,
    }

    let space_specs: Vec<SpaceTileSpec> = {
        let (dm_spaces, regular_spaces) = partition_space_rail(&state.spaces);
        dm_spaces
            .into_iter()
            .chain(regular_spaces)
            .map(|space| {
                let is_active = space.id == active_space_id;
                let has_attention = (space.is_synthetic_dm_bucket && has_pending_invites)
                    || state.rooms.iter().any(|r| {
                        r.space_id == space.id
                            && (r.is_invited
                                || (r.unread_count > 0
                                    && state.room_notification_mode_for(&r.id)
                                        != RoomNotificationMode::Muted))
                    });
                let avatar_url = if space.is_synthetic_dm_bucket {
                    None
                } else {
                    state.space_avatar_url(&space.id).map(str::to_owned)
                };
                SpaceTileSpec {
                    space_id: space.id.clone(),
                    code: space.code.clone(),
                    is_synthetic_dm_bucket: space.is_synthetic_dm_bucket,
                    is_active,
                    has_attention,
                    avatar_url,
                }
            })
            .collect()
    };

    let mut dm_space_tiles: Vec<AnyElement> = Vec::new();
    let mut regular_space_tiles: Vec<AnyElement> = Vec::new();
    for SpaceTileSpec {
        space_id,
        code,
        is_synthetic_dm_bucket,
        is_active,
        has_attention,
        avatar_url,
    } in space_specs
    {
        let (bg, fg, border_col) = if is_active {
            (
                palette::PURE_WHITE,
                palette::INVERT_FG,
                palette::BORDER_BRIGHT,
            )
        } else {
            (
                palette::BG_ELEVATED,
                palette::TEXT_SECONDARY,
                palette::BORDER_SUBTLE,
            )
        };

        let tile_content: AnyElement = if let Some(ref mxc_uri) = avatar_url {
            shell.ensure_media_requested(mxc_uri);
            if let crate::media_assets::MediaAssetView::Ready(render_img) =
                shell.media_assets.lookup(mxc_uri)
            {
                img(ImageSource::Render(render_img.clone()))
                    .id(SharedString::from(format!("layout-a-space-av-{space_id}")))
                    .w_full()
                    .h_full()
                    .object_fit(ObjectFit::Cover)
                    .into_any_element()
            } else {
                div()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_SM))
                    .font_weight(FontWeight::BOLD)
                    .child(code)
                    .into_any_element()
            }
        } else {
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_SM))
                .font_weight(FontWeight::BOLD)
                .child(code)
                .into_any_element()
        };

        let click_space_id = space_id.clone();
        let tile = div()
            .id(SharedString::from(format!("layout-a-space-{space_id}")))
            .relative()
            .cursor_pointer()
            .w(px(spacing::SPACE_TILE_SIZE))
            .h(px(spacing::SPACE_TILE_SIZE))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(mono_rgb(bg))
            .text_color(mono_rgb(fg))
            .when(is_active, |el| {
                el.border_2().border_color(mono_rgb(border_col))
            })
            .when(!is_active, |el| {
                el.border_1().border_color(mono_rgb(border_col)).hover(|s| {
                    s.bg(mono_rgb(palette::BG_HOVER))
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .border_color(mono_rgb(palette::BORDER_STRONG))
                })
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.dispatch(CoreCommand::SelectSpace(click_space_id.clone()));
                this.composer_input
                    .update(cx, |input, cx| input.focus(window, cx));
            }))
            .child(tile_content)
            .when(is_synthetic_dm_bucket && direct_invite_count > 0, |tile| {
                tile.child(
                    div()
                        .id("layout-a-dm-invite-badge")
                        .absolute()
                        .top(px(-4.0))
                        .right(px(-4.0))
                        .px(px(3.0))
                        .bg(mono_rgb(palette::PURE_WHITE))
                        .text_color(mono_rgb(palette::INVERT_FG))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .line_height(px(11.0))
                        .font_weight(FontWeight::BOLD)
                        .child(SharedString::from(direct_invite_count.to_string())),
                )
            })
            .when(
                has_attention && !(is_synthetic_dm_bucket && direct_invite_count > 0),
                |tile| {
                    tile.child(
                        div()
                            .absolute()
                            .top(px(spacing::SPACE_MICRO))
                            .right(px(spacing::SPACE_MICRO))
                            .w(px(5.0))
                            .h(px(5.0))
                            .bg(mono_rgb(if is_active {
                                palette::INVERT_FG
                            } else {
                                palette::PURE_WHITE
                            })),
                    )
                },
            )
            .into_any_element();

        if is_synthetic_dm_bucket {
            dm_space_tiles.push(tile);
        } else {
            regular_space_tiles.push(tile);
        }
    }
    let has_dm_bucket = !dm_space_tiles.is_empty();
    let create_space_tile = render_create_space_tile(create_space_modal_open, cx);

    div()
        .id("layout-a-space-rail")
        .size_full()
        .py(px(spacing::SPACE_3))
        .bg(mono_rgb(palette::BG_VOID))
        .border_r_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .flex()
        .flex_col()
        .items_center()
        .gap(px(spacing::SPACE_2))
        .children(dm_space_tiles)
        .when(has_dm_bucket, |rail| {
            rail.child(
                div()
                    .flex_shrink_0()
                    .w(px(28.0))
                    .h(px(1.0))
                    .my(px(spacing::SPACE_1))
                    .bg(mono_rgb(palette::BORDER_SUBTLE)),
            )
        })
        .child(
            div()
                .id("layout-a-space-rail-list")
                .w_full()
                .min_h_0()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .children(regular_space_tiles),
        )
        .child(create_space_tile)
        .into_any_element()
}

fn render_layout_a_sidebar_contents(
    shell: &mut RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state_arc();
    let rtc = shell.rtc_state_arc();
    let now_ms = current_unix_ms();
    let active_space_id = state.active_space_id.clone();
    let active_room_id = state.active_room_id.clone();
    let active_space_title = resolve_sidebar_space_title(&active_space_id, state.active_space());
    let active_space_title_for_menu = active_space_title.clone();
    let active_space_id_for_menu = active_space_id.clone();

    let dm_modal_open = shell.is_dm_modal_open();
    let space_header_active = shell.is_space_header_actions_menu_open(&active_space_id)
        || shell.is_space_settings_modal_open();
    let show_customize_space =
        should_show_customize_space_button(&active_space_id, state.active_space());

    // 2. Partition active Space channels into sections
    let is_dm_view = active_space_id == SYNTHETIC_DM_SPACE_ID
        || state
            .active_space()
            .is_some_and(|s| s.is_synthetic_dm_bucket);
    let call_active = rtc.connection.is_active();
    let active_call_room_id = rtc.active_room_id.clone();
    let local_speaking = shell.mic_meter().gate_open;
    let open_mixer_participant_id = shell
        .participant_mixer_popover
        .as_ref()
        .map(|p| p.participant_id.clone());
    let room_modal_open = shell.is_room_modal_open();

    let pending_invites_section =
        render_pending_invites_section(&state.pending_invites, "layout-a", cx);

    let cached_indices =
        cached_sidebar_room_indices(&state, &rtc, &active_space_id, is_dm_view, now_ms);
    let active_space_rooms = cached_indices
        .iter()
        .filter_map(|&idx| state.rooms.get(idx));

    let unjoined_previews = state.unjoined_rooms_for_space(&active_space_id);
    let section_specs = partition_sidebar_sections_with_unjoined(
        &active_space_id,
        is_dm_view,
        active_space_rooms,
        unjoined_previews,
    );
    let section_elements: Vec<AnyElement> = section_specs
        .into_iter()
        .map(|section| {
            let header = section.header;
            let rows: Vec<AnyElement> = if section.is_empty() {
                let empty_label = if header == "DIRECT MESSAGES" {
                    "No direct messages yet"
                } else if header == "CHANNELS" {
                    "No channels yet"
                } else {
                    "No rooms yet"
                };
                vec![render_empty_section_note(empty_label)]
            } else {
                let mut rows: Vec<AnyElement> = section
                    .joined
                    .into_iter()
                    .map(|room| {
                        if room.is_invited {
                            render_invited_room_row(room, room.id == active_room_id, cx)
                        } else {
                            let is_muted = state.room_notification_mode_for(&room.id)
                                == RoomNotificationMode::Muted;
                            let has_draft = should_show_room_draft_badge(
                                &room.id,
                                &active_room_id,
                                room.is_invited,
                                state.room_draft_for(&room.id),
                            );
                            let participants = cached_room_call_participants(
                                &room.id,
                                &state,
                                &rtc,
                                local_speaking,
                                now_ms,
                            );
                            let live_call_count = if call_active
                                && active_call_room_id.as_deref() == Some(room.id.as_str())
                            {
                                if matches!(
                                    rtc.connection,
                                    crate::rtc_bridge::UiCallConnectionState::Connected
                                ) {
                                    participants.len().max(1)
                                } else {
                                    participants
                                        .len()
                                        .max(state.active_call_member_count_at(&room.id, now_ms))
                                        .max(1)
                                }
                            } else {
                                participants
                                    .len()
                                    .max(state.active_call_member_count_at(&room.id, now_ms))
                            };
                            if room.kind == RoomKind::Voice {
                                render_voice_room_row(
                                    shell,
                                    room,
                                    &active_room_id,
                                    is_muted,
                                    has_draft,
                                    call_active,
                                    active_call_room_id.as_deref(),
                                    live_call_count,
                                    &participants,
                                    open_mixer_participant_id.as_deref(),
                                    cx,
                                )
                            } else {
                                let has_incoming_ring = state
                                    .incoming_call
                                    .as_ref()
                                    .is_some_and(|inc| inc.room_id == room.id);
                                render_text_room_row(
                                    shell,
                                    room,
                                    &active_room_id,
                                    is_muted,
                                    has_draft,
                                    has_incoming_ring,
                                    call_active,
                                    active_call_room_id.as_deref(),
                                    live_call_count,
                                    &participants,
                                    open_mixer_participant_id.as_deref(),
                                    cx,
                                )
                            }
                        }
                    })
                    .collect();
                rows.extend(section.unjoined.into_iter().map(|preview| {
                    let is_knocked = state.knocked_room_ids.contains(&preview.room_id);
                    render_unjoined_space_room_row(
                        preview,
                        is_knocked,
                        "layout-a",
                        typography::TEXT_SM,
                        spacing::SPACE_2,
                        cx,
                    )
                }));
                rows
            };
            let trailing = match header {
                "DIRECT MESSAGES" if is_dm_view => {
                    Some(render_new_dm_plus_button(dm_modal_open, cx))
                }
                "ROOMS" | "CHANNELS" => Some(render_add_room_plus_button(room_modal_open, cx)),
                _ => None,
            };
            render_sidebar_section(header, trailing, rows)
        })
        .collect();

    let quick_switcher_open = shell.is_quick_jump_open();

    // Room & Voice Tree top pane (bottom user/RTT bar sits outside this CachedView in render_layout_a).
    div()
        .size_full()
        .flex()
        .flex_col()
        // Active Space header
        .child(
            div()
                .h(px(spacing::ROOM_HEADER_HEIGHT))
                .flex_shrink_0()
                .px(px(spacing::SPACE_3))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_SM))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(SharedString::from(active_space_title)),
                )
                .when(show_customize_space, |hdr| {
                    hdr.child(
                        mono_toggle_button(
                            "layout-a-customize-space-btn",
                            "[*]",
                            space_header_active,
                        )
                        .px(px(6.0))
                        .py(px(1.0))
                        .flex_shrink_0()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                this.toggle_space_header_actions_menu(
                                    active_space_id_for_menu.clone(),
                                    active_space_title_for_menu.clone(),
                                    f32::from(ev.position.x),
                                    f32::from(ev.position.y),
                                    cx,
                                );
                            }),
                        ),
                    )
                }),
        )
        .child(render_sidebar_quick_switcher_trigger(
            "layout-a-quick-switcher-btn",
            quick_switcher_open,
            cx,
        ))
        // Channel tree scroll container
        .child(
            div()
                .id("layout-a-channel-tree")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .overflow_x_hidden()
                .py(px(spacing::SPACE_2))
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_3))
                .children(pending_invites_section)
                .children(section_elements),
        )
        .into_any_element()
}

fn render_invited_room_row(
    room: &RoomItem,
    is_active: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let room_id_select = room.id.clone();
    let room_id_join = room.id.clone();
    let room_id_decline = room.id.clone();
    let (bg, fg) = if is_active {
        (palette::BG_HOVER, palette::PURE_WHITE)
    } else {
        (palette::BG_BASE, palette::TEXT_PRIMARY)
    };

    div()
        .id(SharedString::from(format!("layout-a-inv-{}", room.id)))
        .cursor_pointer()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .bg(mono_rgb(bg))
        .text_color(mono_rgb(fg))
        .border_l_2()
        .border_color(mono_rgb(if is_active {
            palette::BORDER_BRIGHT
        } else {
            palette::BORDER_STRONG
        }))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spacing::SPACE_1))
        .on_click(cx.listener(move |this, _, _, _| {
            this.dispatch(CoreCommand::SelectRoom(room_id_select.clone()));
        }))
        .child(
            div()
                .min_w_0()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_XS))
                .overflow_hidden()
                .child(SharedString::from(format!("+ {}", room.name))),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .child(
                    mono_cta_button(
                        SharedString::from(format!("layout-a-join-{}", room.id)),
                        "Join",
                        true,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.dispatch(CoreCommand::AcceptInvite {
                            room_id: room_id_join.clone(),
                        });
                    })),
                )
                .child(
                    mono_ghost_button(
                        SharedString::from(format!("layout-a-decline-{}", room.id)),
                        "×",
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.dispatch(CoreCommand::DeclineInvite {
                            room_id: room_id_decline.clone(),
                        });
                    })),
                ),
        )
        .into_any_element()
}

/// Resolves the sidebar header title, normalizing the synthetic DM bucket to `DIRECT MESSAGES`.
pub fn resolve_sidebar_space_title(
    active_space_id: &str,
    active_space: Option<&SpaceItem>,
) -> String {
    if active_space_id == SYNTHETIC_DM_SPACE_ID
        || active_space.is_some_and(|s| s.is_synthetic_dm_bucket)
    {
        "DIRECT MESSAGES".to_owned()
    } else {
        active_space
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "Spaces".to_owned())
    }
}

/// Returns `true` when the sidebar header should render the `[*]` Customize Space trigger.
/// Shown only for real Matrix Spaces; hidden for `SYNTHETIC_DM_SPACE_ID` or an empty active Space.
pub fn should_show_customize_space_button(
    active_space_id: &str,
    active_space: Option<&SpaceItem>,
) -> bool {
    !active_space_id.is_empty()
        && active_space_id != SYNTHETIC_DM_SPACE_ID
        && active_space.is_some_and(|space| !space.is_synthetic_dm_bucket)
}

fn render_create_space_tile(is_open: bool, cx: &mut Context<RatrixShell>) -> AnyElement {
    let (bg, fg, border_col) = if is_open {
        (
            palette::PURE_WHITE,
            palette::INVERT_FG,
            palette::BORDER_BRIGHT,
        )
    } else {
        (
            palette::BG_ELEVATED,
            palette::TEXT_SECONDARY,
            palette::BORDER_SUBTLE,
        )
    };

    div()
        .id("layout-a-create-space-btn")
        .cursor_pointer()
        .w(px(spacing::SPACE_TILE_SIZE))
        .h(px(spacing::SPACE_TILE_SIZE))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(mono_rgb(bg))
        .text_color(mono_rgb(fg))
        .when(is_open, |el| {
            el.border_2().border_color(mono_rgb(border_col))
        })
        .when(!is_open, |el| {
            el.border_1().border_color(mono_rgb(border_col)).hover(|s| {
                s.bg(mono_rgb(palette::BG_HOVER))
                    .text_color(mono_rgb(palette::PURE_WHITE))
                    .border_color(mono_rgb(palette::BORDER_STRONG))
            })
        })
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_create_space_modal(window, cx);
        }))
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_MD))
                .font_weight(FontWeight::BOLD)
                .child("+"),
        )
        .into_any_element()
}

/// Orders rooms for the active Space sidebar in exact MSC1772 `SpaceItem::child_room_ids` order,
/// appending any fallback rooms whose `space_id == active_space_id` if not already listed.
pub fn ordered_rooms_for_space<'a>(
    active_space_id: &str,
    active_space: Option<&SpaceItem>,
    rooms: &'a [RoomItem],
    is_dm_view: bool,
) -> Vec<&'a RoomItem> {
    if is_dm_view || active_space_id.is_empty() || active_space_id == SYNTHETIC_DM_SPACE_ID {
        return rooms
            .iter()
            .filter(|r| r.space_id == active_space_id)
            .collect();
    }

    let mut ordered = Vec::new();
    let mut seen = HashSet::new();
    if let Some(space) = active_space {
        for child_id in &space.child_room_ids {
            if let Some(room) = rooms.iter().find(|r| &r.id == child_id) {
                if seen.insert(room.id.as_str()) {
                    ordered.push(room);
                }
            }
        }
    }
    for room in rooms {
        if room.space_id == active_space_id && seen.insert(room.id.as_str()) {
            ordered.push(room);
        }
    }
    ordered
}

fn partition_space_rail(spaces: &[SpaceItem]) -> (Vec<&SpaceItem>, Vec<&SpaceItem>) {
    let mut dm_spaces = Vec::new();
    let mut regular_spaces = Vec::new();
    for space in spaces {
        if space.is_synthetic_dm_bucket || space.id == SYNTHETIC_DM_SPACE_ID {
            dm_spaces.push(space);
        } else {
            regular_spaces.push(space);
        }
    }
    (dm_spaces, regular_spaces)
}

/// Partitioned sidebar section pairing joined rooms with optional unjoined Space child previews.
#[derive(Debug, PartialEq, Eq)]
pub struct SidebarSection<'a> {
    pub header: &'static str,
    pub joined: Vec<&'a RoomItem>,
    pub unjoined: Vec<&'a SpaceChildPreview>,
}

impl SidebarSection<'_> {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.joined.is_empty() && self.unjoined.is_empty()
    }
}

/// Returns unjoined Space child previews for a real Space in server/MSC1772 order.
///
/// Returns an empty vector when viewing Direct Messages (`SYNTHETIC_DM_SPACE_ID` or synthetic DM
/// bucket) or when `active_space_id` is empty.
pub(crate) fn collect_unjoined_space_previews<'a>(
    active_space_id: &str,
    is_dm_view: bool,
    previews: &'a [SpaceChildPreview],
) -> Vec<&'a SpaceChildPreview> {
    if is_dm_view || active_space_id.is_empty() || active_space_id == SYNTHETIC_DM_SPACE_ID {
        return Vec::new();
    }
    previews.iter().collect()
}

#[inline]
pub(crate) fn format_unjoined_preview_label(preview: &SpaceChildPreview) -> String {
    if preview.is_voice {
        format!("◈ {}", preview.name)
    } else {
        format!("# {}", preview.name)
    }
}

pub fn partition_sidebar_sections_with_unjoined<'a>(
    active_space_id: &str,
    is_dm_view: bool,
    rooms: impl Iterator<Item = &'a RoomItem>,
    unjoined_previews: &'a [SpaceChildPreview],
) -> Vec<SidebarSection<'a>> {
    let mut invited = Vec::new();
    let mut first_group = Vec::new();
    let mut second_group = Vec::new();

    for room in rooms {
        if room.is_invited {
            invited.push(room);
        } else if is_dm_view {
            if room.is_direct {
                first_group.push(room);
            } else {
                second_group.push(room);
            }
        } else {
            first_group.push(room);
        }
    }

    let mut sections = Vec::new();
    if !invited.is_empty() {
        sections.push(SidebarSection {
            header: "INVITES",
            joined: invited,
            unjoined: Vec::new(),
        });
    }

    if is_dm_view {
        sections.push(SidebarSection {
            header: "DIRECT MESSAGES",
            joined: first_group,
            unjoined: Vec::new(),
        });
        if !second_group.is_empty() {
            sections.push(SidebarSection {
                header: "ROOMS",
                joined: second_group,
                unjoined: Vec::new(),
            });
        }
    } else {
        sections.push(SidebarSection {
            header: "CHANNELS",
            joined: first_group,
            unjoined: collect_unjoined_space_previews(
                active_space_id,
                is_dm_view,
                unjoined_previews,
            ),
        });
    }
    sections
}

#[cfg(test)]
fn partition_sidebar_sections<'a>(
    is_dm_view: bool,
    rooms: impl Iterator<Item = &'a RoomItem>,
) -> Vec<(&'static str, Vec<&'a RoomItem>)> {
    let space_id = if is_dm_view {
        SYNTHETIC_DM_SPACE_ID
    } else {
        "!space:example.org"
    };
    partition_sidebar_sections_with_unjoined(space_id, is_dm_view, rooms, &[])
        .into_iter()
        .map(|section| (section.header, section.joined))
        .collect()
}

pub(crate) fn render_empty_section_note(label: &'static str) -> AnyElement {
    div()
        .px(px(spacing::SPACE_3))
        .py(px(spacing::SPACE_1))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_2XS))
        .text_color(mono_rgb(palette::TEXT_MUTED))
        .child(label)
        .into_any_element()
}

pub(crate) fn render_new_dm_plus_button(
    is_open: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    mono_toggle_button("layout-a-new-dm-btn", "+", is_open)
        .px(px(6.0))
        .py(px(1.0))
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_dm_modal(window, cx);
        }))
        .into_any_element()
}

pub(crate) fn render_add_room_plus_button(
    is_open: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    mono_toggle_button("layout-a-add-room-btn", "+", is_open)
        .px(px(6.0))
        .py(px(1.0))
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_room_modal(window, cx);
        }))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_text_room_row(
    shell: &mut RatrixShell,
    room: &RoomItem,
    active_room_id: &str,
    is_muted: bool,
    has_draft: bool,
    has_incoming_ring: bool,
    call_active: bool,
    active_call_room_id: Option<&str>,
    live_call_count: usize,
    participants: &[CallParticipantBadge],
    open_mixer_participant_id: Option<&str>,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let is_active = room.id == active_room_id;
    let is_call_live = call_active && active_call_room_id == Some(room.id.as_str());
    let room_id = room.id.clone();
    let room_id_ctx = room.id.clone();
    let is_direct = room.is_direct;
    let label = format_room_label(room);
    let label_ctx = label.clone();

    let (bg, fg) = if is_active {
        (palette::BG_HOVER, palette::PURE_WHITE)
    } else if live_call_count > 0 {
        (palette::BG_ELEVATED, palette::PURE_WHITE)
    } else {
        (palette::BG_ELEVATED, palette::TEXT_SECONDARY)
    };

    let dm_avatar = if room.is_direct {
        Some(mono_avatar_tile(derive_monogram_initials(&room.name), 28.0))
    } else {
        None
    };
    let dm_peer_presence = room
        .is_direct
        .then(|| {
            room.dm_peer_mxid
                .as_deref()
                .and_then(|uid| shell.state().user_presence.get(uid).copied())
        })
        .flatten();

    let channel_row = div()
        .id(SharedString::from(format!("layout-a-room-{}", room.id)))
        .cursor_pointer()
        .pr(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .pl(px(if is_active {
            spacing::SPACE_2 - 2.0
        } else {
            spacing::SPACE_2
        }))
        .when(is_active, |el| {
            el.border_l_2()
                .border_color(mono_rgb(palette::BORDER_BRIGHT))
        })
        .when(!is_active, |el| {
            el.hover(|s| {
                s.bg(mono_rgb(palette::BG_HOVER))
                    .text_color(mono_rgb(palette::PURE_WHITE))
            })
        })
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spacing::SPACE_2))
        .bg(mono_rgb(bg))
        .text_color(mono_rgb(fg))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.dispatch(CoreCommand::SelectRoom(room_id.clone()));
            this.composer_input
                .update(cx, |input, cx| input.focus(window, cx));
        }))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                this.open_sidebar_room_context_menu(
                    room_id_ctx.clone(),
                    label_ctx.clone(),
                    is_direct,
                    f32::from(ev.position.x),
                    f32::from(ev.position.y),
                    cx,
                );
            }),
        )
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .children(dm_avatar)
                .when_some(dm_peer_presence, |row, status| {
                    row.child(render_status_square(status, 6.0))
                })
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_SM))
                        .when(is_active || is_call_live, |el| {
                            el.font_weight(FontWeight::BOLD)
                        })
                        .child(SharedString::from(label)),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .flex_shrink_0()
                .when(!room.is_encrypted, |meta| {
                    meta.child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child("Plain"),
                    )
                })
                .when(has_draft, |meta| {
                    meta.child(
                        div()
                            .px(px(spacing::SPACE_MICRO))
                            .border_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child("[DRAFT]"),
                    )
                })
                .when(has_incoming_ring, |meta| {
                    meta.child(render_sidebar_incoming_call_badge())
                })
                .when(!has_incoming_ring && live_call_count > 0, |meta| {
                    meta.child(render_sidebar_active_call_pill(live_call_count))
                })
                .when(
                    !has_incoming_ring && live_call_count > 0 && !call_active,
                    |meta| meta.child(render_sidebar_quick_join_button("layout-a", &room.id, cx)),
                )
                .when(is_muted, |meta| {
                    meta.child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child("MUTED"),
                    )
                })
                .when(room.unread_count > 0, |meta| {
                    meta.child(
                        div()
                            .px(px(spacing::SPACE_1))
                            .bg(mono_rgb(if is_active {
                                palette::PURE_WHITE
                            } else {
                                palette::BG_BASE
                            }))
                            .text_color(mono_rgb(if is_active {
                                palette::INVERT_FG
                            } else {
                                palette::PURE_WHITE
                            }))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .child(SharedString::from(room.unread_count.to_string())),
                    )
                }),
        );

    let Some(nested_participants) = render_sidebar_nested_call_participants(
        shell,
        "layout-a",
        &room.id,
        participants,
        open_mixer_participant_id,
        false,
        cx,
    ) else {
        return channel_row.into_any_element();
    };

    div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(channel_row)
        .child(nested_participants)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_voice_room_row(
    shell: &mut RatrixShell,
    room: &RoomItem,
    active_room_id: &str,
    is_muted: bool,
    has_draft: bool,
    call_active: bool,
    active_call_room_id: Option<&str>,
    live_call_count: usize,
    participants: &[CallParticipantBadge],
    open_mixer_participant_id: Option<&str>,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let is_active = room.id == active_room_id;
    let is_call_live = call_active && active_call_room_id == Some(room.id.as_str());
    let room_id = room.id.clone();
    let room_id_ctx = room.id.clone();
    let is_direct = room.is_direct;
    let label = format!("◈ {}", room.name);
    let label_ctx = format_room_label(room);

    let (bg, fg) = if is_active {
        (palette::BG_HOVER, palette::PURE_WHITE)
    } else if is_call_live || live_call_count > 0 {
        (palette::BG_ELEVATED, palette::PURE_WHITE)
    } else {
        (palette::BG_ELEVATED, palette::TEXT_SECONDARY)
    };

    let channel_row = div()
        .id(SharedString::from(format!("layout-a-voice-{}", room.id)))
        .cursor_pointer()
        .pr(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .pl(px(if is_active {
            spacing::SPACE_2 - 2.0
        } else {
            spacing::SPACE_2
        }))
        .when(is_active, |el| {
            el.border_l_2()
                .border_color(mono_rgb(palette::BORDER_BRIGHT))
        })
        .when(!is_active, |el| {
            el.hover(|s| {
                s.bg(mono_rgb(palette::BG_HOVER))
                    .text_color(mono_rgb(palette::PURE_WHITE))
            })
        })
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spacing::SPACE_1))
        .bg(mono_rgb(bg))
        .text_color(mono_rgb(fg))
        .on_click(cx.listener(move |this, ev: &ClickEvent, _, _| {
            this.dispatch(CoreCommand::SelectRoom(room_id.clone()));
            this.maybe_join_voice_on_double_click(&room_id, true, ev.click_count());
        }))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                this.open_sidebar_room_context_menu(
                    room_id_ctx.clone(),
                    label_ctx.clone(),
                    is_direct,
                    f32::from(ev.position.x),
                    f32::from(ev.position.y),
                    cx,
                );
            }),
        )
        .child(
            div()
                .min_w_0()
                .flex_1()
                .truncate()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_SM))
                .when(is_active || is_call_live || live_call_count > 0, |el| {
                    el.font_weight(FontWeight::BOLD)
                })
                .child(SharedString::from(label)),
        )
        .when(has_draft, |row| {
            row.child(
                div()
                    .flex_shrink_0()
                    .px(px(spacing::SPACE_MICRO))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                    .child("[DRAFT]"),
            )
        })
        .when(is_muted, |row| {
            row.child(
                div()
                    .flex_shrink_0()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child("MUTED"),
            )
        })
        .when(live_call_count > 0, |row| {
            row.child(render_sidebar_active_call_pill(live_call_count))
        })
        .when(live_call_count > 0 && !call_active, |row| {
            row.child(render_sidebar_quick_join_button("layout-a", &room.id, cx))
        });

    let Some(nested_participants) = render_sidebar_nested_call_participants(
        shell,
        "layout-a",
        &room.id,
        participants,
        open_mixer_participant_id,
        false,
        cx,
    ) else {
        return channel_row.into_any_element();
    };

    div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(channel_row)
        .child(nested_participants)
        .into_any_element()
}

pub(crate) fn render_unjoined_space_room_row(
    preview: &SpaceChildPreview,
    is_knocked: bool,
    id_prefix: &'static str,
    label_text_size: f32,
    row_gap: f32,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let room_id_row = preview.room_id.clone();
    let via_row = preview.via.clone();
    let room_id_btn = preview.room_id.clone();
    let via_btn = preview.via.clone();
    let is_knock_only = matches!(preview.join_rule, Some(RoomJoinRuleMode::Knock));
    let label = format_unjoined_preview_label(preview);
    let badge_text = if is_knocked {
        "[REQUESTED]"
    } else if is_knock_only {
        "[ASK TO JOIN]"
    } else {
        "[JOIN]"
    };

    div()
        .id(SharedString::from(format!(
            "{id_prefix}-unjoined-{}",
            preview.room_id
        )))
        .when(!is_knocked, |el| el.cursor_pointer())
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .bg(mono_rgb(palette::BG_ELEVATED))
        .text_color(mono_rgb(palette::TEXT_MUTED))
        .when(!is_knocked, |el| {
            el.hover(|s| {
                s.bg(mono_rgb(palette::BG_HOVER))
                    .text_color(mono_rgb(palette::PURE_WHITE))
            })
            .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
            .on_click(cx.listener(move |this, _, _, _| {
                if is_knock_only {
                    this.dispatch(CoreCommand::KnockRoom {
                        room_id_or_alias: room_id_row.clone(),
                        via: via_row.clone(),
                        reason: None,
                    });
                } else {
                    this.dispatch(CoreCommand::JoinSpaceRoom {
                        room_id: room_id_row.clone(),
                        via: via_row.clone(),
                    });
                }
            }))
        })
        .flex()
        .items_center()
        .justify_between()
        .gap(px(row_gap))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .truncate()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(label_text_size))
                .child(SharedString::from(label)),
        )
        .child(
            div()
                .id(SharedString::from(format!(
                    "{id_prefix}-unjoined-join-{}",
                    preview.room_id
                )))
                .flex_shrink_0()
                .when(!is_knocked, |el| el.cursor_pointer())
                .px(px(spacing::SPACE_1))
                .py(px(1.0))
                .bg(mono_rgb(palette::BG_BASE))
                .text_color(mono_rgb(if is_knocked {
                    palette::TEXT_MUTED
                } else {
                    palette::TEXT_SECONDARY
                }))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .when(!is_knocked, |el| {
                    el.hover(|s| {
                        s.bg(mono_rgb(palette::BG_HOVER))
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .border_color(mono_rgb(palette::BORDER_STRONG))
                    })
                    .active(|s| {
                        s.bg(mono_rgb(palette::BG_VOID))
                            .border_color(mono_rgb(palette::BORDER_STRONG))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if is_knock_only {
                            this.dispatch(CoreCommand::KnockRoom {
                                room_id_or_alias: room_id_btn.clone(),
                                via: via_btn.clone(),
                                reason: None,
                            });
                        } else {
                            this.dispatch(CoreCommand::JoinSpaceRoom {
                                room_id: room_id_btn.clone(),
                                via: via_btn.clone(),
                            });
                        }
                    }))
                })
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .line_height(px(typography::LINE_HEIGHT_COMPACT))
                        .whitespace_nowrap()
                        .child(badge_text),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_room(name: &str, kind: RoomKind, is_direct: bool, is_invited: bool) -> RoomItem {
        RoomItem {
            id: format!("!{name}:example.org"),
            space_id: "space".to_owned(),
            name: name.to_owned(),
            topic: String::new(),
            kind,
            is_direct,
            dm_peer_mxid: None,
            is_encrypted: true,
            is_invited,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: None,
        }
    }

    fn make_space(id: &str, name: &str, code: &str, is_synthetic_dm_bucket: bool) -> SpaceItem {
        SpaceItem {
            id: id.to_owned(),
            name: name.to_owned(),
            code: code.to_owned(),
            is_synthetic_dm_bucket,
            child_room_ids: Vec::new(),
        }
    }

    fn make_preview(space_id: &str, name: &str, is_voice: bool) -> SpaceChildPreview {
        SpaceChildPreview {
            room_id: format!("!{name}:example.org"),
            space_id: space_id.to_owned(),
            name: name.to_owned(),
            topic: String::new(),
            is_voice,
            via: vec!["example.org".to_owned()],
            member_count: Some(3),
            join_rule: None,
        }
    }

    #[test]
    fn dm_view_exposes_direct_messages_header_even_with_zero_dms() {
        let empty: [RoomItem; 0] = [];
        let sections = partition_sidebar_sections(true, empty.iter());
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].0, "DIRECT MESSAGES");
        assert!(sections[0].1.is_empty());
    }

    #[test]
    fn dm_view_shows_only_direct_messages_header_when_only_dms_exist() {
        let rooms = [make_room("Sam", RoomKind::Text, true, false)];
        let sections = partition_sidebar_sections(true, rooms.iter());
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].0, "DIRECT MESSAGES");
        assert_eq!(sections[0].1.len(), 1);
        assert_eq!(sections[0].1[0].name, "Sam");
    }

    #[test]
    fn dm_view_labels_unparented_non_dm_rooms_as_rooms() {
        let rooms = [
            make_room("Sam", RoomKind::Text, true, false),
            make_room("ungrouped", RoomKind::Text, false, false),
        ];
        let sections = partition_sidebar_sections(true, rooms.iter());
        let headers: Vec<&str> = sections.iter().map(|(h, _)| *h).collect();
        assert_eq!(headers, vec!["DIRECT MESSAGES", "ROOMS"]);
        assert_eq!(sections[0].1.len(), 1);
        assert_eq!(sections[1].1.len(), 1);
        assert_eq!(sections[1].1[0].name, "ungrouped");

        // Even with 0 DMs, DIRECT MESSAGES remains above unparented ROOMS.
        let unparented_only = [make_room("orphan", RoomKind::Text, false, false)];
        let sections_no_dm = partition_sidebar_sections(true, unparented_only.iter());
        let headers_no_dm: Vec<&str> = sections_no_dm.iter().map(|(h, _)| *h).collect();
        assert_eq!(headers_no_dm, vec!["DIRECT MESSAGES", "ROOMS"]);
        assert!(sections_no_dm[0].1.is_empty());
        assert_eq!(sections_no_dm[1].1.len(), 1);
    }

    #[test]
    fn space_view_renders_single_unified_channels_section_preserving_order() {
        // 0 rooms still exposes CHANNELS cleanly so users can click '+'.
        let empty: [RoomItem; 0] = [];
        let empty_sections = partition_sidebar_sections(false, empty.iter());
        assert_eq!(empty_sections.len(), 1);
        assert_eq!(empty_sections[0].0, "CHANNELS");
        assert!(empty_sections[0].1.is_empty());

        // Text-only space uses CHANNELS.
        let text_only = [make_room("general", RoomKind::Text, false, false)];
        let sections_text = partition_sidebar_sections(false, text_only.iter());
        let headers_text: Vec<&str> = sections_text.iter().map(|(h, _)| *h).collect();
        assert_eq!(headers_text, vec!["CHANNELS"]);
        assert_eq!(sections_text[0].1.len(), 1);

        // Voice-only space uses CHANNELS.
        let voice_only = [make_room("Lounge", RoomKind::Voice, false, false)];
        let sections_voice = partition_sidebar_sections(false, voice_only.iter());
        let headers_voice: Vec<&str> = sections_voice.iter().map(|(h, _)| *h).collect();
        assert_eq!(headers_voice, vec!["CHANNELS"]);
        assert_eq!(sections_voice[0].1.len(), 1);

        // Mixed text and voice remain in exact input order inside a single CHANNELS section.
        let mixed = [
            make_room("Lounge", RoomKind::Voice, false, false),
            make_room("general", RoomKind::Text, false, false),
            make_room("dev", RoomKind::Text, false, false),
        ];
        let sections_mixed = partition_sidebar_sections(false, mixed.iter());
        let headers_mixed: Vec<&str> = sections_mixed.iter().map(|(h, _)| *h).collect();
        assert_eq!(headers_mixed, vec!["CHANNELS"]);
        let names: Vec<&str> = sections_mixed[0]
            .1
            .iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(names, vec!["Lounge", "general", "dev"]);
    }

    #[test]
    fn space_unified_channels_preserves_msc1772_voice_before_text_order() {
        let mut space = make_space("!ops:example.org", "Ops", "OP", false);
        space.child_room_ids = vec![
            "!voice-stage:example.org".to_owned(),
            "!general:example.org".to_owned(),
        ];

        let mut text_room = make_room("general", RoomKind::Text, false, false);
        text_room.id = "!general:example.org".to_owned();
        text_room.space_id = "!ops:example.org".to_owned();

        let mut voice_room = make_room("Voice Stage", RoomKind::Voice, false, false);
        voice_room.id = "!voice-stage:example.org".to_owned();
        voice_room.space_id = "!ops:example.org".to_owned();

        // Store rooms as [Text, Voice] in `state.rooms` to prove `child_room_ids` governs order.
        let rooms = vec![text_room, voice_room];
        let ordered = ordered_rooms_for_space("!ops:example.org", Some(&space), &rooms, false);
        let sections = partition_sidebar_sections_with_unjoined(
            "!ops:example.org",
            false,
            ordered.into_iter(),
            &[],
        );

        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].header, "CHANNELS");
        let channel_kinds_and_ids: Vec<(RoomKind, &str)> = sections[0]
            .joined
            .iter()
            .map(|r| (r.kind, r.id.as_str()))
            .collect();
        assert_eq!(
            channel_kinds_and_ids,
            vec![
                (RoomKind::Voice, "!voice-stage:example.org"),
                (RoomKind::Text, "!general:example.org"),
            ]
        );
    }

    #[test]
    fn space_rail_partitions_guaranteed_dm_bucket_at_index_zero_from_regular_spaces() {
        let spaces = vec![
            make_space(SYNTHETIC_DM_SPACE_ID, "Direct Messages", "DM", true),
            make_space("!space1:example.org", "Ratrix", "RX", false),
            make_space("!space2:example.org", "Rust", "RS", false),
        ];
        let (dm_spaces, regular_spaces) = partition_space_rail(&spaces);
        assert_eq!(dm_spaces.len(), 1);
        assert_eq!(dm_spaces[0].id, SYNTHETIC_DM_SPACE_ID);
        assert_eq!(regular_spaces.len(), 2);
        assert_eq!(regular_spaces[0].id, "!space1:example.org");
        assert_eq!(regular_spaces[1].id, "!space2:example.org");
    }

    #[test]
    fn customize_space_button_visible_only_for_real_spaces() {
        let dm_space = make_space(SYNTHETIC_DM_SPACE_ID, "Direct Messages", "DM", true);
        let real_space = make_space("!space1:example.org", "Ratrix", "RX", false);

        assert!(should_show_customize_space_button(
            &real_space.id,
            Some(&real_space)
        ));
        assert!(!should_show_customize_space_button(
            SYNTHETIC_DM_SPACE_ID,
            Some(&dm_space)
        ));
        assert!(!should_show_customize_space_button("", None));
        assert!(!should_show_customize_space_button(
            "!missing:example.org",
            None
        ));
        assert!(!should_show_customize_space_button(
            "!synthetic-override:example.org",
            Some(&dm_space)
        ));
    }

    #[test]
    fn ordered_rooms_for_space_follows_msc1772_child_room_ids_order() {
        let mut space = make_space("!ops:example.org", "Ops", "OP", false);
        space.child_room_ids = vec![
            "!second:example.org".to_owned(),
            "!first:example.org".to_owned(),
        ];

        let mut r1 = make_room("first", RoomKind::Text, false, false);
        r1.id = "!first:example.org".to_owned();
        r1.space_id = "!ops:example.org".to_owned();
        let mut r2 = make_room("second", RoomKind::Text, false, false);
        r2.id = "!second:example.org".to_owned();
        r2.space_id = "!ops:example.org".to_owned();
        let mut r3 = make_room("extra", RoomKind::Voice, false, false);
        r3.id = "!extra:example.org".to_owned();
        r3.space_id = "!ops:example.org".to_owned();

        let rooms = vec![r1, r2, r3];
        let ordered = ordered_rooms_for_space("!ops:example.org", Some(&space), &rooms, false);
        let ids: Vec<&str> = ordered.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "!second:example.org",
                "!first:example.org",
                "!extra:example.org"
            ]
        );
    }

    #[test]
    fn real_space_unjoined_previews_populate_unified_channels_section_in_order() {
        let space_id = "!ops:example.org";
        let previews = [
            make_preview(space_id, "lounge", true),
            make_preview(space_id, "general", false),
            make_preview(space_id, "alerts", false),
        ];

        let collected = collect_unjoined_space_previews(space_id, false, &previews);
        assert_eq!(collected.len(), 3);
        assert_eq!(format_unjoined_preview_label(collected[0]), "◈ lounge");
        assert_eq!(format_unjoined_preview_label(collected[1]), "# general");
        assert_eq!(format_unjoined_preview_label(collected[2]), "# alerts");

        let empty_joined: [RoomItem; 0] = [];
        let voice_only_previews = [make_preview(space_id, "war-room", true)];
        let voice_sections = partition_sidebar_sections_with_unjoined(
            space_id,
            false,
            empty_joined.iter(),
            &voice_only_previews,
        );
        let voice_headers: Vec<&str> = voice_sections.iter().map(|s| s.header).collect();
        assert_eq!(voice_headers, vec!["CHANNELS"]);
        assert!(voice_sections[0].joined.is_empty());
        assert_eq!(voice_sections[0].unjoined.len(), 1);
        assert_eq!(voice_sections[0].unjoined[0].name, "war-room");

        let text_only_previews = [make_preview(space_id, "announcements", false)];
        let text_sections = partition_sidebar_sections_with_unjoined(
            space_id,
            false,
            empty_joined.iter(),
            &text_only_previews,
        );
        let text_headers: Vec<&str> = text_sections.iter().map(|s| s.header).collect();
        assert_eq!(text_headers, vec!["CHANNELS"]);
        assert!(text_sections[0].joined.is_empty());
        assert_eq!(text_sections[0].unjoined.len(), 1);
        assert!(!text_sections[0].is_empty());
    }

    #[test]
    fn dm_view_returns_zero_unjoined_space_previews() {
        let previews = [
            make_preview(SYNTHETIC_DM_SPACE_ID, "general", false),
            make_preview(SYNTHETIC_DM_SPACE_ID, "lounge", true),
        ];

        let dm_previews = collect_unjoined_space_previews(SYNTHETIC_DM_SPACE_ID, true, &previews);
        assert!(dm_previews.is_empty());

        // Even if is_dm_view were passed as false, SYNTHETIC_DM_SPACE_ID and empty space IDs
        // never expose unjoined Space previews.
        let synthetic_previews =
            collect_unjoined_space_previews(SYNTHETIC_DM_SPACE_ID, false, &previews);
        assert!(synthetic_previews.is_empty());

        let empty_previews = collect_unjoined_space_previews("", false, &previews);
        assert!(empty_previews.is_empty());

        let dms = [make_room("Sam", RoomKind::Text, true, false)];
        let sections = partition_sidebar_sections_with_unjoined(
            SYNTHETIC_DM_SPACE_ID,
            true,
            dms.iter(),
            &previews,
        );
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].header, "DIRECT MESSAGES");
        assert_eq!(sections[0].joined.len(), 1);
        assert!(sections[0].unjoined.is_empty());
    }

    #[test]
    fn sidebar_space_title_normalizes_synthetic_dm_bucket_to_direct_messages() {
        let dm_space = make_space(SYNTHETIC_DM_SPACE_ID, "DIRECT & UNGROUPED", "DM", true);
        let real_space = make_space("!space1:example.org", "Ratrix", "RX", false);

        assert_eq!(
            resolve_sidebar_space_title(SYNTHETIC_DM_SPACE_ID, Some(&dm_space)),
            "DIRECT MESSAGES"
        );
        assert_eq!(
            resolve_sidebar_space_title("!any:example.org", Some(&dm_space)),
            "DIRECT MESSAGES"
        );
        assert_eq!(
            resolve_sidebar_space_title("!space1:example.org", Some(&real_space)),
            "Ratrix"
        );
        assert_eq!(resolve_sidebar_space_title("", None), "Spaces");
    }

    #[test]
    fn sidebar_room_list_cache_hits_on_unchanged_revision_and_invalidates_on_dm_changes() {
        use std::{collections::BTreeMap, sync::Arc};

        use ratrix_core::{
            state::{ActiveCallMember, CallNotificationType, IncomingCallState},
            AppState, DmPeerStatus,
        };

        use super::SidebarRoomListCache;
        use crate::rtc_bridge::{UiCallConnectionState, UiRtcState};

        let mut cache = SidebarRoomListCache::new();
        let mut state = AppState::empty_logged_out();
        let dm_space = make_space(SYNTHETIC_DM_SPACE_ID, "DIRECT & UNGROUPED", "DM", true);
        state.spaces = Arc::new(vec![dm_space]);
        state.active_space_id = SYNTHETIC_DM_SPACE_ID.to_owned();

        let mut dm_alice = make_room("Alice", RoomKind::Text, true, false);
        dm_alice.id = "!dm-alice:hs".to_owned();
        dm_alice.space_id = SYNTHETIC_DM_SPACE_ID.to_owned();
        dm_alice.dm_peer_mxid = Some("@alice:hs".to_owned());
        dm_alice.last_activity_ts = Some(1_000);

        let mut dm_bob = make_room("Bob", RoomKind::Text, true, false);
        dm_bob.id = "!dm-bob:hs".to_owned();
        dm_bob.space_id = SYNTHETIC_DM_SPACE_ID.to_owned();
        dm_bob.dm_peer_mxid = Some("@bob:hs".to_owned());
        dm_bob.last_activity_ts = Some(2_000);

        // Duplicate invited DM for Bob should be deduped in favor of joined dm_bob.
        let mut dm_bob_dup = make_room("Bob (dup)", RoomKind::Text, true, true);
        dm_bob_dup.id = "!dm-bob-dup:hs".to_owned();
        dm_bob_dup.space_id = SYNTHETIC_DM_SPACE_ID.to_owned();
        dm_bob_dup.dm_peer_mxid = Some("@bob:hs".to_owned());

        state.rooms = Arc::new(vec![dm_alice, dm_bob, dm_bob_dup]);
        state.dm_peer_statuses = BTreeMap::from([
            ("!dm-alice:hs".to_owned(), DmPeerStatus::Joined),
            ("!dm-bob:hs".to_owned(), DmPeerStatus::Joined),
        ]);

        let state_arc = Arc::new(state.clone());
        let rtc_arc = Arc::new(UiRtcState::default());

        // First call computes & caches: Bob (ts=2000) before Alice (ts=1000), dup removed.
        let idx1 =
            cache.resolve_indices_for_arc(&state_arc, &rtc_arc, SYNTHETIC_DM_SPACE_ID, true, 5_000);
        let ids1: Vec<&str> = idx1
            .iter()
            .map(|&i| state_arc.rooms[i].id.as_str())
            .collect();
        assert_eq!(ids1, vec!["!dm-bob:hs", "!dm-alice:hs"]);
        assert_eq!(cache.misses(), 1);
        assert_eq!(cache.hits(), 0);
        let rev1 = cache.revision();

        // Repeated 60 Hz calls with identical Arcs hit the O(1) fast path.
        let idx2 =
            cache.resolve_indices_for_arc(&state_arc, &rtc_arc, SYNTHETIC_DM_SPACE_ID, true, 5_016);
        assert!(Arc::ptr_eq(&idx1, &idx2));
        assert_eq!(cache.misses(), 1);
        assert_eq!(cache.hits(), 1);
        assert_eq!(cache.revision(), rev1);

        // 1. Incoming ring on Alice immediately invalidates and promotes Alice to Tier 0.
        let mut state_ring = state.clone();
        state_ring.incoming_call = Some(IncomingCallState {
            event_id: "$ring-evt:hs".to_owned(),
            room_id: "!dm-alice:hs".to_owned(),
            room_name: "Alice".to_owned(),
            is_direct: true,
            caller_user_id: "@alice:hs".to_owned(),
            caller_display_name: "Alice".to_owned(),
            notification_type: CallNotificationType::Ring,
            received_ts_ms: 6_000,
            expires_at_ms: 66_000,
            silenced: false,
        });
        let state_ring_arc = Arc::new(state_ring);
        let idx_ring = cache.resolve_indices_for_arc(
            &state_ring_arc,
            &rtc_arc,
            SYNTHETIC_DM_SPACE_ID,
            true,
            6_000,
        );
        let ids_ring: Vec<&str> = idx_ring
            .iter()
            .map(|&i| state_ring_arc.rooms[i].id.as_str())
            .collect();
        assert_eq!(ids_ring, vec!["!dm-alice:hs", "!dm-bob:hs"]);
        assert_eq!(cache.misses(), 2);
        assert!(cache.revision() > rev1);

        // 2. Updating last_activity_ts on Alice (without ring) invalidates and re-sorts.
        let mut state_ts = state.clone();
        Arc::make_mut(&mut state_ts.rooms)[0].last_activity_ts = Some(9_000);
        let state_ts_arc = Arc::new(state_ts);
        let rev_before_ts = cache.revision();
        let idx_ts = cache.resolve_indices_for_arc(
            &state_ts_arc,
            &rtc_arc,
            SYNTHETIC_DM_SPACE_ID,
            true,
            7_000,
        );
        let ids_ts: Vec<&str> = idx_ts
            .iter()
            .map(|&i| state_ts_arc.rooms[i].id.as_str())
            .collect();
        assert_eq!(ids_ts, vec!["!dm-alice:hs", "!dm-bob:hs"]);
        assert!(cache.revision() > rev_before_ts);

        // 3. Adding a new room invalidates immediately.
        let mut state_added = state.clone();
        let mut dm_carol = make_room("Carol", RoomKind::Text, true, false);
        dm_carol.id = "!dm-carol:hs".to_owned();
        dm_carol.space_id = SYNTHETIC_DM_SPACE_ID.to_owned();
        dm_carol.dm_peer_mxid = Some("@carol:hs".to_owned());
        dm_carol.last_activity_ts = Some(5_000);
        Arc::make_mut(&mut state_added.rooms).push(dm_carol);
        let state_added_arc = Arc::new(state_added);
        let rev_before_add = cache.revision();
        let idx_added = cache.resolve_indices_for_arc(
            &state_added_arc,
            &rtc_arc,
            SYNTHETIC_DM_SPACE_ID,
            true,
            8_000,
        );
        let ids_added: Vec<&str> = idx_added
            .iter()
            .map(|&i| state_added_arc.rooms[i].id.as_str())
            .collect();
        assert_eq!(
            ids_added,
            vec!["!dm-carol:hs", "!dm-bob:hs", "!dm-alice:hs"]
        );
        assert!(cache.revision() > rev_before_add);

        // 4. Active call participants on Alice promote Alice to Tier 1 and invalidate.
        let mut state_call = state.clone();
        state_call.active_call_members.insert(
            "!dm-alice:hs".to_owned(),
            vec![ActiveCallMember {
                user_id: "@alice:hs".to_owned(),
                device_id: "DEV1".to_owned(),
                display_name: Some("Alice".to_owned()),
                avatar_url: None,
                created_ts_ms: 8_500,
                expires_ms: 60_000,
            }],
        );
        let state_call_arc = Arc::new(state_call);
        let rtc_active = UiRtcState {
            connection: UiCallConnectionState::Connected,
            active_room_id: Some("!dm-alice:hs".to_owned()),
            ..Default::default()
        };
        let rtc_active_arc = Arc::new(rtc_active);
        let rev_before_call = cache.revision();
        let idx_call = cache.resolve_indices_for_arc(
            &state_call_arc,
            &rtc_active_arc,
            SYNTHETIC_DM_SPACE_ID,
            true,
            9_000,
        );
        let ids_call: Vec<&str> = idx_call
            .iter()
            .map(|&i| state_call_arc.rooms[i].id.as_str())
            .collect();
        assert_eq!(ids_call, vec!["!dm-alice:hs", "!dm-bob:hs"]);
        assert!(cache.revision() > rev_before_call);
    }

    #[test]
    fn cached_sidebar_gate_skips_unrelated_video_and_telemetry_ticks_and_invalidates_on_sidebar_change(
    ) {
        use ratrix_core::{AppState, AuthState, LayoutMode, RoomKind, SessionMeta};

        use super::{
            compute_sidebar_cache_fingerprint, SidebarCacheGate, SidebarFingerprintInputs,
        };
        use crate::rtc_bridge::{UiCallConnectionState, UiCallTelemetry, UiRtcState};

        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(SessionMeta {
            user_id: "@me:hs".to_owned(),
            homeserver_url: "https://hs".to_owned(),
            device_id: "DEVME".to_owned(),
            cross_signing_ready: true,
        });
        state.active_space_id = "!space:hs".to_owned();
        state.active_room_id = "!voice:hs".to_owned();
        let mut voice_room = make_room("Voice", RoomKind::Voice, false, false);
        voice_room.id = "!voice:hs".to_owned();
        voice_room.space_id = "!space:hs".to_owned();
        let mut chat_room = make_room("General", RoomKind::Text, false, false);
        chat_room.id = "!chat:hs".to_owned();
        chat_room.space_id = "!space:hs".to_owned();
        state.rooms = Arc::new(vec![voice_room, chat_room]);

        let mut rtc = UiRtcState {
            connection: UiCallConnectionState::Connected,
            active_room_id: Some("!voice:hs".to_owned()),
            ..Default::default()
        };
        let avatar_tag = |_: &str| 0u8;

        // Verify both Layout A and Layout B cached sidebar gates stay completely clean across
        // 60 simulated video-frame / shell / telemetry ticks while viewing the active call room.
        for layout in [LayoutMode::LayoutA, LayoutMode::LayoutB] {
            state.layout = layout;
            let mut gate = SidebarCacheGate::new();

            // 60 Hz video ticks + changing video/audio telemetry (FPS/bitrate/RTT/loss) MUST NOT
            // invalidate the cached sidebar in either layout.
            rtc.telemetry.rtt_ms = Some(20);
            let initial_fp = compute_sidebar_cache_fingerprint(&SidebarFingerprintInputs {
                state: &state,
                rtc: &rtc,
                local_speaking: false,
                dm_modal_open: false,
                create_space_modal_open: false,
                room_modal_open: false,
                quick_switcher_open: false,
                space_header_active: false,
                voice_details_open: false,
                open_mixer_participant_id: None,
                now_ms: 10_000,
                avatar_state_tag: &avatar_tag,
            });
            gate.record_rendered(initial_fp);

            for tick in 0..60u32 {
                rtc.telemetry = UiCallTelemetry {
                    rtt_ms: Some(20 + tick),
                    packet_loss_pct: (tick % 5) as f32 * 0.1,
                    fps: 60.0 - (tick % 3) as f32,
                    video_bitrate_kbps: 4_000 + tick * 25,
                    audio_bitrate_kbps: 64 + (tick % 4),
                    ..Default::default()
                };
                let fp = compute_sidebar_cache_fingerprint(&SidebarFingerprintInputs {
                    state: &state,
                    rtc: &rtc,
                    local_speaking: false,
                    dm_modal_open: false,
                    create_space_modal_open: false,
                    room_modal_open: false,
                    quick_switcher_open: false,
                    space_header_active: false,
                    voice_details_open: false,
                    open_mixer_participant_id: None,
                    now_ms: 10_000 + u64::from(tick) * 16,
                    avatar_state_tag: &avatar_tag,
                });
                assert!(
                    !gate.observe_fingerprint(fp),
                    "sidebar must not invalidate on unrelated tick {tick} in {layout:?}"
                );
            }
            assert_eq!(gate.invalidations(), 0);
            assert_eq!(gate.skips(), 60);

            // Unread badge change in a sidebar room MUST invalidate immediately.
            Arc::make_mut(&mut state.rooms)[1].unread_count = 3;
            let unread_fp = compute_sidebar_cache_fingerprint(&SidebarFingerprintInputs {
                state: &state,
                rtc: &rtc,
                local_speaking: false,
                dm_modal_open: false,
                create_space_modal_open: false,
                room_modal_open: false,
                quick_switcher_open: false,
                space_header_active: false,
                voice_details_open: false,
                open_mixer_participant_id: None,
                now_ms: 11_000,
                avatar_state_tag: &avatar_tag,
            });
            assert!(gate.observe_fingerprint(unread_fp));
            assert_eq!(gate.invalidations(), 1);
            Arc::make_mut(&mut state.rooms)[1].unread_count = 0;

            // Toggling local speaking state in an active call MUST invalidate immediately.
            let speaking_fp = compute_sidebar_cache_fingerprint(&SidebarFingerprintInputs {
                state: &state,
                rtc: &rtc,
                local_speaking: true,
                dm_modal_open: false,
                create_space_modal_open: false,
                room_modal_open: false,
                quick_switcher_open: false,
                space_header_active: false,
                voice_details_open: false,
                open_mixer_participant_id: None,
                now_ms: 11_016,
                avatar_state_tag: &avatar_tag,
            });
            assert!(gate.observe_fingerprint(speaking_fp));
            assert_eq!(gate.invalidations(), 2);
        }

        // In Layout A when viewing a DIFFERENT room than the active call, the docked mini call
        // bar renders outside the cached room tree, so 1 Hz `rtt_ms` jitter MUST NOT invalidate
        // the cached sidebar `CachedView`.
        state.layout = LayoutMode::LayoutA;
        state.active_room_id = "!chat:hs".to_owned();
        let mut mini_gate = SidebarCacheGate::new();
        rtc.telemetry.rtt_ms = Some(25);
        let fp_a = compute_sidebar_cache_fingerprint(&SidebarFingerprintInputs {
            state: &state,
            rtc: &rtc,
            local_speaking: false,
            dm_modal_open: false,
            create_space_modal_open: false,
            room_modal_open: false,
            quick_switcher_open: false,
            space_header_active: false,
            voice_details_open: false,
            open_mixer_participant_id: None,
            now_ms: 12_000,
            avatar_state_tag: &avatar_tag,
        });
        mini_gate.record_rendered(fp_a);
        rtc.telemetry.rtt_ms = Some(148);
        rtc.telemetry.packet_loss_pct = 4.5;
        let fp_b = compute_sidebar_cache_fingerprint(&SidebarFingerprintInputs {
            state: &state,
            rtc: &rtc,
            local_speaking: false,
            dm_modal_open: false,
            create_space_modal_open: false,
            room_modal_open: false,
            quick_switcher_open: false,
            space_header_active: false,
            voice_details_open: false,
            open_mixer_participant_id: None,
            now_ms: 13_000,
            avatar_state_tag: &avatar_tag,
        });
        assert_eq!(fp_a, fp_b);
        assert!(!mini_gate.observe_fingerprint(fp_b));
    }

    #[test]
    fn cached_sidebar_observer_hits_o1_pointer_fast_path_and_reacts_to_server_mutes() {
        use ratrix_core::{
            AppState, AuthState, LayoutMode, RoomKind, RoomMemberItem, RoomMemberMembership,
            RoomMemberRole, RoomMembersSnapshot, SessionMeta,
        };

        use super::{
            compute_sidebar_cache_fingerprint_with_expiry, SidebarCacheGate,
            SidebarFingerprintInputs, SidebarUiSnapshot,
        };
        use crate::rtc_bridge::{UiCallConnectionState, UiRtcState};

        let mut base_state = AppState::empty_logged_out();
        base_state.layout = LayoutMode::LayoutA;
        base_state.auth = AuthState::LoggedIn(SessionMeta {
            user_id: "@me:hs".to_owned(),
            homeserver_url: "https://hs".to_owned(),
            device_id: "DEVME".to_owned(),
            cross_signing_ready: true,
        });
        base_state.active_space_id = "!space:hs".to_owned();
        base_state.active_room_id = "!chat:hs".to_owned();
        let mut voice_room = make_room("Voice", RoomKind::Voice, false, false);
        voice_room.id = "!voice:hs".to_owned();
        voice_room.space_id = "!space:hs".to_owned();
        base_state.rooms = Arc::new(vec![voice_room]);
        Arc::make_mut(&mut base_state.room_members).insert(
            "!voice:hs".to_owned(),
            Arc::new(RoomMembersSnapshot {
                members: vec![RoomMemberItem {
                    user_id: "@bob:hs".to_owned(),
                    display_name: "Bob".to_owned(),
                    avatar_url: None,
                    membership: RoomMemberMembership::Joined,
                    power_level: 0,
                    role: RoomMemberRole::Member,
                }],
                events_default: 0,
                ..Default::default()
            }),
        );

        let base_rtc = UiRtcState {
            connection: UiCallConnectionState::Connected,
            active_room_id: Some("!voice:hs".to_owned()),
            ..Default::default()
        };
        let state_arc = Arc::new(base_state.clone());
        let rtc_arc = Arc::new(base_rtc.clone());
        let ui_snapshot = SidebarUiSnapshot {
            local_speaking: false,
            dm_modal_open: false,
            create_space_modal_open: false,
            room_modal_open: false,
            quick_switcher_open: false,
            space_header_active: false,
            voice_details_open: false,
            open_mixer_participant_hash: hash_optional_str(None),
            media_assets_len: 0,
            media_assets_bytes: 0,
        };
        let avatar_tag = |_: &str| 0u8;

        let make_fp = |s: &AppState, r: &UiRtcState, speaking: bool, now_ms: u64| {
            compute_sidebar_cache_fingerprint_with_expiry(&SidebarFingerprintInputs {
                state: s,
                rtc: r,
                local_speaking: speaking,
                dm_modal_open: false,
                create_space_modal_open: false,
                room_modal_open: false,
                quick_switcher_open: false,
                space_header_active: false,
                voice_details_open: false,
                open_mixer_participant_id: None,
                now_ms,
                avatar_state_tag: &avatar_tag,
            })
        };

        let mut gate = SidebarCacheGate::new();
        let mut hash_calls = 0u64;

        // First observe computes fingerprint once and stores Arc weak refs + UI snapshot.
        assert!(gate.observe_with_fast_path(
            &state_arc,
            &rtc_arc,
            ui_snapshot.clone(),
            10_000,
            || {
                hash_calls += 1;
                make_fp(&state_arc, &rtc_arc, false, 10_000)
            }
        ));
        assert_eq!(hash_calls, 1);
        assert_eq!(gate.fast_path_hits(), 0);
        assert_eq!(gate.invalidations(), 1);

        // 60 consecutive observes with identical Arcs & UI snapshot hit O(1) pointer fast-path:
        // compute_fingerprint closure MUST NOT run at all.
        for tick in 1..=60u64 {
            assert!(!gate.observe_with_fast_path(
                &state_arc,
                &rtc_arc,
                ui_snapshot.clone(),
                10_000 + tick * 16,
                || {
                    hash_calls += 1;
                    make_fp(&state_arc, &rtc_arc, false, 10_000 + tick * 16)
                }
            ));
        }
        assert_eq!(hash_calls, 1, "O(1) fast-path must skip full hashing");
        assert_eq!(gate.fast_path_hits(), 60);
        assert_eq!(gate.invalidations(), 1);

        // 1 Hz RTT jitter creates a new Arc<UiRtcState>, falls through fast-path once,
        // computes identical fingerprint (rtt_ms excluded), and MUST NOT invalidate.
        let mut rtt_rtc = base_rtc.clone();
        rtt_rtc.telemetry.rtt_ms = Some(77);
        let rtt_rtc_arc = Arc::new(rtt_rtc);
        assert!(!gate.observe_with_fast_path(
            &state_arc,
            &rtt_rtc_arc,
            ui_snapshot.clone(),
            11_000,
            || {
                hash_calls += 1;
                make_fp(&state_arc, &rtt_rtc_arc, false, 11_000)
            }
        ));
        assert_eq!(hash_calls, 2);
        assert_eq!(gate.invalidations(), 1);

        // Server-muting local user (`mic_force_muted_by_room`) MUST invalidate immediately.
        let mut force_muted_rtc = base_rtc.clone();
        force_muted_rtc.mic_force_muted_by_room = true;
        let force_muted_rtc_arc = Arc::new(force_muted_rtc);
        assert!(gate.observe_with_fast_path(
            &state_arc,
            &force_muted_rtc_arc,
            ui_snapshot.clone(),
            11_100,
            || {
                hash_calls += 1;
                make_fp(&state_arc, &force_muted_rtc_arc, false, 11_100)
            }
        ));
        assert_eq!(gate.invalidations(), 2);

        // Server-muting a room member (`power_level < events_default`) in `state.room_members`
        // MUST invalidate immediately.
        let mut muted_member_state = base_state.clone();
        let snap = Arc::make_mut(
            Arc::make_mut(&mut muted_member_state.room_members)
                .get_mut("!voice:hs")
                .expect("voice room members"),
        );
        snap.members[0].power_level = -1;
        let muted_member_state_arc = Arc::new(muted_member_state);
        assert!(gate.observe_with_fast_path(
            &muted_member_state_arc,
            &force_muted_rtc_arc,
            ui_snapshot,
            11_200,
            || {
                hash_calls += 1;
                make_fp(&muted_member_state_arc, &force_muted_rtc_arc, false, 11_200)
            }
        ));
        assert_eq!(gate.invalidations(), 3);
    }
}
