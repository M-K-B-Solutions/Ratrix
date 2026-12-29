//! Bounded `flume` channel bridge and background Tokio `CoreActor<B>`.

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use tokio::{
    sync::{mpsc, watch},
    task::{JoinHandle, JoinSet},
};

use crate::{
    backend::{
        BackendError, CreateRoomRequest, CreateSpaceChannelRequest, EditMessageRequest,
        LoginConfig, MatrixBackend, OAuthLoginConfig, RestoreConfig, SendAttachmentRequest,
        SendMessageRequest, SendStickerRequest, SendVoiceNoteRequest,
    },
    cache::SplitMediaCache,
    domain::{
        should_publish_offline_on_shutdown, LocalCallModerationUpdate, RoomDraft,
        SelectableUserStatus,
    },
    image_pack::{ImagePack, ImagePackEntry},
    protocol::{BackendEffect, BackendEvent, CoreCommand, CoreEvent, ReduceOutcome},
    soundboard_pack::{SoundboardClipEntry, SoundboardPack},
    state::{AppState, CallNotificationType},
};

/// Maximum encrypted private image attachment size (16 MiB) decoded into inline UI previews.
pub const MAX_PRIVATE_IMAGE_PREVIEW_BYTES: usize = 16 * 1024 * 1024;

/// Bounded channel capacity between GPUI foreground thread and Tokio background actor.
pub const BOUNDED_CHANNEL_CAPACITY: usize = 256;

/// Internal bounded channel capacity for normalized `MatrixBackend` stream events.
pub const BACKEND_EVENT_CAPACITY: usize = 512;

/// Bounded queue capacity for serialized room image-pack / soundboard state writes.
pub const PACK_WRITE_CHANNEL_CAPACITY: usize = 64;

/// Bounded queue capacity for pack upload completion / write-finished notifications back to `CoreActor`.
pub const PACK_ACTOR_MSG_CHANNEL_CAPACITY: usize = 128;

/// Maximum number of already-queued `BackendEvent`s drained and reduced per
/// coalesced `CoreEvent::StateChanged` publication.
pub const MAX_COALESCE_BATCH: usize = 32;

/// Foreground UI half of the bounded `flume` bridge (zero `tokio` or `matrix-sdk` coupling).
#[derive(Clone)]
pub struct UiBridge {
    pub cmd_tx: flume::Sender<CoreCommand>,
    pub evt_rx: flume::Receiver<CoreEvent>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
}

impl UiBridge {
    /// Non-blocking command dispatch suitable for GPUI click and keystroke handlers.
    pub fn send(&self, cmd: CoreCommand) {
        if let Err(err) = self.cmd_tx.try_send(cmd) {
            tracing::warn!(
                ?err,
                "Dropped CoreCommand because bounded core channel is full or closed"
            );
        }
    }

    /// Signals the background actor to begin bounded shutdown immediately, even if its
    /// UI event channel is full or the UI is no longer draining events.
    pub fn request_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// Consumes the UI bridge for shutdown: drops the UI event receiver and shutdown
    /// sender, then returns the command sender for a bounded final `Shutdown` dispatch.
    pub fn into_shutdown_sender(self) -> flume::Sender<CoreCommand> {
        let UiBridge {
            cmd_tx,
            evt_rx,
            shutdown_tx,
        } = self;
        drop(evt_rx);
        drop(shutdown_tx);
        cmd_tx
    }
}

/// Background Tokio worker half of the bounded `flume` bridge.
pub struct CoreWorkerEndpoints {
    pub cmd_rx: flume::Receiver<CoreCommand>,
    pub evt_tx: flume::Sender<CoreEvent>,
    pub shutdown_rx: tokio::sync::watch::Receiver<bool>,
}

/// Creates the bounded `CoreCommand` and `CoreEvent` channel pair.
pub fn create_bridge() -> (UiBridge, CoreWorkerEndpoints) {
    let (cmd_tx, cmd_rx) = flume::bounded(BOUNDED_CHANNEL_CAPACITY);
    let (evt_tx, evt_rx) = flume::bounded(BOUNDED_CHANNEL_CAPACITY);
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    (
        UiBridge {
            cmd_tx,
            evt_rx,
            shutdown_tx,
        },
        CoreWorkerEndpoints {
            cmd_rx,
            evt_tx,
            shutdown_rx,
        },
    )
}

async fn wait_for_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    if *shutdown_rx.borrow() {
        return;
    }
    loop {
        match shutdown_rx.changed().await {
            Ok(()) => {
                if *shutdown_rx.borrow() {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}

async fn send_ui_event(
    ui_evt_tx: &flume::Sender<CoreEvent>,
    event: CoreEvent,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    if *shutdown_rx.borrow() {
        return false;
    }
    tokio::select! {
        biased;
        res = ui_evt_tx.send_async(event) => res.is_ok(),
        _ = shutdown_rx.changed() => false,
    }
}

/// Runs the background core actor loop on the dedicated Tokio runtime, multiplexing
/// foreground [`CoreCommand`]s and asynchronous [`BackendEvent`]s through pure reducers.
pub async fn run_core_actor<B: MatrixBackend>(
    state: AppState,
    backend: Arc<B>,
    endpoints: CoreWorkerEndpoints,
) {
    run_core_actor_with_cache(
        state,
        backend,
        SplitMediaCache::new_ephemeral_ram_only(),
        endpoints,
    )
    .await;
}

/// Runs the background core actor loop with an explicit [`SplitMediaCache`] instance.
pub async fn run_core_actor_with_cache<B: MatrixBackend>(
    state: AppState,
    backend: Arc<B>,
    media_cache: Arc<SplitMediaCache>,
    endpoints: CoreWorkerEndpoints,
) {
    run_core_actor_with_cache_and_draft_sink(state, backend, media_cache, endpoints, None).await;
}

/// Runs the background core actor loop with an explicit [`SplitMediaCache`] and an optional
/// `watch::Sender` notified whenever `state.room_drafts` changes for debounced persistence.
pub async fn run_core_actor_with_cache_and_draft_sink<B: MatrixBackend>(
    state: AppState,
    backend: Arc<B>,
    media_cache: Arc<SplitMediaCache>,
    endpoints: CoreWorkerEndpoints,
    draft_sink: Option<watch::Sender<BTreeMap<String, RoomDraft>>>,
) {
    run_core_actor_with_sinks(state, backend, media_cache, endpoints, draft_sink, None).await;
}

/// Runs the background core actor loop with an explicit [`SplitMediaCache`] and optional
/// `watch::Sender`s notified whenever `state.room_drafts` or
/// `state.system.minimize_to_tray_on_close` changes for persistence.
pub async fn run_core_actor_with_sinks<B: MatrixBackend>(
    state: AppState,
    backend: Arc<B>,
    media_cache: Arc<SplitMediaCache>,
    endpoints: CoreWorkerEndpoints,
    draft_sink: Option<watch::Sender<BTreeMap<String, RoomDraft>>>,
    minimize_to_tray_sink: Option<watch::Sender<bool>>,
) {
    run_core_actor_with_sinks_and_call_mod(
        state,
        backend,
        media_cache,
        endpoints,
        draft_sink,
        minimize_to_tray_sink,
        None,
    )
    .await;
}

/// Runs the background core actor loop with persistence sinks plus an optional bounded
/// `call_mod_sink` delivering immediate local membership/power-level updates to `ratrix-rtc`.
pub async fn run_core_actor_with_sinks_and_call_mod<B: MatrixBackend>(
    state: AppState,
    backend: Arc<B>,
    media_cache: Arc<SplitMediaCache>,
    endpoints: CoreWorkerEndpoints,
    draft_sink: Option<watch::Sender<BTreeMap<String, RoomDraft>>>,
    minimize_to_tray_sink: Option<watch::Sender<bool>>,
    call_mod_sink: Option<flume::Sender<LocalCallModerationUpdate>>,
) {
    run_core_actor_with_sinks_call_mod_and_status(
        state,
        backend,
        media_cache,
        endpoints,
        draft_sink,
        minimize_to_tray_sink,
        call_mod_sink,
        None,
    )
    .await;
}

/// Runs the background core actor loop with persistence sinks (including local pre-sync
/// [`SelectableUserStatus`] fallback) plus an optional bounded `call_mod_sink`.
#[allow(clippy::too_many_arguments)]
pub async fn run_core_actor_with_sinks_call_mod_and_status<B: MatrixBackend>(
    mut state: AppState,
    backend: Arc<B>,
    media_cache: Arc<SplitMediaCache>,
    endpoints: CoreWorkerEndpoints,
    draft_sink: Option<watch::Sender<BTreeMap<String, RoomDraft>>>,
    minimize_to_tray_sink: Option<watch::Sender<bool>>,
    call_mod_sink: Option<flume::Sender<LocalCallModerationUpdate>>,
    user_status_sink: Option<watch::Sender<SelectableUserStatus>>,
) {
    let CoreWorkerEndpoints {
        cmd_rx,
        evt_tx,
        mut shutdown_rx,
    } = endpoints;
    let (backend_evt_tx, backend_evt_rx) = flume::bounded::<BackendEvent>(BACKEND_EVENT_CAPACITY);
    let mut effect_tasks: JoinSet<()> = JoinSet::new();
    let (pack_tx_inner, pack_rx) = mpsc::channel::<PackWriteOp>(PACK_WRITE_CHANNEL_CAPACITY);
    let (pack_msg_tx, mut pack_msg_rx) =
        mpsc::channel::<PackActorMsg>(PACK_ACTOR_MSG_CHANNEL_CAPACITY);
    let mut pack_tx = Some(pack_tx_inner);
    let mut pack_writer_handle = Some(tokio::spawn(run_pack_writer_task(
        Arc::clone(&backend),
        backend_evt_tx.clone(),
        pack_msg_tx.clone(),
        pack_rx,
    )));
    let mut pack_coord = PackCoordinator::default();
    let mut last_synced_drafts = state.room_drafts.clone();
    let mut last_synced_minimize_to_tray = state.system.minimize_to_tray_on_close;
    let mut last_synced_user_status = state.user_status;
    let mut call_expiry_slot: CallExpiryTimerSlot = None;
    reconcile_call_expiry_timer(
        &mut call_expiry_slot,
        &state,
        crate::state::current_unix_ms(),
    );

    tracing::info!(
        layout = state.layout.code(),
        e2ee = state.e2ee.tag(),
        "ratrix-core background actor started"
    );

    loop {
        let mut suppress_draft_sink = false;
        let mut outcome = tokio::select! {
            biased;
            cmd_res = cmd_rx.recv_async() => {
                match cmd_res {
                    Ok(cmd) => {
                        suppress_draft_sink = matches!(cmd, CoreCommand::HydrateRoomDrafts { .. });
                        state.reduce_command(cmd)
                    }
                    Err(_) => {
                        tracing::info!("UI command sender closed; shutting down ratrix-core actor");
                        drop(call_expiry_slot.take());
                        drop(pack_msg_rx);
                        drain_shutdown(
                            &mut effect_tasks,
                            pack_tx.take(),
                            pack_writer_handle.take(),
                            &backend,
                            &media_cache,
                            matches!(state.auth, crate::domain::AuthState::LoggedIn(_)),
                            state.user_status,
                        )
                        .await;
                        break;
                    }
                }
            }
            bevt_res = backend_evt_rx.recv_async() => {
                match bevt_res {
                    Ok(bevt) => reduce_actor_backend_event(
                        &mut state,
                        bevt,
                        &mut pack_coord,
                        &mut suppress_draft_sink,
                        call_mod_sink.as_ref(),
                    ),
                    Err(_) => continue,
                }
            }
            Some(pack_msg) = pack_msg_rx.recv() => {
                handle_pack_actor_msg(
                    &state,
                    &mut pack_coord,
                    pack_tx.as_ref(),
                    &backend_evt_tx,
                    pack_msg,
                );
                continue;
            }
            _ = effect_tasks.join_next(), if !effect_tasks.is_empty() => {
                continue;
            }
            _ = wait_opt_call_expiry(&mut call_expiry_slot), if call_expiry_slot.is_some() => {
                call_expiry_slot = None;
                let now_ms = crate::state::current_unix_ms();
                let pruned_calls = state.prune_expired_call_members(now_ms);
                let pruned_incoming = state.expire_incoming_call_if_needed(now_ms);
                reconcile_call_expiry_timer(&mut call_expiry_slot, &state, now_ms);
                if pruned_calls || pruned_incoming {
                    ReduceOutcome::changed()
                } else {
                    continue;
                }
            }
            _ = wait_for_shutdown(&mut shutdown_rx) => {
                tracing::info!("Shutdown signal received; draining ratrix-core actor");
                drop(call_expiry_slot.take());
                drop(pack_msg_rx);
                drain_shutdown(
                    &mut effect_tasks,
                    pack_tx.take(),
                    pack_writer_handle.take(),
                    &backend,
                    &media_cache,
                    matches!(state.auth, crate::domain::AuthState::LoggedIn(_)),
                    state.user_status,
                )
                .await;
                break;
            }
        };

        // Coalesce only BackendEvents already sitting in the bounded queue; never wait for more.
        outcome = coalesce_queued_backend_events(
            &mut state,
            &backend_evt_rx,
            outcome,
            &mut pack_coord,
            &mut suppress_draft_sink,
            call_mod_sink.as_ref(),
        );

        reconcile_call_expiry_timer(
            &mut call_expiry_slot,
            &state,
            crate::state::current_unix_ms(),
        );

        if state.room_drafts != last_synced_drafts {
            last_synced_drafts = state.room_drafts.clone();
            if !suppress_draft_sink {
                if let Some(ref sink) = draft_sink {
                    let _ = sink.send_replace(last_synced_drafts.clone());
                }
            }
        }
        if state.system.minimize_to_tray_on_close != last_synced_minimize_to_tray {
            last_synced_minimize_to_tray = state.system.minimize_to_tray_on_close;
            if let Some(ref sink) = minimize_to_tray_sink {
                let _ = sink.send_replace(last_synced_minimize_to_tray);
            }
        }
        if state.user_status != last_synced_user_status {
            last_synced_user_status = state.user_status;
            if let Some(ref sink) = user_status_sink {
                let _ = sink.send_replace(last_synced_user_status);
            }
        }

        let Some(keep_running) = publish_outcome(
            &state,
            outcome,
            &backend,
            &media_cache,
            &evt_tx,
            &backend_evt_tx,
            &pack_msg_tx,
            &mut pack_tx,
            &mut pack_coord,
            &mut effect_tasks,
            &mut shutdown_rx,
        )
        .await
        else {
            drop(pack_msg_rx);
            drain_shutdown(
                &mut effect_tasks,
                pack_tx.take(),
                pack_writer_handle.take(),
                &backend,
                &media_cache,
                matches!(state.auth, crate::domain::AuthState::LoggedIn(_)),
                state.user_status,
            )
            .await;
            break;
        };
        if !keep_running {
            drop(call_expiry_slot.take());
            break;
        }
    }
}

type CallExpiryTimerSlot = Option<(u64, std::pin::Pin<Box<tokio::time::Sleep>>)>;

fn reconcile_call_expiry_timer(slot: &mut CallExpiryTimerSlot, state: &AppState, now_ms: u64) {
    let Some((deadline_ms, delay)) = crate::state::compute_next_call_expiry_wakeup(state, now_ms)
    else {
        *slot = None;
        return;
    };
    if slot
        .as_ref()
        .is_some_and(|(armed_deadline, _)| *armed_deadline == deadline_ms)
    {
        return;
    }
    *slot = Some((deadline_ms, Box::pin(tokio::time::sleep(delay))));
}

async fn wait_opt_call_expiry(slot: &mut CallExpiryTimerSlot) {
    if let Some((_, ref mut sleep)) = slot {
        sleep.as_mut().await;
    } else {
        std::future::pending::<()>().await;
    }
}

fn coalesce_queued_backend_events(
    state: &mut AppState,
    backend_evt_rx: &flume::Receiver<BackendEvent>,
    mut outcome: ReduceOutcome,
    pack_coord: &mut PackCoordinator,
    suppress_draft_sink: &mut bool,
    call_mod_sink: Option<&flume::Sender<LocalCallModerationUpdate>>,
) -> ReduceOutcome {
    if outcome_has_shutdown_effect(&outcome) {
        return outcome;
    }
    let mut drained = 0usize;
    while drained < MAX_COALESCE_BATCH {
        let Ok(bevt) = backend_evt_rx.try_recv() else {
            break;
        };
        drained += 1;
        let next =
            reduce_actor_backend_event(state, bevt, pack_coord, suppress_draft_sink, call_mod_sink);
        outcome.state_changed |= next.state_changed;
        let shutdown = outcome_has_shutdown_effect(&next);
        outcome.edge_events.extend(next.edge_events);
        outcome.effects.extend(next.effects);
        if shutdown {
            break;
        }
    }
    outcome
}

fn outcome_has_shutdown_effect(outcome: &ReduceOutcome) -> bool {
    outcome
        .effects
        .iter()
        .any(|effect| matches!(effect, BackendEffect::ShutdownActor))
}

fn reduce_actor_backend_event(
    state: &mut AppState,
    bevt: BackendEvent,
    pack_coord: &mut PackCoordinator,
    suppress_draft_sink: &mut bool,
    call_mod_sink: Option<&flume::Sender<LocalCallModerationUpdate>>,
) -> ReduceOutcome {
    if let Some(sink) = call_mod_sink {
        match &bevt {
            BackendEvent::LocalRoomMembershipRevoked {
                room_id,
                banned,
                reason,
            } => {
                let _ = sink.try_send(LocalCallModerationUpdate::MembershipRevoked {
                    room_id: room_id.clone(),
                    banned: *banned,
                    reason: reason.clone(),
                });
            }
            BackendEvent::LocalCallForceDisconnected {
                room_id,
                moderator_id,
                reason,
            } => {
                let _ = sink.try_send(LocalCallModerationUpdate::CallMembershipRedacted {
                    room_id: room_id.clone(),
                    moderator_id: moderator_id.clone(),
                    reason: reason.clone(),
                });
            }
            BackendEvent::LocalRoomPowerLevelsUpdated {
                room_id,
                local_power_level,
                events_default,
                call_member_level,
            } => {
                let _ = sink.try_send(LocalCallModerationUpdate::PowerLevelsUpdated {
                    room_id: room_id.clone(),
                    local_power_level: *local_power_level,
                    events_default: *events_default,
                    call_member_level: *call_member_level,
                });
            }
            BackendEvent::RoomMembersUpdated { room_id, snapshot } => {
                let _ = sink.try_send(LocalCallModerationUpdate::PowerLevelsUpdated {
                    room_id: room_id.clone(),
                    local_power_level: snapshot.local_power_level,
                    events_default: snapshot.events_default,
                    call_member_level: snapshot.call_member_level,
                });
            }
            _ => {}
        }
    }
    if let BackendEvent::SyncLifecycleChanged(next_sync) = &bevt {
        if state.sync != *next_sync {
            tracing::info!(
                from = ?state.sync,
                to = ?next_sync,
                "Sync lifecycle transitioned"
            );
        }
    }
    if matches!(
        bevt,
        BackendEvent::SessionEstablished { .. }
            | BackendEvent::LoggedOut
            | BackendEvent::SessionExpired { .. }
    ) {
        pack_coord.clear();
    }
    if matches!(
        bevt,
        BackendEvent::SessionEstablished(_) | BackendEvent::AuthFailed { .. }
    ) {
        *suppress_draft_sink = true;
    }
    state.reduce_backend_event(bevt)
}

type PackSlotKey = (String, String);

struct PendingPackSlot<T> {
    pack: Option<T>,
    in_flight: usize,
}

#[derive(Default)]
struct PackCoordinator {
    image_packs: HashMap<PackSlotKey, PendingPackSlot<ImagePack>>,
    soundboards: HashMap<PackSlotKey, PendingPackSlot<SoundboardPack>>,
}

impl PackCoordinator {
    fn clear(&mut self) {
        self.image_packs.clear();
        self.soundboards.clear();
    }
}

enum PackWriteOp {
    PutImagePack {
        target_id: String,
        state_key: String,
        pack: Option<ImagePack>,
    },
    PutSoundboard {
        target_id: String,
        state_key: String,
        pack: Option<SoundboardPack>,
    },
}

enum PackActorMsg {
    ImageEntryUploaded {
        target_id: String,
        state_key: String,
        base_pack: ImagePack,
        entry: ImagePackEntry,
    },
    SoundboardClipUploaded {
        target_id: String,
        state_key: String,
        base_pack: SoundboardPack,
        entry: SoundboardClipEntry,
    },
    ImagePackWriteFinished {
        target_id: String,
        state_key: String,
    },
    SoundboardWriteFinished {
        target_id: String,
        state_key: String,
    },
}

fn stage_explicit_pack_put<T>(
    pending: &mut HashMap<PackSlotKey, PendingPackSlot<T>>,
    target_id: &str,
    state_key: &str,
    pack: Option<T>,
) {
    let slot = pending
        .entry((target_id.to_owned(), state_key.to_owned()))
        .or_insert_with(|| PendingPackSlot {
            pack: None,
            in_flight: 0,
        });
    slot.pack = pack;
    slot.in_flight += 1;
}

fn merge_uploaded_pack_entry<T: Clone>(
    pending: &mut HashMap<PackSlotKey, PendingPackSlot<T>>,
    authoritative: Option<&T>,
    target_id: &str,
    state_key: &str,
    base_pack: T,
    insert_entry: impl FnOnce(&mut T),
) -> T {
    let slot = pending
        .entry((target_id.to_owned(), state_key.to_owned()))
        .or_insert_with(|| PendingPackSlot {
            pack: Some(authoritative.cloned().unwrap_or_else(|| base_pack.clone())),
            in_flight: 0,
        });
    let next_pack = match slot.pack.as_mut() {
        Some(existing) => {
            insert_entry(existing);
            existing.clone()
        }
        None => {
            let mut rebuilt = base_pack;
            insert_entry(&mut rebuilt);
            slot.pack = Some(rebuilt.clone());
            rebuilt
        }
    };
    slot.in_flight += 1;
    next_pack
}

fn finish_pending_pack_write<T>(
    pending: &mut HashMap<PackSlotKey, PendingPackSlot<T>>,
    target_id: &str,
    state_key: &str,
) {
    let key = (target_id.to_owned(), state_key.to_owned());
    if let Some(slot) = pending.get_mut(&key) {
        slot.in_flight = slot.in_flight.saturating_sub(1);
        if slot.in_flight == 0 {
            pending.remove(&key);
        }
    }
}

fn handle_pack_actor_msg(
    state: &AppState,
    pack_coord: &mut PackCoordinator,
    pack_tx: Option<&mpsc::Sender<PackWriteOp>>,
    backend_evt_tx: &flume::Sender<BackendEvent>,
    msg: PackActorMsg,
) {
    match msg {
        PackActorMsg::ImageEntryUploaded {
            target_id,
            state_key,
            base_pack,
            entry,
        } => {
            let Some(tx) = pack_tx else {
                return;
            };
            let Ok(permit) = tx.try_reserve() else {
                tracing::warn!(
                    target_id = %target_id,
                    state_key = %state_key,
                    "Pack write queue full; dropping image pack upload write"
                );
                let _ = backend_evt_tx.try_send(BackendEvent::Error {
                    scope: "image_pack".to_owned(),
                    message: "Image pack write queue is full; please retry shortly.".to_owned(),
                });
                return;
            };
            let authoritative = state
                .room_image_packs
                .get(&target_id)
                .and_then(|m| m.get(&state_key));
            let merged = merge_uploaded_pack_entry(
                &mut pack_coord.image_packs,
                authoritative,
                &target_id,
                &state_key,
                base_pack,
                move |pack| {
                    pack.images.insert(entry.shortcode.clone(), entry);
                },
            );
            permit.send(PackWriteOp::PutImagePack {
                target_id,
                state_key,
                pack: Some(merged),
            });
        }
        PackActorMsg::SoundboardClipUploaded {
            target_id,
            state_key,
            base_pack,
            entry,
        } => {
            let Some(tx) = pack_tx else {
                return;
            };
            let Ok(permit) = tx.try_reserve() else {
                tracing::warn!(
                    target_id = %target_id,
                    state_key = %state_key,
                    "Pack write queue full; dropping soundboard upload write"
                );
                let _ = backend_evt_tx.try_send(BackendEvent::Error {
                    scope: "soundboard".to_owned(),
                    message: "Soundboard write queue is full; please retry shortly.".to_owned(),
                });
                return;
            };
            let authoritative = state
                .room_soundboards
                .get(&target_id)
                .and_then(|m| m.get(&state_key));
            let merged = merge_uploaded_pack_entry(
                &mut pack_coord.soundboards,
                authoritative,
                &target_id,
                &state_key,
                base_pack,
                move |pack| {
                    pack.sounds.insert(entry.shortcode.clone(), entry);
                },
            );
            permit.send(PackWriteOp::PutSoundboard {
                target_id,
                state_key,
                pack: Some(merged),
            });
        }
        PackActorMsg::ImagePackWriteFinished {
            target_id,
            state_key,
        } => {
            finish_pending_pack_write(&mut pack_coord.image_packs, &target_id, &state_key);
        }
        PackActorMsg::SoundboardWriteFinished {
            target_id,
            state_key,
        } => {
            finish_pending_pack_write(&mut pack_coord.soundboards, &target_id, &state_key);
        }
    }
}

async fn run_pack_writer_task<B: MatrixBackend>(
    backend: Arc<B>,
    backend_evt_tx: flume::Sender<BackendEvent>,
    pack_msg_tx: mpsc::Sender<PackActorMsg>,
    mut pack_rx: mpsc::Receiver<PackWriteOp>,
) {
    while let Some(op) = pack_rx.recv().await {
        match op {
            PackWriteOp::PutImagePack {
                target_id,
                state_key,
                pack,
            } => {
                match backend
                    .put_room_image_pack(&target_id, &state_key, pack.clone())
                    .await
                {
                    Ok(()) => {
                        let _ = backend_evt_tx
                            .send_async(BackendEvent::RoomImagePackUpdated {
                                room_id: target_id.clone(),
                                state_key: state_key.clone(),
                                pack,
                            })
                            .await;
                    }
                    Err(err) => {
                        let _ = backend_evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "image_pack".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
                let _ = pack_msg_tx
                    .send(PackActorMsg::ImagePackWriteFinished {
                        target_id,
                        state_key,
                    })
                    .await;
            }
            PackWriteOp::PutSoundboard {
                target_id,
                state_key,
                pack,
            } => {
                match backend
                    .put_room_soundboard(&target_id, &state_key, pack.clone())
                    .await
                {
                    Ok(()) => {
                        let _ = backend_evt_tx
                            .send_async(BackendEvent::RoomSoundboardUpdated {
                                room_id: target_id.clone(),
                                state_key: state_key.clone(),
                                pack,
                            })
                            .await;
                    }
                    Err(err) => {
                        let _ = backend_evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "soundboard".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
                let _ = pack_msg_tx
                    .send(PackActorMsg::SoundboardWriteFinished {
                        target_id,
                        state_key,
                    })
                    .await;
            }
        }
    }
}

async fn drain_shutdown<B: MatrixBackend>(
    effect_tasks: &mut JoinSet<()>,
    pack_tx: Option<mpsc::Sender<PackWriteOp>>,
    pack_writer_handle: Option<JoinHandle<()>>,
    backend: &Arc<B>,
    media_cache: &Arc<SplitMediaCache>,
    is_logged_in: bool,
    current_status: SelectableUserStatus,
) {
    // Allow brief in-flight SQLite / Matrix effects to finish cleanly before aborting stragglers
    // so deadpool-sqlite / matrix-sdk-sqlite never panics with `Cancelled` during runtime teardown.
    let drain_deadline = tokio::time::Instant::now() + Duration::from_millis(1_500);
    while !effect_tasks.is_empty() {
        let remaining = drain_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, effect_tasks.join_next()).await {
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    if !effect_tasks.is_empty()
        && tokio::time::timeout(Duration::from_millis(1_500), effect_tasks.shutdown())
            .await
            .is_err()
    {
        tracing::warn!("Timed out draining effect tasks during shutdown; aborting remaining tasks");
        effect_tasks.abort_all();
    }

    drop(pack_tx);
    if let Some(handle) = pack_writer_handle {
        let abort_handle = handle.abort_handle();
        if tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .is_err()
        {
            abort_handle.abort();
        }
    }

    let cache_for_wipe = Arc::clone(media_cache);
    match tokio::time::timeout(
        Duration::from_secs(1),
        tokio::task::spawn_blocking(move || {
            cache_for_wipe.shutdown_wipe_ram();
        }),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "Private RAM cache wipe task failed during shutdown");
        }
        Err(_) => {
            tracing::warn!("Timed out waiting for private RAM cache wipe during shutdown");
        }
    }
    if should_publish_offline_on_shutdown(is_logged_in, current_status) {
        backend.publish_shutdown_offline(current_status).await;
    }
    let _ = backend.shutdown().await;
}

#[allow(clippy::too_many_arguments)]
async fn publish_outcome<B: MatrixBackend>(
    state: &AppState,
    outcome: ReduceOutcome,
    backend: &Arc<B>,
    media_cache: &Arc<SplitMediaCache>,
    ui_evt_tx: &flume::Sender<CoreEvent>,
    backend_evt_tx: &flume::Sender<BackendEvent>,
    pack_msg_tx: &mpsc::Sender<PackActorMsg>,
    pack_tx: &mut Option<mpsc::Sender<PackWriteOp>>,
    pack_coord: &mut PackCoordinator,
    effect_tasks: &mut JoinSet<()>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Option<bool> {
    if outcome.state_changed {
        let active_room =
            (!state.active_room_id.is_empty()).then_some(state.active_room_id.as_str());
        backend.set_active_room(active_room);
        if !send_ui_event(
            ui_evt_tx,
            CoreEvent::StateChanged(Arc::new(state.clone())),
            shutdown_rx,
        )
        .await
        {
            tracing::info!(
                "UI event receiver dropped or shutdown requested; stopping ratrix-core actor"
            );
            return None;
        }
    }

    for edge in outcome.edge_events {
        if !send_ui_event(ui_evt_tx, edge, shutdown_rx).await {
            return None;
        }
    }

    for effect in outcome.effects {
        match effect {
            BackendEffect::ShutdownActor => {
                tracing::info!("ratrix-core actor executing ShutdownActor");
                return None;
            }
            BackendEffect::PutRoomImagePack {
                target_id,
                state_key,
                pack,
            } => {
                if let Some(tx) = pack_tx.as_ref() {
                    match tx.try_reserve() {
                        Ok(permit) => {
                            stage_explicit_pack_put(
                                &mut pack_coord.image_packs,
                                &target_id,
                                &state_key,
                                pack.clone(),
                            );
                            permit.send(PackWriteOp::PutImagePack {
                                target_id,
                                state_key,
                                pack,
                            });
                        }
                        Err(_) => {
                            tracing::warn!(
                                target_id = %target_id,
                                state_key = %state_key,
                                "Pack write queue full; dropping explicit image pack write"
                            );
                            let _ = send_ui_event(
                                ui_evt_tx,
                                CoreEvent::ErrorOccurred {
                                    scope: "image_pack".to_owned(),
                                    message:
                                        "Image pack write queue is full; please retry shortly."
                                            .to_owned(),
                                },
                                shutdown_rx,
                            )
                            .await;
                        }
                    }
                }
            }
            BackendEffect::PutRoomSoundboard {
                target_id,
                state_key,
                pack,
            } => {
                if let Some(tx) = pack_tx.as_ref() {
                    match tx.try_reserve() {
                        Ok(permit) => {
                            stage_explicit_pack_put(
                                &mut pack_coord.soundboards,
                                &target_id,
                                &state_key,
                                pack.clone(),
                            );
                            permit.send(PackWriteOp::PutSoundboard {
                                target_id,
                                state_key,
                                pack,
                            });
                        }
                        Err(_) => {
                            tracing::warn!(
                                target_id = %target_id,
                                state_key = %state_key,
                                "Pack write queue full; dropping explicit soundboard write"
                            );
                            let _ = send_ui_event(
                                ui_evt_tx,
                                CoreEvent::ErrorOccurred {
                                    scope: "soundboard".to_owned(),
                                    message:
                                        "Soundboard write queue is full; please retry shortly."
                                            .to_owned(),
                                },
                                shutdown_rx,
                            )
                            .await;
                        }
                    }
                }
            }
            BackendEffect::PaginateBack { room_id, limit } => {
                let anchor = state
                    .room_timeline(&room_id)
                    .map(|tl| crate::pagination::extract_backfill_anchor(&tl.items))
                    .unwrap_or_default();
                let backend = Arc::clone(backend);
                let evt_tx = backend_evt_tx.clone();
                effect_tasks.spawn(async move {
                    match backend
                        .paginate_back_anchored(&room_id, limit, anchor)
                        .await
                    {
                        Ok(batch) => {
                            let _ = evt_tx
                                .send_async(BackendEvent::TimelineDiff {
                                    room_id,
                                    items: batch.items,
                                    prepend_history: true,
                                    has_more_back: Some(batch.has_more_back),
                                })
                                .await;
                        }
                        Err(err) => {
                            let _ = evt_tx
                                .send_async(BackendEvent::Error {
                                    scope: "paginate_back".to_owned(),
                                    message: err.to_string(),
                                })
                                .await;
                        }
                    }
                });
            }
            other => {
                spawn_backend_effect(
                    effect_tasks,
                    Arc::clone(backend),
                    Arc::clone(media_cache),
                    backend_evt_tx.clone(),
                    pack_msg_tx.clone(),
                    matches!(state.auth, crate::domain::AuthState::LoggedIn(_)),
                    state.user_status,
                    other,
                );
            }
        }
    }

    Some(true)
}

#[allow(clippy::too_many_arguments)]
fn spawn_backend_effect<B: MatrixBackend>(
    effect_tasks: &mut JoinSet<()>,
    backend: Arc<B>,
    media_cache: Arc<SplitMediaCache>,
    evt_tx: flume::Sender<BackendEvent>,
    pack_msg_tx: mpsc::Sender<PackActorMsg>,
    is_logged_in: bool,
    current_user_status: SelectableUserStatus,
    effect: BackendEffect,
) {
    effect_tasks.spawn(async move {
        match effect {
            BackendEffect::DiscoverHomeserverAuth { homeserver_input } => {
                let hs_clone = homeserver_input.clone();
                match backend.discover_homeserver_auth(&homeserver_input).await {
                    Ok(discovery) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::HomeserverDiscovered(discovery))
                            .await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::AuthFailed {
                                homeserver_url: hs_clone,
                                username: String::new(),
                                reason: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::StartOAuthLogin {
                homeserver_input,
                store_dir,
                store_passphrase,
                prompt_create,
                generation,
            } => {
                let hs_clone = homeserver_input.clone();
                tracing::info!(homeserver = %hs_clone, "Starting Matrix OAuth login");
                match backend
                    .start_oauth_login(
                        OAuthLoginConfig {
                            homeserver_input,
                            store_dir,
                            store_passphrase,
                            prompt_create,
                        },
                        evt_tx.clone(),
                    )
                    .await
                {
                    Ok(meta) => {
                        tracing::info!(
                            user_id = %meta.user_id,
                            device_id = %meta.device_id,
                            cross_signing_ready = meta.cross_signing_ready,
                            "Matrix OAuth login succeeded"
                        );
                        let _ = evt_tx
                            .send_async(BackendEvent::SessionEstablished(meta))
                            .await;
                    }
                    Err(BackendError::Cancelled) => {
                        tracing::info!(generation, "Matrix OAuth login cancelled");
                        let _ = evt_tx
                            .send_async(BackendEvent::OAuthCancelled { generation })
                            .await;
                    }
                    Err(err) => {
                        tracing::warn!(homeserver = %hs_clone, error = %err, "Matrix OAuth login failed");
                        let _ = evt_tx
                            .send_async(BackendEvent::AuthFailed {
                                homeserver_url: hs_clone,
                                username: String::new(),
                                reason: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::CancelOAuthLogin => {
                if let Err(err) = backend.cancel_oauth_login().await {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "auth".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            }
            BackendEffect::Login {
                homeserver_url,
                username,
                password,
                store_dir,
                store_passphrase,
            } => {
                let hs_clone = homeserver_url.clone();
                let user_clone = username.clone();
                tracing::info!(homeserver = %hs_clone, username = %user_clone, "Starting Matrix password login");
                let res = backend
                    .login(
                        LoginConfig {
                            homeserver_url,
                            username,
                            password,
                            store_dir,
                            store_passphrase,
                        },
                        evt_tx.clone(),
                    )
                    .await;
                match res {
                    Ok(meta) => {
                        tracing::info!(
                            user_id = %meta.user_id,
                            device_id = %meta.device_id,
                            cross_signing_ready = meta.cross_signing_ready,
                            "Matrix password login succeeded"
                        );
                        let _ = evt_tx
                            .send_async(BackendEvent::SessionEstablished(meta))
                            .await;
                    }
                    Err(err) => {
                        tracing::warn!(
                            homeserver = %hs_clone,
                            username = %user_clone,
                            error = %err,
                            "Matrix password login failed"
                        );
                        let _ = evt_tx
                            .send_async(BackendEvent::AuthFailed {
                                homeserver_url: hs_clone,
                                username: user_clone,
                                reason: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::RestoreSession {
                store_dir,
                store_passphrase,
            } => {
                tracing::info!("Restoring persisted Matrix session");
                match backend
                    .restore_session(
                        RestoreConfig {
                            store_dir,
                            store_passphrase,
                        },
                        evt_tx.clone(),
                    )
                    .await
                {
                    Ok(meta) => {
                        tracing::info!(
                            user_id = %meta.user_id,
                            device_id = %meta.device_id,
                            cross_signing_ready = meta.cross_signing_ready,
                            "Matrix session restore succeeded"
                        );
                        let _ = evt_tx
                            .send_async(BackendEvent::SessionEstablished(meta))
                            .await;
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "Matrix session restore failed");
                        let _ = evt_tx
                            .send_async(BackendEvent::AuthFailed {
                                homeserver_url: String::new(),
                                username: String::new(),
                                reason: format!("Session restore failed: {err}"),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::Logout => {
                tracing::info!("Logging out of Matrix session");
                if should_publish_offline_on_shutdown(is_logged_in, current_user_status) {
                    backend.publish_shutdown_offline(current_user_status).await;
                }
                let res = backend.logout().await;
                let cache_clone = Arc::clone(&media_cache);
                if let Ok(stats) =
                    tokio::task::spawn_blocking(move || cache_clone.wipe_private_and_delete_key())
                        .await
                {
                    let _ = evt_tx
                        .send_async(BackendEvent::CacheStatsUpdated(stats))
                        .await;
                }
                match res {
                    Ok(()) => {
                        tracing::info!("Matrix logout completed");
                        let _ = evt_tx.send_async(BackendEvent::LoggedOut).await;
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "Matrix logout failed");
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "logout".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::CreateSpace {
                name,
                topic,
                invite_user_ids,
            } => match backend.create_space(name, topic, invite_user_ids).await {
                Ok(space_id) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::SpaceReady { space_id })
                        .await;
                }
                Err(err) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "create_space".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            },
            BackendEffect::UpdateSpaceProfile {
                space_id,
                name,
                topic,
            } => match backend.update_space_profile(&space_id, name, topic).await {
                Ok(()) => {
                    refresh_and_emit_space_settings(backend.as_ref(), &evt_tx, space_id).await;
                }
                Err(err) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "update_space_profile".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            },
            BackendEffect::SetSpaceAvatar { space_id, path } => {
                match backend.set_space_avatar(&space_id, path).await {
                    Ok(()) => {
                        refresh_and_emit_space_settings(backend.as_ref(), &evt_tx, space_id).await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "set_space_avatar".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::AddRoomToSpace { space_id, room_id } => {
                match backend.add_room_to_space(&space_id, &room_id).await {
                    Ok(()) => {
                        refresh_and_emit_space_settings(backend.as_ref(), &evt_tx, space_id).await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "add_room_to_space".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::RemoveRoomFromSpace { space_id, room_id } => {
                match backend.remove_room_from_space(&space_id, &room_id).await {
                    Ok(()) => {
                        refresh_and_emit_space_settings(backend.as_ref(), &evt_tx, space_id).await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "remove_room_from_space".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::LeaveSpace { space_id } => {
                if let Err(err) = backend.leave_space(&space_id).await {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "leave_space".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            }
            BackendEffect::FetchSpaceHierarchy { space_id } => {
                match backend.fetch_space_hierarchy(&space_id).await {
                    Ok(unjoined_rooms) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::SpaceHierarchyUpdated {
                                space_id,
                                unjoined_rooms,
                            })
                            .await;
                    }
                    Err(err) => {
                        tracing::warn!(
                            space_id = %space_id,
                            %err,
                            "Non-fatal Space hierarchy fetch failure"
                        );
                    }
                }
            }
            BackendEffect::FetchSpaceSettings { space_id } => {
                refresh_and_emit_space_settings(backend.as_ref(), &evt_tx, space_id).await;
            }
            BackendEffect::UpdateSpaceAvatar {
                space_id,
                data,
                mime_type,
            } => match backend
                .update_space_avatar(&space_id, data, mime_type)
                .await
            {
                Ok(()) => {
                    refresh_and_emit_space_settings(backend.as_ref(), &evt_tx, space_id).await;
                }
                Err(err) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "update_space_avatar".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            },
            BackendEffect::CreateSpaceChannel {
                space_id,
                name,
                topic,
                kind,
                encrypted,
                suggested,
                access,
            } => {
                let req = CreateSpaceChannelRequest {
                    space_id: space_id.clone(),
                    name,
                    topic,
                    kind,
                    encrypted,
                    suggested,
                    access,
                };
                match backend.create_space_channel(req).await {
                    Ok(room_id) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::SpaceChannelCreated {
                                space_id: space_id.clone(),
                                room_id,
                            })
                            .await;
                        refresh_and_emit_space_settings(backend.as_ref(), &evt_tx, space_id).await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "create_space_channel".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::AddSpaceChild {
                space_id,
                child_room_id,
                suggested,
            } => match backend
                .add_space_child(&space_id, &child_room_id, suggested)
                .await
            {
                Ok(()) => {
                    refresh_and_emit_space_settings(backend.as_ref(), &evt_tx, space_id).await;
                }
                Err(err) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "add_space_child".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            },
            BackendEffect::RemoveSpaceChild {
                space_id,
                child_room_id,
            } => match backend.remove_space_child(&space_id, &child_room_id).await {
                Ok(()) => {
                    refresh_and_emit_space_settings(backend.as_ref(), &evt_tx, space_id).await;
                }
                Err(err) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "remove_space_child".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            },
            BackendEffect::ReorderSpaceChild {
                space_id,
                child_room_id,
                new_index,
            } => match backend
                .reorder_space_child(&space_id, &child_room_id, new_index)
                .await
            {
                Ok(()) => {
                    refresh_and_emit_space_settings(backend.as_ref(), &evt_tx, space_id).await;
                }
                Err(err) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "reorder_space_child".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            },
            BackendEffect::SetSpaceChildSuggested {
                space_id,
                child_room_id,
                suggested,
            } => match backend
                .set_space_child_suggested(&space_id, &child_room_id, suggested)
                .await
            {
                Ok(()) => {
                    refresh_and_emit_space_settings(backend.as_ref(), &evt_tx, space_id).await;
                }
                Err(err) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "set_space_child_suggested".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            },
            BackendEffect::CreateRoom {
                name,
                topic,
                parent_space_id,
                kind,
                encrypted,
                is_direct,
                invite_user_ids,
            } => {
                let refresh_space = parent_space_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != crate::domain::SYNTHETIC_DM_SPACE_ID)
                    .map(ToOwned::to_owned);
                match backend
                    .create_room(CreateRoomRequest {
                        name,
                        topic,
                        parent_space_id,
                        kind,
                        encrypted,
                        is_direct,
                        invite_user_ids,
                    })
                    .await
                {
                    Ok(room_id) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::RoomEntered { room_id })
                            .await;
                        if let Some(space_id) = refresh_space {
                            refresh_and_emit_space_settings(backend.as_ref(), &evt_tx, space_id)
                                .await;
                        }
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "create_room".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::JoinRoom { room_id } => {
                tracing::info!(room_id = %room_id, "Joining Matrix room");
                match backend.join_room(&room_id).await {
                    Ok(joined_room_id) => {
                        tracing::info!(room_id = %joined_room_id, "Joined Matrix room");
                        let _ = evt_tx
                            .send_async(BackendEvent::RoomEntered {
                                room_id: joined_room_id,
                            })
                            .await;
                    }
                    Err(BackendError::KnockRequired {
                        target,
                        via,
                        message,
                    }) => {
                        tracing::info!(target = %target, "Join requires knock; prompting user");
                        let _ = evt_tx
                            .send_async(BackendEvent::JoinRequiresKnock {
                                target,
                                via,
                                message,
                            })
                            .await;
                    }
                    Err(err) => {
                        tracing::warn!(room_id = %room_id, error = %err, "Failed joining Matrix room");
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "join_room".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::JoinSpaceRoom { room_id, via } => {
                tracing::info!(room_id = %room_id, via_count = via.len(), "Joining Matrix space room");
                match backend.join_space_room(&room_id, &via).await {
                    Ok(joined_room_id) => {
                        tracing::info!(room_id = %joined_room_id, "Joined Matrix space room");
                        let _ = evt_tx
                            .send_async(BackendEvent::RoomEntered {
                                room_id: joined_room_id,
                            })
                            .await;
                    }
                    Err(BackendError::KnockRequired {
                        target,
                        via,
                        message,
                    }) => {
                        tracing::info!(target = %target, "Space room join requires knock; prompting user");
                        let _ = evt_tx
                            .send_async(BackendEvent::JoinRequiresKnock {
                                target,
                                via,
                                message,
                            })
                            .await;
                    }
                    Err(err) => {
                        tracing::warn!(room_id = %room_id, error = %err, "Failed joining Matrix space room");
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "join_space_room".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::KnockRoom {
                room_id_or_alias,
                via,
                reason,
            } => {
                tracing::info!(target = %room_id_or_alias, via_count = via.len(), "Knocking on Matrix room");
                match backend.knock_room(&room_id_or_alias, &via, reason).await {
                    Ok(knocked_room_id) => {
                        tracing::info!(room_id = %knocked_room_id, "Sent knock request for Matrix room");
                        let _ = evt_tx
                            .send_async(BackendEvent::RoomKnocked {
                                room_id: knocked_room_id,
                                target: room_id_or_alias,
                            })
                            .await;
                    }
                    Err(err) => {
                        tracing::warn!(target = %room_id_or_alias, error = %err, "Failed knocking on Matrix room");
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "knock_room".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::LeaveRoom { room_id } => {
                tracing::info!(room_id = %room_id, "Leaving Matrix room");
                match backend.leave_room(&room_id).await {
                    Ok(()) => {
                        tracing::info!(room_id = %room_id, "Left Matrix room");
                    }
                    Err(err) => {
                        tracing::warn!(room_id = %room_id, error = %err, "Failed leaving Matrix room");
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "leave_room".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::SearchUsers { query, limit } => {
                match backend.search_users(&query, limit).await {
                    Ok(results) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::UserSearchResults { query, results })
                            .await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "search_users".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::StartDirectMessage { user_id } => {
                match backend.start_direct_message(&user_id).await {
                    Ok(room_id) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::DirectMessageReady { room_id })
                            .await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "direct_message".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::AcceptInvite { room_id } => {
                match backend.accept_invite(&room_id).await {
                    Ok(joined_room_id) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::RoomEntered {
                                room_id: joined_room_id,
                            })
                            .await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "invite".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::DeclineInvite { room_id } => {
                if let Err(err) = backend.decline_invite(&room_id).await {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "invite".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            }
            BackendEffect::FetchRoomMembers { room_id } => {
                refresh_and_emit_room_members(backend.as_ref(), &evt_tx, room_id).await;
            }
            BackendEffect::RefreshDmPeerStatus { room_id } => {
                backend.refresh_dm_peer_status(&room_id).await;
            }
            BackendEffect::InviteUserToRoom { room_id, user_id } => {
                match backend.invite_user_to_room(&room_id, &user_id).await {
                    Ok(()) => {
                        refresh_and_emit_room_members(backend.as_ref(), &evt_tx, room_id).await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "invite_user".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::InviteUserToSpace {
                space_id,
                user_id,
                child_room_ids,
            } => match backend
                .invite_user_to_space(&space_id, &user_id, &child_room_ids)
                .await
            {
                Ok(report) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::SpaceCascadeCompleted(report))
                        .await;
                    refresh_and_emit_room_members(backend.as_ref(), &evt_tx, space_id).await;
                }
                Err(err) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "invite_user_to_space".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            },
            BackendEffect::KickUser {
                room_id,
                user_id,
                reason,
            } => match backend.kick_user(&room_id, &user_id, reason).await {
                Ok(()) => {
                    refresh_and_emit_room_members(backend.as_ref(), &evt_tx, room_id).await;
                }
                Err(err) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "kick_user".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            },
            BackendEffect::BanUser {
                room_id,
                user_id,
                reason,
            } => match backend.ban_user(&room_id, &user_id, reason).await {
                Ok(()) => {
                    refresh_and_emit_room_members(backend.as_ref(), &evt_tx, room_id).await;
                }
                Err(err) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "ban_user".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            },
            BackendEffect::UnbanUser {
                room_id,
                user_id,
                reason,
            } => match backend.unban_user(&room_id, &user_id, reason).await {
                Ok(()) => {
                    refresh_and_emit_room_members(backend.as_ref(), &evt_tx, room_id).await;
                }
                Err(err) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "unban_user".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            },
            BackendEffect::SetUserPowerLevel {
                room_id,
                user_id,
                power_level,
                cascade_child_room_ids,
            } => match backend
                .set_user_power_level(&room_id, &user_id, power_level, &cascade_child_room_ids)
                .await
            {
                Ok(maybe_report) => {
                    if let Some(report) = maybe_report {
                        let _ = evt_tx
                            .send_async(BackendEvent::SpaceCascadeCompleted(report))
                            .await;
                    }
                    refresh_and_emit_room_members(backend.as_ref(), &evt_tx, room_id.clone()).await;
                    if let Ok(snap) = backend.fetch_space_settings(&room_id).await {
                        let _ = evt_tx
                            .send_async(BackendEvent::SpaceSettingsLoaded(snap))
                            .await;
                    } else if let Ok(snap) = backend.fetch_room_settings(&room_id).await {
                        let _ = evt_tx
                            .send_async(BackendEvent::RoomSettingsUpdated {
                                room_id,
                                snapshot: snap,
                            })
                            .await;
                    }
                }
                Err(err) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "set_user_power_level".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            },
            BackendEffect::UpdateRoomPowerLevelsPolicy { room_id, policy } => {
                match backend
                    .update_room_power_levels_policy(&room_id, policy)
                    .await
                {
                    Ok(()) => {
                        refresh_and_emit_room_members(backend.as_ref(), &evt_tx, room_id.clone())
                            .await;
                        if let Ok(snap) = backend.fetch_space_settings(&room_id).await {
                            let _ = evt_tx
                                .send_async(BackendEvent::SpaceSettingsLoaded(snap))
                                .await;
                        } else if let Ok(snap) = backend.fetch_room_settings(&room_id).await {
                            let _ = evt_tx
                                .send_async(BackendEvent::RoomSettingsUpdated {
                                    room_id,
                                    snapshot: snap,
                                })
                                .await;
                        }
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "update_room_power_levels_policy".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::ModerateCallPowerLevel {
                room_id,
                user_id,
                action,
            } => {
                match backend
                    .moderate_call_power_level(&room_id, &user_id, action)
                    .await
                {
                    Ok(()) => {
                        refresh_and_emit_room_members(backend.as_ref(), &evt_tx, room_id.clone())
                            .await;
                        if let Ok(snap) = backend.fetch_room_settings(&room_id).await {
                            let _ = evt_tx
                                .send_async(BackendEvent::RoomSettingsUpdated {
                                    room_id,
                                    snapshot: snap,
                                })
                                .await;
                        }
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "moderate_call_power_level".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::DisconnectCallParticipant {
                room_id,
                user_id,
                reason,
            } => {
                if let Err(err) = backend
                    .disconnect_call_participant(&room_id, &user_id, &reason)
                    .await
                {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "disconnect_call_participant".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            }
            BackendEffect::RedactUserRecentMessages {
                room_id,
                user_id,
                event_ids,
                reason,
            } => match backend
                .redact_user_recent_messages(&room_id, &user_id, &event_ids, reason)
                .await
            {
                Ok((report, redacted_event_ids)) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::BulkRedactCompleted {
                            report,
                            redacted_event_ids,
                        })
                        .await;
                }
                Err(err) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "redact_user_recent_messages".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            },
            BackendEffect::SpaceModerateUser {
                space_id,
                user_id,
                action,
                reason,
                cascade_child_room_ids,
            } => match backend
                .space_moderate_user(&space_id, &user_id, action, reason, &cascade_child_room_ids)
                .await
            {
                Ok(report) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::SpaceCascadeCompleted(report))
                        .await;
                    refresh_and_emit_room_members(backend.as_ref(), &evt_tx, space_id).await;
                }
                Err(err) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "space_moderate_user".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            },
            BackendEffect::FetchRoomSettings { room_id } => {
                refresh_and_emit_room_settings(backend.as_ref(), &evt_tx, room_id).await;
            }
            BackendEffect::UpdateRoomProfile {
                room_id,
                name,
                topic,
            } => match backend.update_room_profile(&room_id, name, topic).await {
                Ok(()) => {
                    refresh_and_emit_room_settings(backend.as_ref(), &evt_tx, room_id).await;
                }
                Err(err) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "update_room_profile".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            },
            BackendEffect::SetRoomAvatar { room_id, file_path } => {
                match backend
                    .set_room_avatar(&room_id, std::path::PathBuf::from(file_path))
                    .await
                {
                    Ok(()) => {
                        refresh_and_emit_room_settings(backend.as_ref(), &evt_tx, room_id).await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "set_room_avatar".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::UpdateRoomAvatarBytes {
                room_id,
                data,
                mime_type,
            } => {
                match backend
                    .update_room_avatar_bytes(&room_id, data, mime_type)
                    .await
                {
                    Ok(()) => {
                        refresh_and_emit_room_settings(backend.as_ref(), &evt_tx, room_id).await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "set_room_avatar".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::UpdateRoomJoinRule { room_id, join_rule } => {
                match backend.update_room_join_rule(&room_id, join_rule).await {
                    Ok(()) => {
                        refresh_and_emit_room_or_space_settings(backend.as_ref(), &evt_tx, room_id)
                            .await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "update_room_join_rule".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::UpdateRoomHistoryVisibility {
                room_id,
                history_visibility,
            } => {
                match backend
                    .update_room_history_visibility(&room_id, history_visibility)
                    .await
                {
                    Ok(()) => {
                        refresh_and_emit_room_or_space_settings(backend.as_ref(), &evt_tx, room_id)
                            .await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "update_room_history_visibility".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::UpdateRoomGuestAccess {
                room_id,
                guest_access,
            } => {
                match backend
                    .update_room_guest_access(&room_id, guest_access)
                    .await
                {
                    Ok(()) => {
                        refresh_and_emit_room_or_space_settings(backend.as_ref(), &evt_tx, room_id)
                            .await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "update_room_guest_access".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::UpdateRoomServerAcl { room_id, acl } => {
                match backend.update_room_server_acl(&room_id, acl).await {
                    Ok(()) => {
                        refresh_and_emit_room_or_space_settings(backend.as_ref(), &evt_tx, room_id)
                            .await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "update_room_server_acl".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::ManageRoomAlias { room_id, action } => {
                match backend.manage_room_alias(&room_id, action).await {
                    Ok(()) => {
                        refresh_and_emit_room_settings(backend.as_ref(), &evt_tx, room_id).await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "manage_room_alias".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::EnableRoomEncryption { room_id } => {
                match backend.enable_room_encryption(&room_id).await {
                    Ok(()) => {
                        refresh_and_emit_room_settings(backend.as_ref(), &evt_tx, room_id).await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "enable_room_encryption".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::PaginateBack { room_id, limit } => {
                match backend.paginate_back(&room_id, limit).await {
                    Ok(batch) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::TimelineDiff {
                                room_id,
                                items: batch.items,
                                prepend_history: true,
                                has_more_back: Some(batch.has_more_back),
                            })
                            .await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "paginate_back".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::SendMessage {
                room_id,
                client_txn_id,
                body,
                formatted_html,
                reply_to_event_id,
                thread_root_event_id,
            } => {
                let is_thread_reply = thread_root_event_id.is_some();
                match backend
                    .send_message(SendMessageRequest {
                        room_id: room_id.clone(),
                        client_txn_id: client_txn_id.clone(),
                        body,
                        formatted_html,
                        reply_to_event_id,
                        thread_root_event_id,
                    })
                    .await
                {
                    Ok(event_id) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::MessageDelivered {
                                room_id: room_id.clone(),
                                client_txn_id,
                                event_id: event_id.clone(),
                            })
                            .await;
                        if !is_thread_reply {
                            if let Ok(Some(confirmed)) =
                                backend.mark_room_as_read(&room_id, Some(&event_id)).await
                            {
                                let _ = evt_tx
                                    .send_async(BackendEvent::RoomReadStateUpdated {
                                        room_id,
                                        last_read_event_id: Some(confirmed),
                                        receipts_by_event: None,
                                    })
                                    .await;
                            }
                        }
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::MessageDeliveryFailed {
                                room_id,
                                client_txn_id,
                                error: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::SendSticker {
                room_id,
                client_txn_id,
                body,
                mxc_uri,
                mime_type,
                width,
                height,
                thread_root_event_id,
            } => {
                let is_thread_reply = thread_root_event_id.is_some();
                match backend
                    .send_sticker(SendStickerRequest {
                        room_id: room_id.clone(),
                        client_txn_id: client_txn_id.clone(),
                        body,
                        mxc_uri,
                        mime_type,
                        width,
                        height,
                        thread_root_event_id,
                    })
                    .await
                {
                    Ok(event_id) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::MessageDelivered {
                                room_id: room_id.clone(),
                                client_txn_id,
                                event_id: event_id.clone(),
                            })
                            .await;
                        if !is_thread_reply {
                            if let Ok(Some(confirmed)) =
                                backend.mark_room_as_read(&room_id, Some(&event_id)).await
                            {
                                let _ = evt_tx
                                    .send_async(BackendEvent::RoomReadStateUpdated {
                                        room_id,
                                        last_read_event_id: Some(confirmed),
                                        receipts_by_event: None,
                                    })
                                    .await;
                            }
                        }
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::MessageDeliveryFailed {
                                room_id,
                                client_txn_id,
                                error: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::FetchPublicMedia { mxc_uri } => {
                let backend_ref = Arc::clone(&backend);
                let uri_for_fetch = mxc_uri.clone();
                match media_cache
                    .get_or_fetch_public(&mxc_uri, || async move {
                        backend_ref.download_public_media(&uri_for_fetch).await
                    })
                    .await
                {
                    Ok((blob, stats)) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::PublicMediaReady {
                                mxc_uri,
                                mime_type: blob.mime_type,
                                data: blob.data,
                            })
                            .await;
                        let _ = evt_tx
                            .send_async(BackendEvent::CacheStatsUpdated(stats))
                            .await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::PublicMediaError {
                                mxc_uri,
                                reason: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::PutRoomImagePack { .. } => {}
            BackendEffect::UploadAndPutPackEntry {
                target_id,
                state_key,
                base_pack,
                shortcode,
                mime_type,
                bytes,
                width,
                height,
                usage,
            } => {
                match backend
                    .upload_public_media(&mime_type, bytes.to_vec())
                    .await
                {
                    Ok(mxc_uri) => {
                        let cache_for_seed = Arc::clone(&media_cache);
                        let seed_uri = mxc_uri.clone();
                        let seed_mime = mime_type.clone();
                        let seed_bytes = Arc::clone(&bytes);
                        if let Ok(stats) = tokio::task::spawn_blocking(move || {
                            cache_for_seed.put_public(&seed_uri, &seed_mime, &seed_bytes)
                        })
                        .await
                        {
                            let _ = evt_tx
                                .send_async(BackendEvent::CacheStatsUpdated(stats))
                                .await;
                        }

                        let entry = ImagePackEntry {
                            shortcode,
                            mxc_uri,
                            body: None,
                            mime_type: Some(mime_type),
                            width,
                            height,
                            size_bytes: Some(bytes.len() as u64),
                            usage,
                        };
                        let _ = pack_msg_tx
                            .send(PackActorMsg::ImageEntryUploaded {
                                target_id,
                                state_key,
                                base_pack,
                                entry,
                            })
                            .await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "image_pack".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::PutRoomSoundboard { .. } => {}
            BackendEffect::UploadAndPutSoundboardClip {
                target_id,
                state_key,
                base_pack,
                shortcode,
                body,
                mime_type,
                duration_ms,
                bytes,
            } => {
                match backend
                    .upload_public_media(&mime_type, bytes.to_vec())
                    .await
                {
                    Ok(mxc_uri) => {
                        let cache_for_seed = Arc::clone(&media_cache);
                        let seed_uri = mxc_uri.clone();
                        let seed_mime = mime_type.clone();
                        let seed_bytes = Arc::clone(&bytes);
                        if let Ok(stats) = tokio::task::spawn_blocking(move || {
                            cache_for_seed.put_public(&seed_uri, &seed_mime, &seed_bytes)
                        })
                        .await
                        {
                            let _ = evt_tx
                                .send_async(BackendEvent::CacheStatsUpdated(stats))
                                .await;
                        }

                        let entry = SoundboardClipEntry {
                            shortcode,
                            mxc_uri,
                            body,
                            mime_type: Some(mime_type),
                            size_bytes: Some(bytes.len() as u64),
                            duration_ms,
                        };
                        let _ = pack_msg_tx
                            .send(PackActorMsg::SoundboardClipUploaded {
                                target_id,
                                state_key,
                                base_pack,
                                entry,
                            })
                            .await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "soundboard".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::ToggleReaction {
                room_id,
                target_event_id,
                key,
            } => {
                if let Err(err) = backend
                    .toggle_reaction(&room_id, &target_event_id, &key)
                    .await
                {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "toggle_reaction".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            }
            BackendEffect::SendAttachment {
                room_id,
                filename,
                mime_type,
                bytes,
                thread_root_event_id,
            } => {
                let r_seed = room_id.clone();
                let f_seed = filename.clone();
                let m_seed = mime_type.clone();
                let b_seed = Arc::clone(&bytes);
                let is_thread_reply = thread_root_event_id.is_some();
                match backend
                    .send_attachment(SendAttachmentRequest {
                        room_id: room_id.clone(),
                        filename,
                        mime_type,
                        bytes,
                        thread_root_event_id,
                    })
                    .await
                {
                    Ok(event_id) => {
                        if m_seed.starts_with("image/")
                            && b_seed.len() <= MAX_PRIVATE_IMAGE_PREVIEW_BYTES
                        {
                            let cache_for_seed = Arc::clone(&media_cache);
                            let e_seed = event_id.clone();
                            if let Ok(stats) = tokio::task::spawn_blocking(move || {
                                cache_for_seed
                                    .put_private(&r_seed, &e_seed, &f_seed, &m_seed, &b_seed)
                            })
                            .await
                            {
                                let _ = evt_tx
                                    .send_async(BackendEvent::CacheStatsUpdated(stats))
                                    .await;
                            }
                        }
                        if !is_thread_reply {
                            if let Ok(Some(confirmed)) =
                                backend.mark_room_as_read(&room_id, Some(&event_id)).await
                            {
                                let _ = evt_tx
                                    .send_async(BackendEvent::RoomReadStateUpdated {
                                        room_id,
                                        last_read_event_id: Some(confirmed),
                                        receipts_by_event: None,
                                    })
                                    .await;
                            }
                        }
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "send_attachment".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::SendVoiceNote {
                room_id,
                filename,
                mime_type,
                duration_ms,
                waveform,
                data,
                reply_to_event_id,
            } => {
                let r_seed = room_id.clone();
                let f_seed = filename.clone();
                let m_seed = mime_type.clone();
                let d_seed = if data.len() <= MAX_PRIVATE_IMAGE_PREVIEW_BYTES {
                    Some(Arc::<[u8]>::from(data.as_slice()))
                } else {
                    None
                };
                match backend
                    .send_voice_note(SendVoiceNoteRequest {
                        room_id: room_id.clone(),
                        filename,
                        mime_type,
                        duration_ms,
                        waveform,
                        data,
                        reply_to_event_id,
                    })
                    .await
                {
                    Ok(event_id) => {
                        if let Some(b_seed) = d_seed {
                            let cache_for_seed = Arc::clone(&media_cache);
                            let e_seed = event_id.clone();
                            if let Ok(stats) = tokio::task::spawn_blocking(move || {
                                cache_for_seed
                                    .put_private(&r_seed, &e_seed, &f_seed, &m_seed, &b_seed)
                            })
                            .await
                            {
                                let _ = evt_tx
                                    .send_async(BackendEvent::CacheStatsUpdated(stats))
                                    .await;
                            }
                        }
                        if let Ok(Some(confirmed)) =
                            backend.mark_room_as_read(&room_id, Some(&event_id)).await
                        {
                            let _ = evt_tx
                                .send_async(BackendEvent::RoomReadStateUpdated {
                                    room_id,
                                    last_read_event_id: Some(confirmed),
                                    receipts_by_event: None,
                                })
                                .await;
                        }
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "send_voice_note".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::DownloadAttachment { room_id, event_id } => {
                let cache_for_get = Arc::clone(&media_cache);
                let r_get = room_id.clone();
                let e_get = event_id.clone();
                let cached =
                    tokio::task::spawn_blocking(move || cache_for_get.get_private(&r_get, &e_get))
                        .await
                        .ok()
                        .flatten();

                if let Some(hit) = cached {
                    let _ = evt_tx
                        .send_async(BackendEvent::AttachmentDecrypted {
                            room_id: hit.room_id,
                            event_id: hit.event_id,
                            filename: hit.filename,
                            mime_type: hit.mime_type,
                            data: hit.data,
                        })
                        .await;
                    return;
                }

                match backend.download_attachment(&room_id, &event_id).await {
                    Ok(dl) => {
                        let cache_for_put = Arc::clone(&media_cache);
                        let r_put = dl.room_id.clone();
                        let e_put = dl.event_id.clone();
                        let f_put = dl.filename.clone();
                        let m_put = dl.mime_type.clone();
                        let d_put = Arc::clone(&dl.data);
                        let _ = evt_tx
                            .send_async(BackendEvent::AttachmentDecrypted {
                                room_id: dl.room_id,
                                event_id: dl.event_id,
                                filename: dl.filename,
                                mime_type: dl.mime_type,
                                data: dl.data,
                            })
                            .await;
                        if let Ok(stats) = tokio::task::spawn_blocking(move || {
                            cache_for_put.put_private(&r_put, &e_put, &f_put, &m_put, &d_put)
                        })
                        .await
                        {
                            let _ = evt_tx
                                .send_async(BackendEvent::CacheStatsUpdated(stats))
                                .await;
                        }
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "download_attachment".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::FetchPrivateImagePreview { room_id, event_id } => {
                let cache_for_get = Arc::clone(&media_cache);
                let r_get = room_id.clone();
                let e_get = event_id.clone();
                let cached =
                    tokio::task::spawn_blocking(move || cache_for_get.get_private(&r_get, &e_get))
                        .await
                        .ok()
                        .flatten();

                if let Some(hit) = cached {
                    if hit.data.len() > MAX_PRIVATE_IMAGE_PREVIEW_BYTES {
                        let _ = evt_tx
                            .send_async(BackendEvent::PrivateImagePreviewError {
                                room_id,
                                event_id,
                                reason: "Image exceeds 16 MiB inline preview limit".to_owned(),
                            })
                            .await;
                    } else {
                        let _ = evt_tx
                            .send_async(BackendEvent::PrivateImagePreviewReady {
                                room_id: hit.room_id,
                                event_id: hit.event_id,
                                mime_type: hit.mime_type,
                                data: hit.data,
                            })
                            .await;
                    }
                    return;
                }

                match backend.download_attachment(&room_id, &event_id).await {
                    Ok(dl) => {
                        let cache_for_put = Arc::clone(&media_cache);
                        let r_put = dl.room_id.clone();
                        let e_put = dl.event_id.clone();
                        let f_put = dl.filename.clone();
                        let m_put = dl.mime_type.clone();
                        let d_put = Arc::clone(&dl.data);
                        if let Ok(stats) = tokio::task::spawn_blocking(move || {
                            cache_for_put.put_private(&r_put, &e_put, &f_put, &m_put, &d_put)
                        })
                        .await
                        {
                            let _ = evt_tx
                                .send_async(BackendEvent::CacheStatsUpdated(stats))
                                .await;
                        }

                        if dl.data.len() > MAX_PRIVATE_IMAGE_PREVIEW_BYTES {
                            let _ = evt_tx
                                .send_async(BackendEvent::PrivateImagePreviewError {
                                    room_id: dl.room_id,
                                    event_id: dl.event_id,
                                    reason: "Image exceeds 16 MiB inline preview limit".to_owned(),
                                })
                                .await;
                        } else {
                            let _ = evt_tx
                                .send_async(BackendEvent::PrivateImagePreviewReady {
                                    room_id: dl.room_id,
                                    event_id: dl.event_id,
                                    mime_type: dl.mime_type,
                                    data: dl.data,
                                })
                                .await;
                        }
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::PrivateImagePreviewError {
                                room_id,
                                event_id,
                                reason: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::FetchLightboxImage { request_id, source } => match source {
                crate::protocol::LightboxMediaSource::PrivateAttachment { room_id, event_id } => {
                    let cache_for_get = Arc::clone(&media_cache);
                    let r_get = room_id.clone();
                    let e_get = event_id.clone();
                    let cached = tokio::task::spawn_blocking(move || {
                        cache_for_get.get_private(&r_get, &e_get)
                    })
                    .await
                    .ok()
                    .flatten();

                    if let Some(hit) = cached {
                        if hit.data.len() > MAX_PRIVATE_IMAGE_PREVIEW_BYTES {
                            let _ = evt_tx
                                .send_async(BackendEvent::LightboxImageError {
                                    request_id,
                                    reason: "Image exceeds 16 MiB lightbox limit".to_owned(),
                                })
                                .await;
                        } else {
                            let _ = evt_tx
                                .send_async(BackendEvent::LightboxImageReady {
                                    request_id,
                                    mime_type: hit.mime_type,
                                    data: hit.data,
                                })
                                .await;
                        }
                        return;
                    }

                    match backend.download_attachment(&room_id, &event_id).await {
                        Ok(dl) => {
                            let cache_for_put = Arc::clone(&media_cache);
                            let r_put = dl.room_id.clone();
                            let e_put = dl.event_id.clone();
                            let f_put = dl.filename.clone();
                            let m_put = dl.mime_type.clone();
                            let d_put = Arc::clone(&dl.data);
                            if let Ok(stats) = tokio::task::spawn_blocking(move || {
                                cache_for_put.put_private(&r_put, &e_put, &f_put, &m_put, &d_put)
                            })
                            .await
                            {
                                let _ = evt_tx
                                    .send_async(BackendEvent::CacheStatsUpdated(stats))
                                    .await;
                            }

                            if dl.data.len() > MAX_PRIVATE_IMAGE_PREVIEW_BYTES {
                                let _ = evt_tx
                                    .send_async(BackendEvent::LightboxImageError {
                                        request_id,
                                        reason: "Image exceeds 16 MiB lightbox limit".to_owned(),
                                    })
                                    .await;
                            } else {
                                let _ = evt_tx
                                    .send_async(BackendEvent::LightboxImageReady {
                                        request_id,
                                        mime_type: dl.mime_type,
                                        data: dl.data,
                                    })
                                    .await;
                            }
                        }
                        Err(err) => {
                            let _ = evt_tx
                                .send_async(BackendEvent::LightboxImageError {
                                    request_id,
                                    reason: err.to_string(),
                                })
                                .await;
                        }
                    }
                }
                crate::protocol::LightboxMediaSource::PublicMedia { mxc_uri } => {
                    let backend_ref = Arc::clone(&backend);
                    let uri_for_fetch = mxc_uri.clone();
                    match media_cache
                        .get_or_fetch_public(&mxc_uri, || async move {
                            backend_ref.download_public_media(&uri_for_fetch).await
                        })
                        .await
                    {
                        Ok((blob, stats)) => {
                            let _ = evt_tx
                                .send_async(BackendEvent::CacheStatsUpdated(stats))
                                .await;
                            if blob.data.len() > MAX_PRIVATE_IMAGE_PREVIEW_BYTES {
                                let _ = evt_tx
                                    .send_async(BackendEvent::LightboxImageError {
                                        request_id,
                                        reason: "Image exceeds 16 MiB lightbox limit".to_owned(),
                                    })
                                    .await;
                            } else {
                                let _ = evt_tx
                                    .send_async(BackendEvent::LightboxImageReady {
                                        request_id,
                                        mime_type: blob.mime_type,
                                        data: blob.data,
                                    })
                                    .await;
                            }
                        }
                        Err(err) => {
                            let _ = evt_tx
                                .send_async(BackendEvent::LightboxImageError {
                                    request_id,
                                    reason: err.to_string(),
                                })
                                .await;
                        }
                    }
                }
            },
            BackendEffect::EditMessage {
                room_id,
                target_event_id,
                new_body,
                formatted_html,
            } => {
                if let Err(err) = backend
                    .edit_message(EditMessageRequest {
                        room_id,
                        target_event_id,
                        new_body,
                        formatted_html,
                    })
                    .await
                {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "edit".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            }
            BackendEffect::RedactMessage {
                room_id,
                target_event_id,
                reason,
            } => {
                if let Err(err) = backend
                    .redact_message(&room_id, &target_event_id, reason)
                    .await
                {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "redact".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            }
            BackendEffect::RecoverEncryption {
                recovery_key,
                fix_backup,
            } => match backend.recover_encryption(recovery_key, fix_backup).await {
                Ok(()) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::RecoveryCompleted {
                            generated_key: None,
                        })
                        .await;
                }
                Err(err) => {
                    tracing::warn!(error = %err, "4S encryption recovery failed");
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "recovery".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            },
            BackendEffect::EnableRecovery { passphrase } => {
                match backend.enable_recovery(passphrase).await {
                    Ok(generated_key) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::RecoveryCompleted {
                                generated_key: Some(generated_key),
                            })
                            .await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "recovery".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::FetchEncryptionRecoveryState => {
                tracing::debug!("Fetching 4S encryption recovery state");
                match backend.fetch_encryption_recovery_state().await {
                    Ok(snapshot) => {
                        tracing::debug!(
                            state = ?snapshot.state,
                            cross_signing_ready = snapshot.is_cross_signing_ready,
                            backup_enabled = snapshot.is_backup_enabled,
                            "Fetched 4S encryption recovery state"
                        );
                        let _ = evt_tx
                            .send_async(BackendEvent::RecoveryStatusUpdated(snapshot))
                            .await;
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "Failed fetching 4S encryption recovery state");
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "recovery".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::RecoverWithKey { recovery_key } => {
                tracing::info!("Attempting 4S recovery with recovery key");
                match backend.recover_with_key(recovery_key).await {
                    Ok(snapshot) => {
                        tracing::info!(
                            state = ?snapshot.state,
                            cross_signing_ready = snapshot.is_cross_signing_ready,
                            backup_enabled = snapshot.is_backup_enabled,
                            "4S recovery succeeded"
                        );
                        let _ = evt_tx
                            .send_async(BackendEvent::RecoveryStatusUpdated(snapshot))
                            .await;
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "4S recovery failed");
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "recovery".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::ResetRecoveryKey => {
                tracing::info!("Resetting 4S recovery key");
                match backend.reset_recovery_key().await {
                    Ok(snapshot) => {
                        tracing::info!(
                            state = ?snapshot.state,
                            cross_signing_ready = snapshot.is_cross_signing_ready,
                            "4S recovery key reset succeeded"
                        );
                        let _ = evt_tx
                            .send_async(BackendEvent::RecoveryStatusUpdated(snapshot))
                            .await;
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "4S recovery key reset failed");
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "recovery".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::ExportRoomKeys { path, passphrase } => {
                let display_path = path.display().to_string();
                tracing::info!("Exporting E2EE room keys");
                match backend.export_room_keys(path, passphrase).await {
                    Ok(()) => {
                        tracing::info!("E2EE room key export completed");
                        let _ = evt_tx
                            .send_async(BackendEvent::RoomKeysExported { path: display_path })
                            .await;
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "E2EE room key export failed");
                        let _ = evt_tx
                            .send_async(BackendEvent::RoomKeyBackupFailed {
                                error: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::ImportRoomKeys { path, passphrase } => {
                tracing::info!("Importing E2EE room keys");
                match backend.import_room_keys(path, passphrase).await {
                    Ok((imported_count, total_count)) => {
                        tracing::info!(
                            imported_count,
                            total_count,
                            "E2EE room key import completed"
                        );
                        let _ = evt_tx
                            .send_async(BackendEvent::RoomKeysImported {
                                imported_count,
                                total_count,
                            })
                            .await;
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "E2EE room key import failed");
                        let _ = evt_tx
                            .send_async(BackendEvent::RoomKeyBackupFailed {
                                error: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::BootstrapCrossSigning { password } => {
                tracing::info!(has_password = password.is_some(), "Bootstrapping cross-signing");
                match backend.bootstrap_cross_signing(password).await {
                    Ok(()) => {
                        tracing::info!("Cross-signing bootstrap completed");
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "Cross-signing bootstrap failed");
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "bootstrap_cross_signing".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::StartUserVerification { user_id } => {
                tracing::info!(user_id = %user_id, "Requesting user verification");
                match backend.request_user_verification(&user_id).await {
                    Ok(flow_id) => {
                        tracing::info!(user_id = %user_id, flow_id = %flow_id, "User verification requested");
                    }
                    Err(err) => {
                        tracing::warn!(user_id = %user_id, error = %err, "User verification request failed");
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "request_user_verification".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::StartDeviceVerification { user_id, device_id } => {
                tracing::info!(user_id = %user_id, device_id = %device_id, "Requesting device verification");
                match backend
                    .request_device_verification(&user_id, &device_id)
                    .await
                {
                    Ok(flow_id) => {
                        tracing::info!(user_id = %user_id, device_id = %device_id, flow_id = %flow_id, "Device verification requested");
                    }
                    Err(err) => {
                        tracing::warn!(user_id = %user_id, device_id = %device_id, error = %err, "Device verification request failed");
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "request_device_verification".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::RequestDeviceVerification { user_id, device_id } => {
                tracing::info!(
                    user_id = %user_id,
                    device_id = %device_id,
                    "Requesting SAS verification"
                );
                let res = if device_id.trim().is_empty() {
                    backend.request_user_verification(&user_id).await
                } else {
                    backend
                        .request_device_verification(&user_id, &device_id)
                        .await
                };
                match res {
                    Ok(flow_id) => {
                        tracing::info!(
                            user_id = %user_id,
                            device_id = %device_id,
                            flow_id = %flow_id,
                            "SAS verification request sent"
                        );
                    }
                    Err(err) => {
                        tracing::warn!(
                            user_id = %user_id,
                            device_id = %device_id,
                            error = %err,
                            "SAS verification request failed"
                        );
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "request_device_verification".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::AcceptVerification { flow_id } => {
                if let Err(err) = backend.accept_verification(&flow_id).await {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "accept_verification".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            }
            BackendEffect::ConfirmSas { flow_id } => {
                if let Err(err) = backend.confirm_sas(&flow_id).await {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "confirm_sas".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            }
            BackendEffect::MismatchSas { flow_id } => {
                if let Err(err) = backend.mismatch_sas(&flow_id).await {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "mismatch_sas".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            }
            BackendEffect::CancelVerification { flow_id } => {
                if let Err(err) = backend.cancel_verification(&flow_id).await {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "cancel_verification".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            }
            BackendEffect::SetPrivateCacheMode(mode) => {
                if let Ok(stats) =
                    tokio::task::spawn_blocking(move || media_cache.set_private_mode(mode)).await
                {
                    let _ = evt_tx
                        .send_async(BackendEvent::CacheStatsUpdated(stats))
                        .await;
                }
            }
            BackendEffect::SetPublicCacheMaxMb(max_mb) => {
                if let Ok(stats) =
                    tokio::task::spawn_blocking(move || media_cache.set_public_max_mb(max_mb)).await
                {
                    let _ = evt_tx
                        .send_async(BackendEvent::CacheStatsUpdated(stats))
                        .await;
                }
            }
            BackendEffect::ClearPublicCache => {
                if let Ok(stats) =
                    tokio::task::spawn_blocking(move || media_cache.clear_public()).await
                {
                    let _ = evt_tx
                        .send_async(BackendEvent::CacheStatsUpdated(stats))
                        .await;
                }
            }
            BackendEffect::WipePrivateCache => {
                if let Ok(stats) =
                    tokio::task::spawn_blocking(move || media_cache.wipe_private_blobs()).await
                {
                    let _ = evt_tx
                        .send_async(BackendEvent::CacheStatsUpdated(stats))
                        .await;
                }
            }
            BackendEffect::WipePrivateRamCache => {
                if let Ok(stats) =
                    tokio::task::spawn_blocking(move || media_cache.wipe_private_ram_only()).await
                {
                    let _ = evt_tx
                        .send_async(BackendEvent::CacheStatsUpdated(stats))
                        .await;
                }
            }
            BackendEffect::TrimForTray => {
                if let Ok(stats) =
                    tokio::task::spawn_blocking(move || media_cache.wipe_private_ram_only()).await
                {
                    let _ = evt_tx
                        .send_async(BackendEvent::CacheStatsUpdated(stats))
                        .await;
                }
                backend.trim_transient_caches().await;
            }
            BackendEffect::SetTyping { room_id, typing } => {
                if let Err(err) = backend.set_typing(&room_id, typing).await {
                    tracing::debug!(room_id = %room_id, typing, %err, "Ignoring best-effort typing notice failure");
                }
            }
            BackendEffect::MarkRoomAsRead { room_id, event_id } => {
                match backend
                    .mark_room_as_read(&room_id, event_id.as_deref())
                    .await
                {
                    Ok(confirmed) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::RoomReadStateUpdated {
                                room_id,
                                last_read_event_id: confirmed,
                                receipts_by_event: None,
                            })
                            .await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "mark_room_as_read".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::SearchRoomMessages { room_id, query } => {
                match backend.search_room_messages(&room_id, &query).await {
                    Ok((server_results, server_search_used)) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::RoomSearchResultsUpdated {
                                room_id,
                                query,
                                server_results,
                                server_search_used,
                            })
                            .await;
                    }
                    Err(err) => {
                        tracing::debug!(
                            room_id = %room_id,
                            query = %query,
                            %err,
                            "Best-effort server room search failed; keeping local results"
                        );
                        let _ = evt_tx
                            .send_async(BackendEvent::RoomSearchResultsUpdated {
                                room_id,
                                query,
                                server_results: Vec::new(),
                                server_search_used: false,
                            })
                            .await;
                    }
                }
            }
            BackendEffect::FetchPinnedMessages { room_id } => {
                refresh_and_emit_pinned_messages(backend.as_ref(), &evt_tx, room_id).await;
            }
            BackendEffect::PinMessage { room_id, event_id } => {
                match backend.pin_message(&room_id, &event_id).await {
                    Ok(()) => {
                        refresh_and_emit_pinned_messages(backend.as_ref(), &evt_tx, room_id).await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "pin_message".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::UnpinMessage { room_id, event_id } => {
                match backend.unpin_message(&room_id, &event_id).await {
                    Ok(()) => {
                        refresh_and_emit_pinned_messages(backend.as_ref(), &evt_tx, room_id).await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "unpin_message".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::ForwardMessage {
                source_room_id,
                event_id,
                target_room_id,
            } => {
                match backend
                    .forward_message(&source_room_id, &event_id, &target_room_id)
                    .await
                {
                    Ok(new_event_id) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::MessageForwarded {
                                source_room_id,
                                event_id,
                                target_room_id,
                                new_event_id,
                            })
                            .await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::MessageForwardFailed {
                                source_room_id,
                                event_id,
                                target_room_id,
                                error: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::FetchPublicRooms {
                server,
                search_term,
                since,
            } => {
                match backend
                    .fetch_public_rooms(server, search_term, since)
                    .await
                {
                    Ok(page) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::PublicRoomsLoaded(page))
                            .await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::PublicRoomsFailed {
                                error: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::RetryMessageDecryption { room_id, event_id } => {
                match backend.retry_message_decryption(&room_id, &event_id).await {
                    Ok(true) => {}
                    Ok(false) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "retry_decryption".to_owned(),
                                message: "Decryption key is not yet available.".to_owned(),
                            })
                            .await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "retry_decryption".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::FetchRoomNotificationMode { room_id } => {
                match backend.fetch_room_notification_mode(&room_id).await {
                    Ok(mode) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::RoomNotificationModeUpdated { room_id, mode })
                            .await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "fetch_room_notification_mode".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::SetRoomNotificationMode { room_id, mode } => {
                match backend.set_room_notification_mode(&room_id, mode).await {
                    Ok(()) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::RoomNotificationModeUpdated { room_id, mode })
                            .await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "set_room_notification_mode".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::FetchAccountProfile => {
                refresh_and_emit_account_profile(backend.as_ref(), &evt_tx).await;
            }
            BackendEffect::UpdateOwnDisplayName { display_name } => {
                match backend.update_own_display_name(&display_name).await {
                    Ok(()) => {
                        refresh_and_emit_account_profile(backend.as_ref(), &evt_tx).await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "update_own_display_name".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::UpdateOwnAvatar { file_path } => {
                match backend.update_own_avatar(PathBuf::from(file_path)).await {
                    Ok(()) => {
                        refresh_and_emit_account_profile(backend.as_ref(), &evt_tx).await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "update_own_avatar".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::UpdateOwnAvatarBytes { data, mime_type } => {
                match backend.update_own_avatar_bytes(data, mime_type).await {
                    Ok(()) => {
                        refresh_and_emit_account_profile(backend.as_ref(), &evt_tx).await;
                    }
                    Err(err) => {
                        let _ = evt_tx
                            .send_async(BackendEvent::Error {
                                scope: "update_own_avatar".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    }
                }
            }
            BackendEffect::FetchAccountDevices => {
                refresh_and_emit_account_devices(backend.as_ref(), &evt_tx).await;
            }
            BackendEffect::DeleteAccountDevice {
                device_id,
                password,
            } => match backend.delete_account_device(&device_id, password).await {
                Ok(()) => {
                    refresh_and_emit_account_devices(backend.as_ref(), &evt_tx).await;
                }
                Err(err) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "delete_account_device".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            },
            BackendEffect::FetchIgnoredUsers => {
                refresh_and_emit_ignored_users(backend.as_ref(), &evt_tx).await;
            }
            BackendEffect::IgnoreUser { user_id } => match backend.ignore_user(&user_id).await {
                Ok(()) => {
                    refresh_and_emit_ignored_users(backend.as_ref(), &evt_tx).await;
                }
                Err(err) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "ignore_user".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            },
            BackendEffect::UnignoreUser { user_id } => match backend.unignore_user(&user_id).await {
                Ok(()) => {
                    refresh_and_emit_ignored_users(backend.as_ref(), &evt_tx).await;
                }
                Err(err) => {
                    let _ = evt_tx
                        .send_async(BackendEvent::Error {
                            scope: "unignore_user".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            },
            BackendEffect::SendCallNotification {
                room_id,
                notification_type,
                lifetime_ms,
            } => {
                if let Err(err) = backend
                    .send_call_notification(
                        &room_id,
                        matches!(notification_type, CallNotificationType::Ring),
                        lifetime_ms,
                    )
                    .await
                {
                    tracing::warn!(room_id = %room_id, %err, "Failed sending MSC4075 call notification");
                }
            }
            BackendEffect::SendCallDecline {
                room_id,
                notification_event_id,
            } => {
                if let Err(err) = backend
                    .send_call_decline(&room_id, &notification_event_id)
                    .await
                {
                    tracing::warn!(
                        room_id = %room_id,
                        notification_event_id = %notification_event_id,
                        %err,
                        "Failed sending MSC4310 call decline"
                    );
                }
            }
            BackendEffect::SendCallSummary {
                room_id,
                duration_secs,
                caller_mxid,
            } => {
                if let Err(err) = backend
                    .send_call_summary(&room_id, duration_secs, &caller_mxid)
                    .await
                {
                    tracing::warn!(
                        room_id = %room_id,
                        duration_secs,
                        %err,
                        "Failed sending call summary notice"
                    );
                }
            }
            BackendEffect::SetUserStatus { status } => {
                if let Err(err) = backend.set_user_status(status).await {
                    tracing::warn!(?status, %err, "Failed persisting dev.ratrix.presence account data");
                }
            }
            BackendEffect::ApplyUserPresence { status } => {
                if let Err(err) = backend.apply_user_presence(status).await {
                    tracing::debug!(?status, %err, "Best-effort Matrix presence update failed");
                }
            }
            BackendEffect::ShutdownActor => {}
        }
    });
}

async fn refresh_and_emit_room_members<B: MatrixBackend>(
    backend: &B,
    evt_tx: &flume::Sender<BackendEvent>,
    room_id: String,
) {
    match backend.fetch_room_members(&room_id).await {
        Ok(snapshot) => {
            let _ = evt_tx
                .send_async(BackendEvent::RoomMembersUpdated { room_id, snapshot })
                .await;
        }
        Err(err) => {
            let _ = evt_tx
                .send_async(BackendEvent::Error {
                    scope: "fetch_room_members".to_owned(),
                    message: err.to_string(),
                })
                .await;
        }
    }
}

async fn refresh_and_emit_room_settings<B: MatrixBackend>(
    backend: &B,
    evt_tx: &flume::Sender<BackendEvent>,
    room_id: String,
) {
    match backend.fetch_room_settings(&room_id).await {
        Ok(snapshot) => {
            let _ = evt_tx
                .send_async(BackendEvent::RoomSettingsUpdated { room_id, snapshot })
                .await;
        }
        Err(err) => {
            let _ = evt_tx
                .send_async(BackendEvent::Error {
                    scope: "fetch_room_settings".to_owned(),
                    message: err.to_string(),
                })
                .await;
        }
    }
}

async fn refresh_and_emit_space_settings<B: MatrixBackend>(
    backend: &B,
    evt_tx: &flume::Sender<BackendEvent>,
    space_id: String,
) {
    match backend.fetch_space_settings(&space_id).await {
        Ok(snapshot) => {
            let _ = evt_tx
                .send_async(BackendEvent::SpaceSettingsLoaded(snapshot))
                .await;
        }
        Err(err) => {
            let _ = evt_tx
                .send_async(BackendEvent::Error {
                    scope: "fetch_space_settings".to_owned(),
                    message: err.to_string(),
                })
                .await;
        }
    }
}

async fn refresh_and_emit_room_or_space_settings<B: MatrixBackend>(
    backend: &B,
    evt_tx: &flume::Sender<BackendEvent>,
    room_id: String,
) {
    if let Ok(snap) = backend.fetch_space_settings(&room_id).await {
        let _ = evt_tx
            .send_async(BackendEvent::SpaceSettingsLoaded(snap))
            .await;
    } else {
        refresh_and_emit_room_settings(backend, evt_tx, room_id).await;
    }
}

async fn refresh_and_emit_pinned_messages<B: MatrixBackend>(
    backend: &B,
    evt_tx: &flume::Sender<BackendEvent>,
    room_id: String,
) {
    match backend.fetch_pinned_messages(&room_id).await {
        Ok(snapshot) => {
            let _ = evt_tx
                .send_async(BackendEvent::RoomPinnedMessagesUpdated { room_id, snapshot })
                .await;
        }
        Err(err) => {
            let _ = evt_tx
                .send_async(BackendEvent::Error {
                    scope: "fetch_pinned_messages".to_owned(),
                    message: err.to_string(),
                })
                .await;
        }
    }
}

async fn refresh_and_emit_account_profile<B: MatrixBackend>(
    backend: &B,
    evt_tx: &flume::Sender<BackendEvent>,
) {
    match backend.fetch_account_profile().await {
        Ok(profile) => {
            let _ = evt_tx
                .send_async(BackendEvent::AccountProfileUpdated { profile })
                .await;
        }
        Err(err) => {
            let _ = evt_tx
                .send_async(BackendEvent::Error {
                    scope: "fetch_account_profile".to_owned(),
                    message: err.to_string(),
                })
                .await;
        }
    }
}

async fn refresh_and_emit_account_devices<B: MatrixBackend>(
    backend: &B,
    evt_tx: &flume::Sender<BackendEvent>,
) {
    match backend.fetch_account_devices().await {
        Ok(devices) => {
            let _ = evt_tx
                .send_async(BackendEvent::AccountDevicesUpdated { devices })
                .await;
        }
        Err(err) => {
            let _ = evt_tx
                .send_async(BackendEvent::Error {
                    scope: "fetch_account_devices".to_owned(),
                    message: err.to_string(),
                })
                .await;
        }
    }
}

async fn refresh_and_emit_ignored_users<B: MatrixBackend>(
    backend: &B,
    evt_tx: &flume::Sender<BackendEvent>,
) {
    match backend.fetch_ignored_users().await {
        Ok(user_ids) => {
            let _ = evt_tx
                .send_async(BackendEvent::IgnoredUsersUpdated { user_ids })
                .await;
        }
        Err(err) => {
            let _ = evt_tx
                .send_async(BackendEvent::Error {
                    scope: "fetch_ignored_users".to_owned(),
                    message: err.to_string(),
                })
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc, Mutex as StdMutex,
        },
        time::Duration,
    };

    use crate::{
        actor::{
            create_bridge, handle_pack_actor_msg, run_core_actor, run_core_actor_with_cache,
            PackActorMsg, PackCoordinator, PackWriteOp, MAX_PRIVATE_IMAGE_PREVIEW_BYTES,
        },
        backend::{
            BackendError, CreateRoomRequest, CreateSpaceChannelRequest, DownloadedAttachment,
            EditMessageRequest, LoginConfig, MatrixBackend, OAuthLoginConfig, PaginatedBatch,
            RestoreConfig, SendAttachmentRequest, SendMessageRequest, SendStickerRequest,
            SendVoiceNoteRequest,
        },
        cache::SplitMediaCache,
        domain::{AuthState, E2eeBannerState, LayoutMode, SessionMeta, SyncLifecycle},
        image_pack::{ImagePack, ImagePackEntry, ImagePackUsage},
        protocol::{BackendEvent, CoreCommand, CoreEvent},
        soundboard_pack::SoundboardPack,
        state::AppState,
    };

    type MockSearchResultsMap =
        std::collections::HashMap<(String, String), (Vec<crate::domain::RoomSearchResult>, bool)>;
    type MockKnockRecord = (String, Vec<String>, Option<String>);

    #[derive(Default)]
    struct MockMatrixBackend {
        logout_calls: AtomicUsize,
        shutdown_calls: AtomicUsize,
        public_fetch_calls: AtomicUsize,
        private_fetch_calls: AtomicUsize,
        fail_pack_puts: AtomicBool,
        stall_create_space: AtomicBool,
        evt_tx: StdMutex<Option<flume::Sender<BackendEvent>>>,
        recorded_image_packs: StdMutex<Vec<Option<ImagePack>>>,
        recorded_soundboards: StdMutex<Vec<Option<SoundboardPack>>>,
        recorded_space_ops: StdMutex<Vec<String>>,
        recorded_left_rooms: StdMutex<Vec<String>>,
        recorded_hierarchy_fetches: StdMutex<Vec<String>>,
        mock_hierarchy_responses:
            StdMutex<std::collections::HashMap<String, Vec<crate::domain::SpaceChildPreview>>>,
        recorded_joined_space_rooms: StdMutex<Vec<(String, Vec<String>)>>,
        knock_required_rooms: StdMutex<std::collections::HashSet<String>>,
        recorded_knocks: StdMutex<Vec<MockKnockRecord>>,
        mock_room_members:
            StdMutex<std::collections::HashMap<String, crate::domain::RoomMembersSnapshot>>,
        recorded_moderation_ops: StdMutex<Vec<String>>,
        fail_invite_rooms: StdMutex<std::collections::HashSet<String>>,
        mock_room_settings:
            StdMutex<std::collections::HashMap<String, crate::domain::RoomSettingsSnapshot>>,
        fail_room_settings_op: StdMutex<Option<String>>,
        mock_space_settings:
            StdMutex<std::collections::HashMap<String, crate::domain::SpaceSettingsSnapshot>>,
        fail_space_settings_op: StdMutex<Option<String>>,
        next_space_channel_seq: AtomicUsize,
        recorded_typing: StdMutex<Vec<(String, bool)>>,
        recorded_read_marks: StdMutex<Vec<(String, Option<String>)>>,
        recorded_voice_notes: StdMutex<Vec<SendVoiceNoteRequest>>,
        mock_search_results: StdMutex<MockSearchResultsMap>,
        mock_pinned: StdMutex<std::collections::HashMap<String, Vec<String>>>,
        mock_notification_modes:
            StdMutex<std::collections::HashMap<String, crate::domain::RoomNotificationMode>>,
        recorded_e2ee_ops: StdMutex<Vec<String>>,
        mock_profile: StdMutex<Option<crate::domain::AccountProfileSnapshot>>,
        mock_devices: StdMutex<Vec<crate::domain::AccountDeviceItem>>,
        mock_ignored_users: StdMutex<Vec<String>>,
        mock_retry_decrypted:
            StdMutex<std::collections::HashMap<(String, String), crate::domain::TimelineEventItem>>,
    }

    impl MatrixBackend for MockMatrixBackend {
        async fn discover_homeserver_auth(
            &self,
            input: &str,
        ) -> Result<crate::domain::HomeserverAuthDiscovery, BackendError> {
            Ok(crate::domain::HomeserverAuthDiscovery {
                input: input.to_owned(),
                resolved_homeserver_url: format!("https://{input}"),
                oauth_supported: input.contains("matrix.org"),
                oauth_issuer: input
                    .contains("matrix.org")
                    .then(|| "https://account.matrix.org".to_owned()),
                oauth_create_account_supported: input.contains("matrix.org"),
                account_management_url: input
                    .contains("matrix.org")
                    .then(|| "https://account.matrix.org/account".to_owned()),
                password_supported: !input.contains("matrix.org"),
            })
        }

        async fn start_oauth_login(
            &self,
            cfg: OAuthLoginConfig,
            evt_tx: flume::Sender<BackendEvent>,
        ) -> Result<SessionMeta, BackendError> {
            let _ = evt_tx
                .send_async(BackendEvent::OAuthBrowserReady {
                    homeserver_url: cfg.homeserver_input.clone(),
                    authorization_url: "https://account.matrix.org/authorize?state=mock".to_owned(),
                    redirect_uri: "http://127.0.0.1:41234/oauth/callback".to_owned(),
                })
                .await;
            Ok(SessionMeta {
                homeserver_url: cfg.homeserver_input,
                user_id: "@oauth:matrix.org".to_owned(),
                device_id: "OAUTHDEV".to_owned(),
                cross_signing_ready: true,
            })
        }

        async fn cancel_oauth_login(&self) -> Result<(), BackendError> {
            Ok(())
        }

        async fn login(
            &self,
            cfg: LoginConfig,
            evt_tx: flume::Sender<BackendEvent>,
        ) -> Result<SessionMeta, BackendError> {
            *self.evt_tx.lock().expect("lock evt_tx") = Some(evt_tx.clone());
            let _ = evt_tx
                .send_async(BackendEvent::SyncLifecycleChanged(SyncLifecycle::Syncing))
                .await;
            Ok(SessionMeta {
                homeserver_url: cfg.homeserver_url,
                user_id: format!("@{}:localhost:8008", cfg.username),
                device_id: "MOCKDEV".to_owned(),
                cross_signing_ready: true,
            })
        }

        async fn restore_session(
            &self,
            _cfg: RestoreConfig,
            _evt_tx: flume::Sender<BackendEvent>,
        ) -> Result<SessionMeta, BackendError> {
            Err(BackendError::NotAuthenticated)
        }

        async fn logout(&self) -> Result<(), BackendError> {
            self.logout_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn shutdown(&self) -> Result<(), BackendError> {
            self.shutdown_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn create_space(
            &self,
            name: String,
            topic: Option<String>,
            invite_user_ids: Vec<String>,
        ) -> Result<String, BackendError> {
            self.recorded_space_ops
                .lock()
                .expect("lock recorded_space_ops")
                .push(format!(
                    "create:{name}:{}:{}",
                    topic.as_deref().unwrap_or(""),
                    invite_user_ids.join(",")
                ));
            if self.stall_create_space.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
            Ok("!space:localhost:8008".to_owned())
        }

        async fn update_space_profile(
            &self,
            space_id: &str,
            name: Option<String>,
            topic: Option<String>,
        ) -> Result<(), BackendError> {
            self.recorded_space_ops
                .lock()
                .expect("lock recorded_space_ops")
                .push(format!(
                    "update:{space_id}:{}:{}",
                    name.as_deref().unwrap_or("<none>"),
                    topic.as_deref().unwrap_or("<none>")
                ));
            Ok(())
        }

        async fn set_space_avatar(
            &self,
            space_id: &str,
            path: PathBuf,
        ) -> Result<(), BackendError> {
            self.recorded_space_ops
                .lock()
                .expect("lock recorded_space_ops")
                .push(format!("avatar:{space_id}:{}", path.display()));
            Ok(())
        }

        async fn add_room_to_space(
            &self,
            space_id: &str,
            room_id: &str,
        ) -> Result<(), BackendError> {
            self.recorded_space_ops
                .lock()
                .expect("lock recorded_space_ops")
                .push(format!("add_room:{space_id}:{room_id}"));
            Ok(())
        }

        async fn remove_room_from_space(
            &self,
            space_id: &str,
            room_id: &str,
        ) -> Result<(), BackendError> {
            self.recorded_space_ops
                .lock()
                .expect("lock recorded_space_ops")
                .push(format!("remove_room:{space_id}:{room_id}"));
            Ok(())
        }

        async fn leave_space(&self, space_id: &str) -> Result<(), BackendError> {
            self.recorded_space_ops
                .lock()
                .expect("lock recorded_space_ops")
                .push(format!("leave:{space_id}"));
            Ok(())
        }

        async fn fetch_space_hierarchy(
            &self,
            space_id: &str,
        ) -> Result<Vec<crate::domain::SpaceChildPreview>, BackendError> {
            self.recorded_hierarchy_fetches
                .lock()
                .expect("lock recorded_hierarchy_fetches")
                .push(space_id.to_owned());
            Ok(self
                .mock_hierarchy_responses
                .lock()
                .expect("lock mock_hierarchy_responses")
                .get(space_id)
                .cloned()
                .unwrap_or_default())
        }

        async fn fetch_space_settings(
            &self,
            space_id: &str,
        ) -> Result<crate::domain::SpaceSettingsSnapshot, BackendError> {
            if let Some(ref msg) = *self
                .fail_space_settings_op
                .lock()
                .expect("lock fail_space_settings_op")
            {
                return Err(BackendError::Protocol(msg.clone()));
            }
            let map = self
                .mock_space_settings
                .lock()
                .expect("lock mock_space_settings");
            if let Some(snap) = map.get(space_id).cloned() {
                return Ok(snap);
            }
            if self
                .mock_room_settings
                .lock()
                .expect("lock mock_room_settings")
                .contains_key(space_id)
            {
                return Err(BackendError::RoomNotFound(space_id.to_owned()));
            }
            Ok(crate::domain::SpaceSettingsSnapshot {
                space_id: space_id.to_owned(),
                name: "Mock Space".to_owned(),
                topic: String::new(),
                avatar_url: None,
                can_edit_profile: true,
                can_manage_children: true,
                can_edit_power_levels: true,
                local_power_level: 100,
                power_levels: crate::domain::RoomPowerLevelsPolicy::default(),
                join_rule: crate::domain::RoomJoinRuleMode::Invite,
                can_edit_join_rules: true,
                history_visibility: crate::domain::RoomHistoryVisibility::Shared,
                can_edit_history_visibility: true,
                guest_access: false,
                can_edit_guest_access: true,
                server_acl: None,
                can_edit_server_acl: true,
                room_version: Some("11".to_owned()),
                supports_knock: true,
                supports_knock_restricted: true,
                children: Vec::new(),
                busy: false,
                last_error: None,
            })
        }

        async fn update_space_avatar(
            &self,
            space_id: &str,
            data: Vec<u8>,
            mime_type: String,
        ) -> Result<(), BackendError> {
            if let Some(ref msg) = *self
                .fail_space_settings_op
                .lock()
                .expect("lock fail_space_settings_op")
            {
                return Err(BackendError::Protocol(msg.clone()));
            }
            self.recorded_space_ops
                .lock()
                .expect("lock recorded_space_ops")
                .push(format!(
                    "update_avatar:{space_id}:{mime_type}:{}",
                    data.len()
                ));
            if let Some(snap) = self
                .mock_space_settings
                .lock()
                .expect("lock mock_space_settings")
                .get_mut(space_id)
            {
                snap.avatar_url = Some(format!("mxc://localhost:8008/avatar-{}", data.len()));
            }
            Ok(())
        }

        async fn create_space_channel(
            &self,
            req: CreateSpaceChannelRequest,
        ) -> Result<String, BackendError> {
            if let Some(ref msg) = *self
                .fail_space_settings_op
                .lock()
                .expect("lock fail_space_settings_op")
            {
                return Err(BackendError::Protocol(msg.clone()));
            }
            let seq = self.next_space_channel_seq.fetch_add(1, Ordering::SeqCst) + 1;
            let room_id = format!("!chan{seq}:localhost:8008");
            self.recorded_space_ops
                .lock()
                .expect("lock recorded_space_ops")
                .push(format!(
                    "create_channel:{}:{}:{:?}:{}:{}",
                    req.space_id, req.name, req.kind, req.encrypted, req.suggested
                ));
            let mut map = self
                .mock_space_settings
                .lock()
                .expect("lock mock_space_settings");
            let snap = map.entry(req.space_id.clone()).or_insert_with(|| {
                crate::domain::SpaceSettingsSnapshot {
                    space_id: req.space_id.clone(),
                    name: "Mock Space".to_owned(),
                    topic: String::new(),
                    avatar_url: None,
                    can_edit_profile: true,
                    can_manage_children: true,
                    can_edit_power_levels: true,
                    local_power_level: 100,
                    power_levels: crate::domain::RoomPowerLevelsPolicy::default(),
                    join_rule: crate::domain::RoomJoinRuleMode::Invite,
                    can_edit_join_rules: true,
                    history_visibility: crate::domain::RoomHistoryVisibility::Shared,
                    can_edit_history_visibility: true,
                    guest_access: false,
                    can_edit_guest_access: true,
                    server_acl: None,
                    can_edit_server_acl: true,
                    room_version: Some("11".to_owned()),
                    supports_knock: true,
                    supports_knock_restricted: true,
                    children: Vec::new(),
                    busy: false,
                    last_error: None,
                }
            });
            let order_refs: Vec<Option<&str>> =
                snap.children.iter().map(|c| c.order.as_deref()).collect();
            let order = crate::space_order::next_append_order_key(&order_refs);
            snap.children.push(crate::domain::SpaceChildInfo {
                room_id: room_id.clone(),
                name: req.name,
                is_voice: req.kind == crate::domain::SpaceChannelKind::Voice,
                order,
                suggested: req.suggested,
                via: vec!["localhost:8008".to_owned()],
            });
            Ok(room_id)
        }

        async fn add_space_child(
            &self,
            space_id: &str,
            child_room_id: &str,
            suggested: bool,
        ) -> Result<(), BackendError> {
            if let Some(ref msg) = *self
                .fail_space_settings_op
                .lock()
                .expect("lock fail_space_settings_op")
            {
                return Err(BackendError::Protocol(msg.clone()));
            }
            self.recorded_space_ops
                .lock()
                .expect("lock recorded_space_ops")
                .push(format!("add_child:{space_id}:{child_room_id}:{suggested}"));
            let mut map = self
                .mock_space_settings
                .lock()
                .expect("lock mock_space_settings");
            let snap = map.entry(space_id.to_owned()).or_insert_with(|| {
                crate::domain::SpaceSettingsSnapshot {
                    space_id: space_id.to_owned(),
                    name: "Mock Space".to_owned(),
                    topic: String::new(),
                    avatar_url: None,
                    can_edit_profile: true,
                    can_manage_children: true,
                    can_edit_power_levels: true,
                    local_power_level: 100,
                    power_levels: crate::domain::RoomPowerLevelsPolicy::default(),
                    join_rule: crate::domain::RoomJoinRuleMode::Invite,
                    can_edit_join_rules: true,
                    history_visibility: crate::domain::RoomHistoryVisibility::Shared,
                    can_edit_history_visibility: true,
                    guest_access: false,
                    can_edit_guest_access: true,
                    server_acl: None,
                    can_edit_server_acl: true,
                    room_version: Some("11".to_owned()),
                    supports_knock: true,
                    supports_knock_restricted: true,
                    children: Vec::new(),
                    busy: false,
                    last_error: None,
                }
            });
            if let Some(existing) = snap
                .children
                .iter_mut()
                .find(|c| c.room_id == child_room_id)
            {
                existing.suggested = suggested;
            } else {
                let order_refs: Vec<Option<&str>> =
                    snap.children.iter().map(|c| c.order.as_deref()).collect();
                let order = crate::space_order::next_append_order_key(&order_refs);
                snap.children.push(crate::domain::SpaceChildInfo {
                    room_id: child_room_id.to_owned(),
                    name: child_room_id.to_owned(),
                    is_voice: false,
                    order,
                    suggested,
                    via: vec!["localhost:8008".to_owned()],
                });
            }
            Ok(())
        }

        async fn remove_space_child(
            &self,
            space_id: &str,
            child_room_id: &str,
        ) -> Result<(), BackendError> {
            if let Some(ref msg) = *self
                .fail_space_settings_op
                .lock()
                .expect("lock fail_space_settings_op")
            {
                return Err(BackendError::Protocol(msg.clone()));
            }
            self.recorded_space_ops
                .lock()
                .expect("lock recorded_space_ops")
                .push(format!("remove_child:{space_id}:{child_room_id}"));
            if let Some(snap) = self
                .mock_space_settings
                .lock()
                .expect("lock mock_space_settings")
                .get_mut(space_id)
            {
                snap.children.retain(|c| c.room_id != child_room_id);
            }
            Ok(())
        }

        async fn reorder_space_child(
            &self,
            space_id: &str,
            child_room_id: &str,
            new_index: usize,
        ) -> Result<(), BackendError> {
            if let Some(ref msg) = *self
                .fail_space_settings_op
                .lock()
                .expect("lock fail_space_settings_op")
            {
                return Err(BackendError::Protocol(msg.clone()));
            }
            self.recorded_space_ops
                .lock()
                .expect("lock recorded_space_ops")
                .push(format!(
                    "reorder_child:{space_id}:{child_room_id}:{new_index}"
                ));
            let mut map = self
                .mock_space_settings
                .lock()
                .expect("lock mock_space_settings");
            let Some(snap) = map.get_mut(space_id) else {
                return Err(BackendError::RoomNotFound(space_id.to_owned()));
            };
            let entries: Vec<crate::space_order::SpaceOrderEntry<'_>> = snap
                .children
                .iter()
                .map(|c| crate::space_order::SpaceOrderEntry {
                    room_id: c.room_id.as_str(),
                    order: c.order.as_deref(),
                })
                .collect();
            let updates =
                crate::space_order::compute_reorder_updates(&entries, child_room_id, new_index);
            for upd in updates {
                if let Some(child) = snap.children.iter_mut().find(|c| c.room_id == upd.room_id) {
                    child.order = Some(upd.order);
                }
            }
            snap.children.sort_by(|a, b| {
                crate::space_order::compare_space_child_order(
                    a.order.as_deref(),
                    &a.room_id,
                    b.order.as_deref(),
                    &b.room_id,
                )
            });
            Ok(())
        }

        async fn set_space_child_suggested(
            &self,
            space_id: &str,
            child_room_id: &str,
            suggested: bool,
        ) -> Result<(), BackendError> {
            if let Some(ref msg) = *self
                .fail_space_settings_op
                .lock()
                .expect("lock fail_space_settings_op")
            {
                return Err(BackendError::Protocol(msg.clone()));
            }
            self.recorded_space_ops
                .lock()
                .expect("lock recorded_space_ops")
                .push(format!(
                    "set_suggested:{space_id}:{child_room_id}:{suggested}"
                ));
            if let Some(snap) = self
                .mock_space_settings
                .lock()
                .expect("lock mock_space_settings")
                .get_mut(space_id)
            {
                if let Some(child) = snap
                    .children
                    .iter_mut()
                    .find(|c| c.room_id == child_room_id)
                {
                    child.suggested = suggested;
                }
            }
            Ok(())
        }

        async fn create_room(&self, _req: CreateRoomRequest) -> Result<String, BackendError> {
            Ok("!room:localhost:8008".to_owned())
        }

        async fn join_room(&self, room_id_or_alias: &str) -> Result<String, BackendError> {
            if self
                .knock_required_rooms
                .lock()
                .expect("lock knock_required_rooms")
                .contains(room_id_or_alias)
            {
                return Err(BackendError::KnockRequired {
                    target: room_id_or_alias.to_owned(),
                    via: vec!["localhost:8008".to_owned()],
                    message: "Ask to join this room.".to_owned(),
                });
            }
            Ok(room_id_or_alias.to_owned())
        }

        async fn join_space_room(
            &self,
            room_id: &str,
            via: &[String],
        ) -> Result<String, BackendError> {
            self.recorded_joined_space_rooms
                .lock()
                .expect("lock recorded_joined_space_rooms")
                .push((room_id.to_owned(), via.to_vec()));
            if self
                .knock_required_rooms
                .lock()
                .expect("lock knock_required_rooms")
                .contains(room_id)
            {
                return Err(BackendError::KnockRequired {
                    target: room_id.to_owned(),
                    via: via.to_vec(),
                    message: "Ask to join this Space channel.".to_owned(),
                });
            }
            Ok(room_id.to_owned())
        }

        async fn knock_room(
            &self,
            room_id_or_alias: &str,
            via: &[String],
            reason: Option<String>,
        ) -> Result<String, BackendError> {
            self.recorded_knocks
                .lock()
                .expect("lock recorded_knocks")
                .push((room_id_or_alias.to_owned(), via.to_vec(), reason));
            Ok(room_id_or_alias.to_owned())
        }

        async fn leave_room(&self, room_id: &str) -> Result<(), BackendError> {
            self.recorded_left_rooms
                .lock()
                .expect("lock recorded_left_rooms")
                .push(room_id.to_owned());
            Ok(())
        }

        async fn search_users(
            &self,
            query: &str,
            _limit: u32,
        ) -> Result<Vec<crate::domain::UserSearchResult>, BackendError> {
            Ok(vec![crate::domain::UserSearchResult {
                user_id: format!("@{query}:localhost:8008"),
                display_name: Some(query.to_owned()),
                avatar_url: None,
            }])
        }

        async fn start_direct_message(&self, user_id: &str) -> Result<String, BackendError> {
            let local = crate::domain::mxid_localpart(user_id);
            Ok(format!("!dm-{local}:localhost:8008"))
        }

        async fn accept_invite(&self, room_id: &str) -> Result<String, BackendError> {
            Ok(room_id.to_owned())
        }

        async fn decline_invite(&self, _room_id: &str) -> Result<(), BackendError> {
            Ok(())
        }

        async fn fetch_room_members(
            &self,
            room_id: &str,
        ) -> Result<crate::domain::RoomMembersSnapshot, BackendError> {
            Ok(self
                .mock_room_members
                .lock()
                .expect("lock mock_room_members")
                .get(room_id)
                .cloned()
                .unwrap_or_default())
        }

        async fn invite_user_to_room(
            &self,
            room_id: &str,
            user_id: &str,
        ) -> Result<(), BackendError> {
            self.recorded_moderation_ops
                .lock()
                .expect("lock recorded_moderation_ops")
                .push(format!("invite:{room_id}:{user_id}"));
            if self
                .fail_invite_rooms
                .lock()
                .expect("lock fail_invite_rooms")
                .contains(room_id)
            {
                return Err(BackendError::Forbidden("M_FORBIDDEN".to_owned()));
            }
            let mut map = self
                .mock_room_members
                .lock()
                .expect("lock mock_room_members");
            let snap = map.entry(room_id.to_owned()).or_default();
            snap.knocked_members.retain(|k| k.user_id != user_id);
            snap.members.push(crate::domain::RoomMemberItem {
                user_id: user_id.to_owned(),
                display_name: crate::domain::format_display_label(None, user_id),
                avatar_url: None,
                membership: crate::domain::RoomMemberMembership::Invited,
                power_level: 0,
                role: crate::domain::classify_member_role(0),
            });
            crate::domain::sort_room_members(&mut snap.members);
            Ok(())
        }

        async fn kick_user(
            &self,
            room_id: &str,
            user_id: &str,
            reason: Option<String>,
        ) -> Result<(), BackendError> {
            self.recorded_moderation_ops
                .lock()
                .expect("lock recorded_moderation_ops")
                .push(format!(
                    "kick:{room_id}:{user_id}:{}",
                    reason.as_deref().unwrap_or("")
                ));
            let mut map = self
                .mock_room_members
                .lock()
                .expect("lock mock_room_members");
            if let Some(snap) = map.get_mut(room_id) {
                snap.members.retain(|m| m.user_id != user_id);
                snap.knocked_members.retain(|k| k.user_id != user_id);
            }
            Ok(())
        }

        async fn ban_user(
            &self,
            room_id: &str,
            user_id: &str,
            reason: Option<String>,
        ) -> Result<(), BackendError> {
            self.recorded_moderation_ops
                .lock()
                .expect("lock recorded_moderation_ops")
                .push(format!(
                    "ban:{room_id}:{user_id}:{}",
                    reason.as_deref().unwrap_or("")
                ));
            let mut map = self
                .mock_room_members
                .lock()
                .expect("lock mock_room_members");
            if let Some(snap) = map.get_mut(room_id) {
                snap.members.retain(|m| m.user_id != user_id);
                snap.knocked_members.retain(|k| k.user_id != user_id);
            }
            Ok(())
        }

        async fn fetch_room_settings(
            &self,
            room_id: &str,
        ) -> Result<crate::domain::RoomSettingsSnapshot, BackendError> {
            if self
                .fail_room_settings_op
                .lock()
                .expect("lock fail_room_settings_op")
                .as_deref()
                == Some("fetch_room_settings")
            {
                return Err(BackendError::RoomNotFound(room_id.to_owned()));
            }
            Ok(self
                .mock_room_settings
                .lock()
                .expect("lock mock_room_settings")
                .get(room_id)
                .cloned()
                .unwrap_or_else(|| crate::domain::RoomSettingsSnapshot {
                    room_id: room_id.to_owned(),
                    name: "Mock Room".to_owned(),
                    topic: String::new(),
                    avatar_url: None,
                    join_rule: crate::domain::RoomJoinRuleMode::Invite,
                    canonical_alias: None,
                    alt_aliases: Vec::new(),
                    is_encrypted: false,
                    history_visibility: crate::domain::RoomHistoryVisibility::Shared,
                    guest_access: false,
                    server_acl: None,
                    room_version: Some("11".to_owned()),
                    supports_knock: true,
                    supports_knock_restricted: true,
                    permissions: crate::domain::RoomSettingsPermissions::default(),
                    local_power_level: 100,
                    power_levels: crate::domain::RoomPowerLevelsPolicy::default(),
                }))
        }

        async fn update_room_profile(
            &self,
            room_id: &str,
            name: String,
            topic: Option<String>,
        ) -> Result<(), BackendError> {
            if self
                .fail_room_settings_op
                .lock()
                .expect("lock fail_room_settings_op")
                .as_deref()
                == Some("update_room_profile")
            {
                return Err(BackendError::Forbidden("cannot edit profile".to_owned()));
            }
            let mut map = self
                .mock_room_settings
                .lock()
                .expect("lock mock_room_settings");
            let entry = map.entry(room_id.to_owned()).or_insert_with(|| {
                crate::domain::RoomSettingsSnapshot {
                    room_id: room_id.to_owned(),
                    name: String::new(),
                    topic: String::new(),
                    avatar_url: None,
                    join_rule: crate::domain::RoomJoinRuleMode::Invite,
                    canonical_alias: None,
                    alt_aliases: Vec::new(),
                    is_encrypted: false,
                    history_visibility: crate::domain::RoomHistoryVisibility::Shared,
                    guest_access: false,
                    server_acl: None,
                    room_version: Some("11".to_owned()),
                    supports_knock: true,
                    supports_knock_restricted: true,
                    permissions: crate::domain::RoomSettingsPermissions::default(),
                    local_power_level: 100,
                    power_levels: crate::domain::RoomPowerLevelsPolicy::default(),
                }
            });
            entry.name = name;
            entry.topic = topic.unwrap_or_default();
            Ok(())
        }

        async fn set_room_avatar(
            &self,
            room_id: &str,
            file_path: PathBuf,
        ) -> Result<(), BackendError> {
            if self
                .fail_room_settings_op
                .lock()
                .expect("lock fail_room_settings_op")
                .as_deref()
                == Some("set_room_avatar")
            {
                return Err(BackendError::InvalidInput("bad avatar".to_owned()));
            }
            let mut map = self
                .mock_room_settings
                .lock()
                .expect("lock mock_room_settings");
            if let Some(entry) = map.get_mut(room_id) {
                entry.avatar_url = Some(format!("mxc://mock/{}", file_path.display()));
            }
            Ok(())
        }

        async fn update_room_join_rule(
            &self,
            room_id: &str,
            join_rule: crate::domain::RoomJoinRuleMode,
        ) -> Result<(), BackendError> {
            if self
                .fail_room_settings_op
                .lock()
                .expect("lock fail_room_settings_op")
                .as_deref()
                == Some("update_room_join_rule")
            {
                return Err(BackendError::Forbidden(
                    "cannot change join rule".to_owned(),
                ));
            }
            let mut map = self
                .mock_room_settings
                .lock()
                .expect("lock mock_room_settings");
            if let Some(entry) = map.get_mut(room_id) {
                entry.join_rule = join_rule;
            }
            Ok(())
        }

        async fn update_room_history_visibility(
            &self,
            room_id: &str,
            history_visibility: crate::domain::RoomHistoryVisibility,
        ) -> Result<(), BackendError> {
            if let Some(entry) = self
                .mock_room_settings
                .lock()
                .expect("lock mock_room_settings")
                .get_mut(room_id)
            {
                entry.history_visibility = history_visibility;
            }
            Ok(())
        }

        async fn update_room_guest_access(
            &self,
            room_id: &str,
            guest_access: bool,
        ) -> Result<(), BackendError> {
            if let Some(entry) = self
                .mock_room_settings
                .lock()
                .expect("lock mock_room_settings")
                .get_mut(room_id)
            {
                entry.guest_access = guest_access;
            }
            Ok(())
        }

        async fn update_room_server_acl(
            &self,
            room_id: &str,
            acl: crate::domain::RoomServerAcl,
        ) -> Result<(), BackendError> {
            if let Some(entry) = self
                .mock_room_settings
                .lock()
                .expect("lock mock_room_settings")
                .get_mut(room_id)
            {
                entry.server_acl = Some(acl);
            }
            Ok(())
        }

        async fn manage_room_alias(
            &self,
            room_id: &str,
            action: crate::domain::RoomAliasAction,
        ) -> Result<(), BackendError> {
            if self
                .fail_room_settings_op
                .lock()
                .expect("lock fail_room_settings_op")
                .as_deref()
                == Some("manage_room_alias")
            {
                return Err(BackendError::Forbidden("cannot manage alias".to_owned()));
            }
            let mut map = self
                .mock_room_settings
                .lock()
                .expect("lock mock_room_settings");
            if let Some(entry) = map.get_mut(room_id) {
                match action {
                    crate::domain::RoomAliasAction::Add { alias } => {
                        if entry.canonical_alias.as_deref() != Some(alias.as_str())
                            && !entry.alt_aliases.contains(&alias)
                        {
                            entry.alt_aliases.push(alias);
                        }
                    }
                    crate::domain::RoomAliasAction::Remove { alias } => {
                        if entry.canonical_alias.as_deref() == Some(alias.as_str()) {
                            entry.canonical_alias = None;
                        }
                        entry.alt_aliases.retain(|a| a != &alias);
                    }
                    crate::domain::RoomAliasAction::SetCanonical { alias } => {
                        if let Some(prev) = entry.canonical_alias.take() {
                            if Some(prev.as_str()) != alias.as_deref()
                                && !entry.alt_aliases.contains(&prev)
                            {
                                entry.alt_aliases.push(prev);
                            }
                        }
                        if let Some(ref next) = alias {
                            entry.alt_aliases.retain(|a| a != next);
                        }
                        entry.canonical_alias = alias;
                    }
                }
            }
            Ok(())
        }

        async fn enable_room_encryption(&self, room_id: &str) -> Result<(), BackendError> {
            if self
                .fail_room_settings_op
                .lock()
                .expect("lock fail_room_settings_op")
                .as_deref()
                == Some("enable_room_encryption")
            {
                return Err(BackendError::Forbidden("cannot enable e2ee".to_owned()));
            }
            let mut map = self
                .mock_room_settings
                .lock()
                .expect("lock mock_room_settings");
            if let Some(entry) = map.get_mut(room_id) {
                entry.is_encrypted = true;
            }
            Ok(())
        }

        async fn paginate_back(
            &self,
            _room_id: &str,
            _limit: u16,
        ) -> Result<PaginatedBatch, BackendError> {
            Ok(PaginatedBatch {
                items: Vec::new(),
                has_more_back: false,
            })
        }

        async fn send_message(&self, req: SendMessageRequest) -> Result<String, BackendError> {
            Ok(format!("$srv_{}", req.client_txn_id))
        }

        async fn edit_message(&self, req: EditMessageRequest) -> Result<String, BackendError> {
            Ok(format!("$edit_{}", req.target_event_id))
        }

        async fn redact_message(
            &self,
            _room_id: &str,
            _target_event_id: &str,
            _reason: Option<String>,
        ) -> Result<(), BackendError> {
            Ok(())
        }

        async fn toggle_reaction(
            &self,
            _room_id: &str,
            _target_event_id: &str,
            _key: &str,
        ) -> Result<(), BackendError> {
            Ok(())
        }

        async fn send_attachment(
            &self,
            _req: SendAttachmentRequest,
        ) -> Result<String, BackendError> {
            Ok("$srv_att".to_owned())
        }

        async fn send_voice_note(&self, req: SendVoiceNoteRequest) -> Result<String, BackendError> {
            self.recorded_voice_notes
                .lock()
                .expect("lock voice notes")
                .push(req);
            Ok("$srv_voice".to_owned())
        }

        async fn download_attachment(
            &self,
            room_id: &str,
            event_id: &str,
        ) -> Result<DownloadedAttachment, BackendError> {
            self.private_fetch_calls.fetch_add(1, Ordering::SeqCst);
            let (filename, mime_type, data): (&str, &str, Arc<[u8]>) = if event_id.contains("huge")
            {
                (
                    "huge.png",
                    "image/png",
                    Arc::from(vec![0u8; MAX_PRIVATE_IMAGE_PREVIEW_BYTES + 1]),
                )
            } else if event_id.contains("img") {
                ("pic.png", "image/png", Arc::from(*b"\x89PNG\r\n\x1a\n"))
            } else {
                (
                    "hello.txt",
                    "text/plain",
                    Arc::from(*b"decrypted-mock-payload"),
                )
            };
            Ok(DownloadedAttachment {
                room_id: room_id.to_owned(),
                event_id: event_id.to_owned(),
                filename: filename.to_owned(),
                mime_type: mime_type.to_owned(),
                data,
            })
        }

        async fn recover_encryption(
            &self,
            _recovery_key: crate::domain::SecretString,
            _fix_backup: bool,
        ) -> Result<(), BackendError> {
            Ok(())
        }

        async fn enable_recovery(
            &self,
            _passphrase: Option<crate::domain::SecretString>,
        ) -> Result<crate::domain::SecretString, BackendError> {
            Ok(crate::domain::SecretString::new("EsTc-mock-recovery-key"))
        }

        async fn fetch_encryption_recovery_state(
            &self,
        ) -> Result<crate::domain::RecoveryStatusSnapshot, BackendError> {
            self.recorded_e2ee_ops
                .lock()
                .expect("lock")
                .push("fetch_encryption_recovery_state".to_owned());
            Ok(crate::domain::RecoveryStatusSnapshot {
                state: crate::domain::RecoveryStateKind::Incomplete,
                is_cross_signing_ready: true,
                is_backup_enabled: false,
                is_current_device_verified: false,
                busy: false,
                last_error: None,
                generated_recovery_key: None,
            })
        }

        async fn recover_with_key(
            &self,
            _recovery_key: crate::domain::RedactedSecret,
        ) -> Result<crate::domain::RecoveryStatusSnapshot, BackendError> {
            self.recorded_e2ee_ops
                .lock()
                .expect("lock")
                .push("recover_with_key".to_owned());
            Ok(crate::domain::RecoveryStatusSnapshot {
                state: crate::domain::RecoveryStateKind::Enabled,
                is_cross_signing_ready: true,
                is_backup_enabled: true,
                is_current_device_verified: true,
                busy: false,
                last_error: None,
                generated_recovery_key: None,
            })
        }

        async fn reset_recovery_key(
            &self,
        ) -> Result<crate::domain::RecoveryStatusSnapshot, BackendError> {
            self.recorded_e2ee_ops
                .lock()
                .expect("lock")
                .push("reset_recovery_key".to_owned());
            Ok(crate::domain::RecoveryStatusSnapshot {
                state: crate::domain::RecoveryStateKind::Enabled,
                is_cross_signing_ready: true,
                is_backup_enabled: true,
                is_current_device_verified: true,
                busy: false,
                last_error: None,
                generated_recovery_key: Some(crate::domain::RedactedSecret::new(
                    "EsTc-mock-reset-key",
                )),
            })
        }

        async fn bootstrap_cross_signing(
            &self,
            _password: Option<crate::domain::SecretString>,
        ) -> Result<(), BackendError> {
            Ok(())
        }

        async fn request_user_verification(&self, user_id: &str) -> Result<String, BackendError> {
            self.recorded_e2ee_ops
                .lock()
                .expect("lock")
                .push(format!("request_user_verification:{user_id}"));
            Ok("flow-mock".to_owned())
        }

        async fn request_device_verification(
            &self,
            user_id: &str,
            device_id: &str,
        ) -> Result<String, BackendError> {
            self.recorded_e2ee_ops
                .lock()
                .expect("lock")
                .push(format!("request_device_verification:{user_id}:{device_id}"));
            Ok("flow-mock".to_owned())
        }

        async fn accept_verification(&self, flow_id: &str) -> Result<(), BackendError> {
            self.recorded_e2ee_ops
                .lock()
                .expect("lock")
                .push(format!("accept_verification:{flow_id}"));
            Ok(())
        }

        async fn confirm_sas(&self, flow_id: &str) -> Result<(), BackendError> {
            self.recorded_e2ee_ops
                .lock()
                .expect("lock")
                .push(format!("confirm_sas:{flow_id}"));
            Ok(())
        }

        async fn mismatch_sas(&self, _flow_id: &str) -> Result<(), BackendError> {
            Ok(())
        }

        async fn cancel_verification(&self, flow_id: &str) -> Result<(), BackendError> {
            self.recorded_e2ee_ops
                .lock()
                .expect("lock")
                .push(format!("cancel_verification:{flow_id}"));
            Ok(())
        }

        async fn download_public_media(
            &self,
            mxc_uri: &str,
        ) -> Result<(String, Vec<u8>), BackendError> {
            self.public_fetch_calls.fetch_add(1, Ordering::SeqCst);
            Ok((
                "image/png".to_owned(),
                format!("public-bytes:{mxc_uri}").into_bytes(),
            ))
        }

        async fn upload_public_media(
            &self,
            _mime_type: &str,
            bytes: Vec<u8>,
        ) -> Result<String, BackendError> {
            match bytes.as_slice() {
                b"slow" => {
                    tokio::time::sleep(Duration::from_millis(75)).await;
                    Ok("mxc://localhost/slow".to_owned())
                }
                b"fast" => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    Ok("mxc://localhost/fast".to_owned())
                }
                _ => Ok("mxc://localhost/uploaded1".to_owned()),
            }
        }

        async fn put_room_image_pack(
            &self,
            _target_id: &str,
            _state_key: &str,
            pack: Option<ImagePack>,
        ) -> Result<(), BackendError> {
            if self.fail_pack_puts.load(Ordering::SeqCst) {
                return Err(BackendError::Protocol("M_FORBIDDEN".to_owned()));
            }
            self.recorded_image_packs
                .lock()
                .expect("lock recorded_image_packs")
                .push(pack);
            Ok(())
        }

        async fn send_sticker(&self, req: SendStickerRequest) -> Result<String, BackendError> {
            Ok(format!("$stk_{}", req.client_txn_id))
        }

        async fn put_room_soundboard(
            &self,
            _target_id: &str,
            _state_key: &str,
            pack: Option<SoundboardPack>,
        ) -> Result<(), BackendError> {
            if self.fail_pack_puts.load(Ordering::SeqCst) {
                return Err(BackendError::Protocol("M_FORBIDDEN".to_owned()));
            }
            self.recorded_soundboards
                .lock()
                .expect("lock recorded_soundboards")
                .push(pack);
            Ok(())
        }

        async fn set_typing(&self, room_id: &str, typing: bool) -> Result<(), BackendError> {
            self.recorded_typing
                .lock()
                .expect("lock recorded_typing")
                .push((room_id.to_owned(), typing));
            Ok(())
        }

        async fn mark_room_as_read(
            &self,
            room_id: &str,
            event_id: Option<&str>,
        ) -> Result<Option<String>, BackendError> {
            let resolved = event_id
                .map(str::to_owned)
                .or_else(|| Some("$latest".to_owned()));
            self.recorded_read_marks
                .lock()
                .expect("lock recorded_read_marks")
                .push((room_id.to_owned(), resolved.clone()));
            Ok(resolved)
        }

        async fn search_room_messages(
            &self,
            room_id: &str,
            query: &str,
        ) -> Result<(Vec<crate::domain::RoomSearchResult>, bool), BackendError> {
            Ok(self
                .mock_search_results
                .lock()
                .expect("lock mock_search_results")
                .get(&(room_id.to_owned(), query.to_owned()))
                .cloned()
                .unwrap_or_else(|| (Vec::new(), false)))
        }

        async fn fetch_pinned_messages(
            &self,
            room_id: &str,
        ) -> Result<crate::domain::RoomPinnedSnapshot, BackendError> {
            let ids = self
                .mock_pinned
                .lock()
                .expect("lock mock_pinned")
                .get(room_id)
                .cloned()
                .unwrap_or_default();
            let items = ids
                .iter()
                .enumerate()
                .map(|(idx, eid)| crate::domain::PinnedMessageItem {
                    event_id: eid.clone(),
                    sender_id: "@bob:hs".to_owned(),
                    sender_display_name: "Bob".to_owned(),
                    body: format!("Pinned {eid}"),
                    timestamp_ms: (idx as i64 + 1) * 100,
                    is_loaded: true,
                })
                .collect();
            Ok(crate::domain::RoomPinnedSnapshot {
                pinned_event_ids: ids,
                items,
                can_pin: true,
            })
        }

        async fn pin_message(&self, room_id: &str, event_id: &str) -> Result<(), BackendError> {
            let mut guard = self.mock_pinned.lock().expect("lock mock_pinned");
            let list = guard.entry(room_id.to_owned()).or_default();
            if !list.iter().any(|id| id == event_id) {
                list.push(event_id.to_owned());
            }
            Ok(())
        }

        async fn unpin_message(&self, room_id: &str, event_id: &str) -> Result<(), BackendError> {
            let mut guard = self.mock_pinned.lock().expect("lock mock_pinned");
            if let Some(list) = guard.get_mut(room_id) {
                list.retain(|id| id != event_id);
            }
            Ok(())
        }

        async fn fetch_room_notification_mode(
            &self,
            room_id: &str,
        ) -> Result<crate::domain::RoomNotificationMode, BackendError> {
            Ok(self
                .mock_notification_modes
                .lock()
                .expect("lock mock_notification_modes")
                .get(room_id)
                .copied()
                .unwrap_or(crate::domain::RoomNotificationMode::All))
        }

        async fn set_room_notification_mode(
            &self,
            room_id: &str,
            mode: crate::domain::RoomNotificationMode,
        ) -> Result<(), BackendError> {
            self.mock_notification_modes
                .lock()
                .expect("lock mock_notification_modes")
                .insert(room_id.to_owned(), mode);
            Ok(())
        }

        async fn fetch_account_profile(
            &self,
        ) -> Result<crate::domain::AccountProfileSnapshot, BackendError> {
            Ok(self
                .mock_profile
                .lock()
                .expect("lock mock_profile")
                .clone()
                .unwrap_or_else(|| crate::domain::AccountProfileSnapshot {
                    user_id: "@alice:hs".to_owned(),
                    display_name: "alice".to_owned(),
                    avatar_url: None,
                }))
        }

        async fn update_own_display_name(&self, display_name: &str) -> Result<(), BackendError> {
            let mut guard = self.mock_profile.lock().expect("lock mock_profile");
            let entry = guard.get_or_insert_with(|| crate::domain::AccountProfileSnapshot {
                user_id: "@alice:hs".to_owned(),
                display_name: "alice".to_owned(),
                avatar_url: None,
            });
            entry.display_name = display_name.to_owned();
            Ok(())
        }

        async fn update_own_avatar(&self, _file_path: PathBuf) -> Result<(), BackendError> {
            let mut guard = self.mock_profile.lock().expect("lock mock_profile");
            let entry = guard.get_or_insert_with(|| crate::domain::AccountProfileSnapshot {
                user_id: "@alice:hs".to_owned(),
                display_name: "alice".to_owned(),
                avatar_url: None,
            });
            entry.avatar_url = Some("mxc://hs/new-avatar".to_owned());
            Ok(())
        }

        async fn fetch_account_devices(
            &self,
        ) -> Result<Vec<crate::domain::AccountDeviceItem>, BackendError> {
            Ok(self.mock_devices.lock().expect("lock mock_devices").clone())
        }

        async fn delete_account_device(
            &self,
            device_id: &str,
            _password: Option<crate::domain::SecretString>,
        ) -> Result<(), BackendError> {
            self.mock_devices
                .lock()
                .expect("lock mock_devices")
                .retain(|d| d.device_id != device_id);
            Ok(())
        }

        async fn fetch_ignored_users(&self) -> Result<Vec<String>, BackendError> {
            Ok(self
                .mock_ignored_users
                .lock()
                .expect("lock mock_ignored_users")
                .clone())
        }

        async fn ignore_user(&self, user_id: &str) -> Result<(), BackendError> {
            let mut guard = self
                .mock_ignored_users
                .lock()
                .expect("lock mock_ignored_users");
            if !guard.iter().any(|u| u == user_id) {
                guard.push(user_id.to_owned());
            }
            Ok(())
        }

        async fn unignore_user(&self, user_id: &str) -> Result<(), BackendError> {
            self.mock_ignored_users
                .lock()
                .expect("lock mock_ignored_users")
                .retain(|u| u != user_id);
            Ok(())
        }

        async fn retry_message_decryption(
            &self,
            room_id: &str,
            event_id: &str,
        ) -> Result<bool, BackendError> {
            let found = self
                .mock_retry_decrypted
                .lock()
                .expect("lock mock_retry_decrypted")
                .get(&(room_id.to_owned(), event_id.to_owned()))
                .cloned();
            if let Some(item) = found {
                let tx = self.evt_tx.lock().expect("lock evt_tx").clone();
                if let Some(tx) = tx {
                    let _ = tx
                        .send_async(BackendEvent::TimelineDiff {
                            room_id: room_id.to_owned(),
                            items: vec![item],
                            prepend_history: false,
                            has_more_back: None,
                        })
                        .await;
                }
                Ok(true)
            } else {
                Ok(false)
            }
        }
    }

    #[tokio::test]
    async fn actor_drives_mock_backend_over_bounded_flume_channels() {
        let initial = AppState::empty_logged_out();
        let (ui_bridge, worker_endpoints) = create_bridge();
        let backend = Arc::new(MockMatrixBackend::default());

        let actor_handle = tokio::spawn(run_core_actor(
            initial,
            Arc::clone(&backend),
            worker_endpoints,
        ));

        // 1. UI Layout transition
        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::SetLayout(LayoutMode::LayoutB))
            .await
            .expect("send SetLayout");
        let CoreEvent::StateChanged(snap1) = ui_bridge.evt_rx.recv_async().await.expect("snap1")
        else {
            panic!("expected StateChanged");
        };
        assert_eq!(snap1.layout, LayoutMode::LayoutB);

        // 2. Login via MockMatrixBackend -> Authenticating -> Syncing + LoggedIn
        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::Login {
                homeserver_url: "http://localhost:8008".to_owned(),
                username: "alice".to_owned(),
                password: crate::domain::SecretString::new("pw"),
                store_dir: PathBuf::from("/tmp/mock_alice"),
                store_passphrase: crate::domain::SecretString::new("pass"),
            })
            .await
            .expect("send Login");

        let mut saw_logged_in = false;
        for _ in 0..4 {
            if let Ok(CoreEvent::StateChanged(snap)) = ui_bridge.evt_rx.recv_async().await {
                if snap.auth.user_id() == Some("@alice:localhost:8008")
                    && snap.e2ee == E2eeBannerState::Unverified
                {
                    saw_logged_in = true;
                    break;
                }
            }
        }
        assert!(saw_logged_in, "expected LoggedIn state snapshot");

        // 3. Attachment download streams out-of-band CoreEvent::AttachmentDownloaded
        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::DownloadAttachment {
                room_id: "!r:localhost".to_owned(),
                event_id: "$e1".to_owned(),
            })
            .await
            .expect("send DownloadAttachment");

        let dl_evt = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                match ui_bridge
                    .evt_rx
                    .recv_async()
                    .await
                    .expect("receive AttachmentDownloaded")
                {
                    CoreEvent::StateChanged(_) => continue,
                    other => break other,
                }
            }
        })
        .await
        .expect("timed out waiting for AttachmentDownloaded");
        assert!(matches!(
            dl_evt,
            CoreEvent::AttachmentDownloaded { ref data, .. } if data.as_ref() == b"decrypted-mock-payload"
        ));

        // 4. Clean Shutdown calls shutdown() and never revokes session via logout()
        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits cleanly");
        assert_eq!(backend.shutdown_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.logout_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn restore_session_failure_transitions_to_auth_failed_and_offline() {
        let initial = AppState::empty_logged_out();
        let (ui_bridge, worker_endpoints) = create_bridge();
        let backend = Arc::new(MockMatrixBackend::default());

        let actor_handle = tokio::spawn(run_core_actor(
            initial,
            Arc::clone(&backend),
            worker_endpoints,
        ));

        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::RestoreSession {
                store_dir: PathBuf::from("/tmp/missing"),
                store_passphrase: crate::domain::SecretString::new("pass"),
            })
            .await
            .expect("send RestoreSession");

        let CoreEvent::StateChanged(snap1) = ui_bridge.evt_rx.recv_async().await.expect("snap1")
        else {
            panic!("expected Authenticating StateChanged");
        };
        assert!(matches!(snap1.auth, AuthState::Authenticating { .. }));
        assert_eq!(snap1.sync, SyncLifecycle::Connecting);

        let mut saw_failed = false;
        for _ in 0..4 {
            if let Ok(CoreEvent::StateChanged(snap)) = ui_bridge.evt_rx.recv_async().await {
                if matches!(snap.auth, AuthState::Failed { .. })
                    && snap.sync == SyncLifecycle::Offline
                    && snap.last_error.is_some()
                {
                    saw_failed = true;
                    break;
                }
            }
        }
        assert!(saw_failed, "expected AuthFailed state after restore error");

        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits cleanly");
    }

    #[tokio::test]
    async fn actor_coalesces_public_media_fetches_and_wipes_private_cache_on_logout_and_shutdown() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let media_cache = SplitMediaCache::open(
            dir.path().join("public"),
            dir.path().join("private"),
            Some(dir.path().join("prefs.json")),
            Arc::new(crate::cache::UnavailableMediaKeyProvider),
        );
        media_cache.put_private("!r:hs", "$e1", "pic.png", "image/png", b"secret-ram");
        assert!(media_cache.stats().private_ram_bytes_used > 0);

        let initial = AppState::empty_logged_out();
        let (ui_bridge, worker_endpoints) = create_bridge();
        let backend = Arc::new(MockMatrixBackend::default());
        let actor_handle = tokio::spawn(run_core_actor_with_cache(
            initial,
            Arc::clone(&backend),
            Arc::clone(&media_cache),
            worker_endpoints,
        ));

        // Dispatch two identical public media fetches; backend should be hit once and cached to disk.
        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::FetchPublicMedia {
                mxc_uri: "mxc://hs/emote1".to_owned(),
            })
            .await
            .expect("send 1");
        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::FetchPublicMedia {
                mxc_uri: "mxc://hs/emote1".to_owned(),
            })
            .await
            .expect("send 2");

        let mut loaded_count = 0usize;
        for _ in 0..8 {
            if let Ok(CoreEvent::PublicMediaLoaded { mxc_uri, data, .. }) =
                ui_bridge.evt_rx.recv_async().await
            {
                assert_eq!(mxc_uri, "mxc://hs/emote1");
                assert_eq!(data.as_ref(), b"public-bytes:mxc://hs/emote1");
                loaded_count += 1;
                if loaded_count == 2 {
                    break;
                }
            }
        }
        assert_eq!(loaded_count, 2);
        assert_eq!(backend.public_fetch_calls.load(Ordering::SeqCst), 1);

        // Logout wipes private RAM cache.
        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::Logout)
            .await
            .expect("send Logout");
        for _ in 0..6 {
            if let Ok(CoreEvent::StateChanged(snap)) = ui_bridge.evt_rx.recv_async().await {
                if snap.cache_stats.private_ram_bytes_used == 0 {
                    break;
                }
            }
        }
        assert_eq!(media_cache.stats().private_ram_bytes_used, 0);

        // Re-populate private RAM and verify Shutdown also wipes RAM.
        media_cache.put_private("!r:hs", "$e2", "pic2.png", "image/png", b"secret-ram-2");
        assert!(media_cache.stats().private_ram_bytes_used > 0);

        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits");
        assert_eq!(media_cache.stats().private_ram_bytes_used, 0);
    }

    #[tokio::test]
    async fn wipe_private_ram_cache_clears_ram_on_close_to_tray_command() {
        let dir = tempfile::tempdir().expect("tempdir");
        let media_cache = SplitMediaCache::open(
            dir.path().join("public"),
            dir.path().join("private"),
            Some(dir.path().join("prefs.json")),
            Arc::new(crate::cache::UnavailableMediaKeyProvider),
        );
        media_cache.put_private(
            "!r:hs",
            "$e1",
            "tray.bin",
            "application/octet-stream",
            b"secret-ram",
        );
        assert!(media_cache.stats().private_ram_bytes_used > 0);

        let initial = AppState::empty_logged_out();
        let (ui_bridge, worker_endpoints) = create_bridge();
        let backend = Arc::new(MockMatrixBackend::default());
        let actor_handle = tokio::spawn(run_core_actor_with_cache(
            initial,
            Arc::clone(&backend),
            Arc::clone(&media_cache),
            worker_endpoints,
        ));

        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::WipePrivateRamCache)
            .await
            .expect("send WipePrivateRamCache");

        for _ in 0..6 {
            if let Ok(CoreEvent::StateChanged(snap)) = ui_bridge.evt_rx.recv_async().await {
                if snap.cache_stats.private_ram_bytes_used == 0 {
                    break;
                }
            }
        }
        assert_eq!(media_cache.stats().private_ram_bytes_used, 0);

        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits");
    }

    #[tokio::test]
    async fn trim_for_tray_wipes_private_ram_cache_and_preserves_attachment_redownload() {
        let dir = tempfile::tempdir().expect("tempdir");
        let media_cache = SplitMediaCache::open(
            dir.path().join("public"),
            dir.path().join("private"),
            Some(dir.path().join("prefs.json")),
            Arc::new(crate::cache::UnavailableMediaKeyProvider),
        );
        media_cache.put_private(
            "!r:hs",
            "$e1",
            "tray.bin",
            "application/octet-stream",
            b"secret-ram",
        );
        assert!(media_cache.stats().private_ram_bytes_used > 0);

        let initial = AppState::empty_logged_out();
        let (ui_bridge, worker_endpoints) = create_bridge();
        let backend = Arc::new(MockMatrixBackend::default());
        let actor_handle = tokio::spawn(run_core_actor_with_cache(
            initial,
            Arc::clone(&backend),
            Arc::clone(&media_cache),
            worker_endpoints,
        ));

        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::TrimForTray)
            .await
            .expect("send TrimForTray");

        for _ in 0..6 {
            if let Ok(CoreEvent::StateChanged(snap)) = ui_bridge.evt_rx.recv_async().await {
                if snap.cache_stats.private_ram_bytes_used == 0 {
                    break;
                }
            }
        }
        assert_eq!(media_cache.stats().private_ram_bytes_used, 0);

        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::DownloadAttachment {
                room_id: "!r:hs".to_owned(),
                event_id: "$e1".to_owned(),
            })
            .await
            .expect("send DownloadAttachment after TrimForTray");

        let dl_evt = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                match ui_bridge
                    .evt_rx
                    .recv_async()
                    .await
                    .expect("receive AttachmentDownloaded")
                {
                    CoreEvent::StateChanged(_) => continue,
                    other => break other,
                }
            }
        })
        .await
        .expect("timed out waiting for AttachmentDownloaded");
        assert!(matches!(
            dl_evt,
            CoreEvent::AttachmentDownloaded { ref data, .. } if data.as_ref() == b"decrypted-mock-payload"
        ));
        assert_eq!(backend.private_fetch_calls.load(Ordering::SeqCst), 1);

        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits");
    }

    #[tokio::test]
    async fn private_image_preview_respects_cache_and_16mib_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let media_cache = SplitMediaCache::open(
            dir.path().join("public"),
            dir.path().join("private"),
            Some(dir.path().join("prefs.json")),
            Arc::new(crate::cache::UnavailableMediaKeyProvider),
        );

        let initial = AppState::empty_logged_out();
        let (ui_bridge, worker_endpoints) = create_bridge();
        let backend = Arc::new(MockMatrixBackend::default());
        let actor_handle = tokio::spawn(run_core_actor_with_cache(
            initial,
            Arc::clone(&backend),
            Arc::clone(&media_cache),
            worker_endpoints,
        ));

        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::FetchPrivateImagePreview {
                room_id: "!r:hs".to_owned(),
                event_id: "$img_ok".to_owned(),
            })
            .await
            .expect("send preview ok");

        let mut loaded_ok = false;
        for _ in 0..8 {
            if let Ok(CoreEvent::PrivateImagePreviewLoaded {
                event_id,
                mime_type,
                ..
            }) = ui_bridge.evt_rx.recv_async().await
            {
                assert_eq!(event_id, "$img_ok");
                assert_eq!(mime_type, "image/png");
                loaded_ok = true;
                break;
            }
        }
        assert!(loaded_ok);
        assert!(media_cache.get_private("!r:hs", "$img_ok").is_some());

        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::FetchPrivateImagePreview {
                room_id: "!r:hs".to_owned(),
                event_id: "$huge_img".to_owned(),
            })
            .await
            .expect("send preview huge");

        let mut failed_huge = false;
        for _ in 0..8 {
            if let Ok(CoreEvent::PrivateImagePreviewFailed {
                event_id, reason, ..
            }) = ui_bridge.evt_rx.recv_async().await
            {
                assert_eq!(event_id, "$huge_img");
                assert!(reason.contains("16 MiB"));
                failed_huge = true;
                break;
            }
        }
        assert!(failed_huge);

        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits");
    }

    #[tokio::test]
    async fn lightbox_fetch_reuses_private_and_public_caches_and_enforces_16mib_cap() {
        use crate::protocol::LightboxMediaSource;

        let dir = tempfile::tempdir().expect("tempdir");
        let media_cache = SplitMediaCache::open(
            dir.path().join("public"),
            dir.path().join("private"),
            Some(dir.path().join("prefs.json")),
            Arc::new(crate::cache::UnavailableMediaKeyProvider),
        );

        let initial = AppState::empty_logged_out();
        let (ui_bridge, worker_endpoints) = create_bridge();
        let backend = Arc::new(MockMatrixBackend::default());
        let actor_handle = tokio::spawn(run_core_actor_with_cache(
            initial,
            Arc::clone(&backend),
            Arc::clone(&media_cache),
            worker_endpoints,
        ));

        // 1. Private preview populates cache (1 network download).
        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::FetchPrivateImagePreview {
                room_id: "!r:hs".to_owned(),
                event_id: "$img_cached".to_owned(),
            })
            .await
            .expect("send preview");
        let mut preview_ok = false;
        for _ in 0..8 {
            if let Ok(CoreEvent::PrivateImagePreviewLoaded { event_id, .. }) =
                ui_bridge.evt_rx.recv_async().await
            {
                assert_eq!(event_id, "$img_cached");
                preview_ok = true;
                break;
            }
        }
        assert!(preview_ok);
        assert_eq!(backend.private_fetch_calls.load(Ordering::SeqCst), 1);

        // 2. Lightbox fetch for the same private attachment hits cache (0 extra downloads).
        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::FetchLightboxImage {
                request_id: 7,
                source: LightboxMediaSource::PrivateAttachment {
                    room_id: "!r:hs".to_owned(),
                    event_id: "$img_cached".to_owned(),
                },
            })
            .await
            .expect("send lightbox private");
        let mut lb_priv_ok = false;
        for _ in 0..8 {
            if let Ok(CoreEvent::LightboxImageLoaded {
                request_id,
                mime_type,
                ..
            }) = ui_bridge.evt_rx.recv_async().await
            {
                assert_eq!(request_id, 7);
                assert_eq!(mime_type, "image/png");
                lb_priv_ok = true;
                break;
            }
        }
        assert!(lb_priv_ok);
        assert_eq!(backend.private_fetch_calls.load(Ordering::SeqCst), 1);

        // 3. Public media lightbox fetch downloads once, then hits disk LRU cache on second call.
        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::FetchLightboxImage {
                request_id: 8,
                source: LightboxMediaSource::PublicMedia {
                    mxc_uri: "mxc://hs/stk1".to_owned(),
                },
            })
            .await
            .expect("send lightbox public 1");
        let mut pub1_ok = false;
        for _ in 0..8 {
            if let Ok(CoreEvent::LightboxImageLoaded { request_id, .. }) =
                ui_bridge.evt_rx.recv_async().await
            {
                assert_eq!(request_id, 8);
                pub1_ok = true;
                break;
            }
        }
        assert!(pub1_ok);
        assert_eq!(backend.public_fetch_calls.load(Ordering::SeqCst), 1);

        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::FetchLightboxImage {
                request_id: 9,
                source: LightboxMediaSource::PublicMedia {
                    mxc_uri: "mxc://hs/stk1".to_owned(),
                },
            })
            .await
            .expect("send lightbox public 2");
        let mut pub2_ok = false;
        for _ in 0..8 {
            if let Ok(CoreEvent::LightboxImageLoaded { request_id, .. }) =
                ui_bridge.evt_rx.recv_async().await
            {
                assert_eq!(request_id, 9);
                pub2_ok = true;
                break;
            }
        }
        assert!(pub2_ok);
        assert_eq!(backend.public_fetch_calls.load(Ordering::SeqCst), 1);

        // 4. Oversized (> 16 MiB) private attachment fails cleanly for lightbox.
        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::FetchLightboxImage {
                request_id: 10,
                source: LightboxMediaSource::PrivateAttachment {
                    room_id: "!r:hs".to_owned(),
                    event_id: "$huge_lb".to_owned(),
                },
            })
            .await
            .expect("send lightbox huge");
        let mut huge_failed = false;
        for _ in 0..8 {
            if let Ok(CoreEvent::LightboxImageFailed { request_id, reason }) =
                ui_bridge.evt_rx.recv_async().await
            {
                assert_eq!(request_id, 10);
                assert!(reason.contains("16 MiB"));
                huge_failed = true;
                break;
            }
        }
        assert!(huge_failed);

        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits");
    }

    async fn wait_for_actor_state(
        evt_rx: &flume::Receiver<CoreEvent>,
        pred: impl Fn(&AppState) -> bool,
    ) -> AppState {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            let evt = tokio::time::timeout(rem, evt_rx.recv_async())
                .await
                .expect("timed out waiting for CoreEvent")
                .expect("evt stream closed");
            if let CoreEvent::StateChanged(snap) = evt {
                if pred(&snap) {
                    return (*snap).clone();
                }
            }
        }
    }

    #[tokio::test]
    async fn concurrent_pack_uploads_merge_out_of_order_and_preserve_remote_updates() {
        let initial = AppState::empty_logged_out();
        let (ui_bridge, worker_endpoints) = create_bridge();
        let backend = Arc::new(MockMatrixBackend::default());
        let actor_handle = tokio::spawn(run_core_actor(
            initial,
            Arc::clone(&backend),
            worker_endpoints,
        ));

        let target_id = "!space:hs".to_owned();
        let state_key = "custom".to_owned();

        // Log in so MockMatrixBackend captures `backend_evt_tx` for simulated remote sync updates.
        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::Login {
                homeserver_url: "http://localhost:8008".to_owned(),
                username: "packtester".to_owned(),
                password: crate::domain::SecretString::new("pw"),
                store_dir: PathBuf::from("/tmp/ratrix-mock-pack"),
                store_passphrase: crate::domain::SecretString::new("pw"),
            })
            .await
            .expect("send Login");
        let _ = wait_for_actor_state(&ui_bridge.evt_rx, |s| {
            matches!(s.auth, AuthState::LoggedIn(_)) && s.sync == SyncLifecycle::Syncing
        })
        .await;

        // Dispatch slow upload first and fast upload second; fast finishes first.
        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::UploadPackEntry {
                target_id: target_id.clone(),
                state_key: state_key.clone(),
                pack_display_name: Some("Space Emotes".to_owned()),
                shortcode: "first".to_owned(),
                mime_type: "image/png".to_owned(),
                bytes: Arc::from(*b"slow"),
                width: Some(32),
                height: Some(32),
                usage: ImagePackUsage::EMOTICON_ONLY,
            })
            .await
            .expect("send slow upload");
        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::UploadPackEntry {
                target_id: target_id.clone(),
                state_key: state_key.clone(),
                pack_display_name: Some("Space Emotes".to_owned()),
                shortcode: "second".to_owned(),
                mime_type: "image/png".to_owned(),
                bytes: Arc::from(*b"fast"),
                width: Some(32),
                height: Some(32),
                usage: ImagePackUsage::EMOTICON_ONLY,
            })
            .await
            .expect("send fast upload");

        let snap = wait_for_actor_state(&ui_bridge.evt_rx, |s| {
            s.room_image_packs
                .get(&target_id)
                .and_then(|m| m.get(&state_key))
                .is_some_and(|p| p.images.contains_key("first") && p.images.contains_key("second"))
        })
        .await;
        let committed = &snap.room_image_packs[&target_id][&state_key];
        assert_eq!(committed.images.len(), 2);

        // Concurrent soundboard uploads must also merge out-of-order without lost updates.
        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::UploadSoundboardClip {
                target_id: target_id.clone(),
                state_key: state_key.clone(),
                pack_display_name: Some("Space Sounds".to_owned()),
                shortcode: "horn_slow".to_owned(),
                body: Some("Slow Horn".to_owned()),
                mime_type: "audio/ogg".to_owned(),
                duration_ms: Some(400),
                bytes: Arc::from(*b"slow"),
            })
            .await
            .expect("send slow clip");
        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::UploadSoundboardClip {
                target_id: target_id.clone(),
                state_key: state_key.clone(),
                pack_display_name: Some("Space Sounds".to_owned()),
                shortcode: "horn_fast".to_owned(),
                body: Some("Fast Horn".to_owned()),
                mime_type: "audio/ogg".to_owned(),
                duration_ms: Some(300),
                bytes: Arc::from(*b"fast"),
            })
            .await
            .expect("send fast clip");

        let sb_snap = wait_for_actor_state(&ui_bridge.evt_rx, |s| {
            s.room_soundboards
                .get(&target_id)
                .and_then(|m| m.get(&state_key))
                .is_some_and(|p| {
                    p.sounds.contains_key("horn_slow") && p.sounds.contains_key("horn_fast")
                })
        })
        .await;
        assert_eq!(
            sb_snap.room_soundboards[&target_id][&state_key]
                .sounds
                .len(),
            2
        );

        // Simulate an external authoritative update arriving after in-flight writes finished;
        // once `in_flight == 0`, the pending slot must have cleared so future uploads seed from it.
        let mut remote_pack = committed.clone();
        remote_pack.images.insert(
            "remote_peer".to_owned(),
            ImagePackEntry {
                shortcode: "remote_peer".to_owned(),
                mxc_uri: "mxc://localhost/remote".to_owned(),
                body: None,
                mime_type: Some("image/png".to_owned()),
                width: Some(32),
                height: Some(32),
                size_bytes: Some(4),
                usage: ImagePackUsage::EMOTICON_ONLY,
            },
        );
        let backend_evt_tx = backend
            .evt_tx
            .lock()
            .expect("lock evt_tx")
            .clone()
            .expect("captured backend evt_tx");
        backend_evt_tx
            .send_async(BackendEvent::RoomImagePackUpdated {
                room_id: target_id.clone(),
                state_key: state_key.clone(),
                pack: Some(remote_pack),
            })
            .await
            .expect("inject remote RoomImagePackUpdated");
        let _ = wait_for_actor_state(&ui_bridge.evt_rx, |s| {
            s.room_image_packs
                .get(&target_id)
                .and_then(|m| m.get(&state_key))
                .is_some_and(|p| p.images.contains_key("remote_peer"))
        })
        .await;

        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::UploadPackEntry {
                target_id: target_id.clone(),
                state_key: state_key.clone(),
                pack_display_name: Some("Space Emotes".to_owned()),
                shortcode: "third".to_owned(),
                mime_type: "image/png".to_owned(),
                bytes: Arc::from(*b"ok"),
                width: Some(32),
                height: Some(32),
                usage: ImagePackUsage::EMOTICON_ONLY,
            })
            .await
            .expect("send third upload");

        let final_snap = wait_for_actor_state(&ui_bridge.evt_rx, |s| {
            s.room_image_packs
                .get(&target_id)
                .and_then(|m| m.get(&state_key))
                .is_some_and(|p| p.images.contains_key("third"))
        })
        .await;
        let final_images = &final_snap.room_image_packs[&target_id][&state_key].images;
        assert!(final_images.contains_key("first"));
        assert!(final_images.contains_key("second"));
        assert!(final_images.contains_key("remote_peer"));
        assert!(final_images.contains_key("third"));

        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits");
    }

    #[tokio::test]
    async fn failed_pack_write_clears_pending_slot_without_polluting_future_uploads() {
        let initial = AppState::empty_logged_out();
        let (ui_bridge, worker_endpoints) = create_bridge();
        let backend = Arc::new(MockMatrixBackend::default());
        backend.fail_pack_puts.store(true, Ordering::SeqCst);

        let actor_handle = tokio::spawn(run_core_actor(
            initial,
            Arc::clone(&backend),
            worker_endpoints,
        ));

        let target_id = "!room:hs".to_owned();
        let state_key = "custom".to_owned();

        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::UploadPackEntry {
                target_id: target_id.clone(),
                state_key: state_key.clone(),
                pack_display_name: Some("Room Pack".to_owned()),
                shortcode: "rejected".to_owned(),
                mime_type: "image/png".to_owned(),
                bytes: Arc::from(*b"ok"),
                width: Some(16),
                height: Some(16),
                usage: ImagePackUsage::EMOTICON_ONLY,
            })
            .await
            .expect("send failing upload");

        let err_snap =
            wait_for_actor_state(&ui_bridge.evt_rx, |s| s.last_error.as_deref().is_some()).await;
        assert_eq!(
            err_snap.last_error.as_deref(),
            Some("Permission denied by homeserver.")
        );
        assert!(err_snap.room_image_packs.is_empty());

        // Re-allow puts and upload `:accepted:`; the rejected entry must not reappear.
        backend.fail_pack_puts.store(false, Ordering::SeqCst);
        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::UploadPackEntry {
                target_id: target_id.clone(),
                state_key: state_key.clone(),
                pack_display_name: Some("Room Pack".to_owned()),
                shortcode: "accepted".to_owned(),
                mime_type: "image/png".to_owned(),
                bytes: Arc::from(*b"ok"),
                width: Some(16),
                height: Some(16),
                usage: ImagePackUsage::EMOTICON_ONLY,
            })
            .await
            .expect("send succeeding upload");

        let ok_snap = wait_for_actor_state(&ui_bridge.evt_rx, |s| {
            s.room_image_packs
                .get(&target_id)
                .and_then(|m| m.get(&state_key))
                .is_some_and(|p| p.images.contains_key("accepted"))
        })
        .await;
        let final_pack = &ok_snap.room_image_packs[&target_id][&state_key];
        assert!(!final_pack.images.contains_key("rejected"));
        assert!(final_pack.images.contains_key("accepted"));

        ui_bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits");
    }

    #[test]
    fn bounded_pack_channel_rejects_overflow_without_mutating_coordinator() {
        let state = AppState::empty_logged_out();
        let mut coord = PackCoordinator::default();
        let (pack_tx, _pack_rx) = tokio::sync::mpsc::channel::<PackWriteOp>(1);
        let (bevt_tx, bevt_rx) = flume::bounded::<BackendEvent>(8);

        let base_pack = ImagePack {
            state_key: "custom".to_owned(),
            display_name: None,
            attribution: None,
            avatar_url: None,
            default_usage: ImagePackUsage::EMOTICON_ONLY,
            images: Default::default(),
        };
        let entry1 = ImagePackEntry {
            shortcode: "one".to_owned(),
            mxc_uri: "mxc://hs/1".to_owned(),
            body: None,
            mime_type: None,
            width: None,
            height: None,
            size_bytes: None,
            usage: ImagePackUsage::EMOTICON_ONLY,
        };
        let entry2 = ImagePackEntry {
            shortcode: "two".to_owned(),
            mxc_uri: "mxc://hs/2".to_owned(),
            ..entry1.clone()
        };

        handle_pack_actor_msg(
            &state,
            &mut coord,
            Some(&pack_tx),
            &bevt_tx,
            PackActorMsg::ImageEntryUploaded {
                target_id: "!r:hs".to_owned(),
                state_key: "custom".to_owned(),
                base_pack: base_pack.clone(),
                entry: entry1,
            },
        );
        assert_eq!(
            coord.image_packs[&("!r:hs".to_owned(), "custom".to_owned())].in_flight,
            1
        );

        // Channel capacity is 1; second send must emit Error and NOT increment `in_flight`.
        handle_pack_actor_msg(
            &state,
            &mut coord,
            Some(&pack_tx),
            &bevt_tx,
            PackActorMsg::ImageEntryUploaded {
                target_id: "!r:hs".to_owned(),
                state_key: "custom".to_owned(),
                base_pack,
                entry: entry2,
            },
        );
        assert_eq!(
            coord.image_packs[&("!r:hs".to_owned(), "custom".to_owned())].in_flight,
            1
        );
        assert!(matches!(
            bevt_rx.try_recv(),
            Ok(BackendEvent::Error { scope, .. }) if scope == "image_pack"
        ));
    }

    #[tokio::test]
    async fn actor_handles_user_search_start_dm_and_invite_commands() {
        let backend = Arc::new(MockMatrixBackend::default());
        let (bridge, endpoints) = create_bridge();
        let actor_handle = tokio::spawn(run_core_actor(
            AppState::empty_logged_out(),
            Arc::clone(&backend),
            endpoints,
        ));

        bridge
            .cmd_tx
            .send_async(CoreCommand::SearchUsers {
                query: "bob".to_owned(),
                limit: 10,
            })
            .await
            .expect("send SearchUsers");

        let mut saw_results = false;
        for _ in 0..8 {
            let ev = tokio::time::timeout(Duration::from_secs(2), bridge.evt_rx.recv_async())
                .await
                .expect("recv timeout")
                .expect("event");
            if let CoreEvent::StateChanged(st) = ev {
                if !st.user_search_loading && st.user_search_results.len() == 1 {
                    assert_eq!(st.user_search_results[0].user_id, "@bob:localhost:8008");
                    saw_results = true;
                    break;
                }
            }
        }
        assert!(saw_results, "expected UserSearchResults snapshot");

        bridge
            .cmd_tx
            .send_async(CoreCommand::StartDirectMessage {
                user_id: "@bob:localhost:8008".to_owned(),
            })
            .await
            .expect("send StartDirectMessage");

        let mut saw_dm = false;
        for _ in 0..8 {
            let ev = tokio::time::timeout(Duration::from_secs(2), bridge.evt_rx.recv_async())
                .await
                .expect("recv timeout")
                .expect("event");
            if let CoreEvent::StateChanged(st) = ev {
                if st.active_room_id == "!dm-bob:localhost:8008" {
                    saw_dm = true;
                    break;
                }
            }
        }
        assert!(saw_dm, "expected DirectMessageReady to select DM room");

        bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits cleanly");
    }

    #[tokio::test]
    async fn actor_executes_space_lifecycle_commands() {
        let backend = Arc::new(MockMatrixBackend::default());
        let (bridge, endpoints) = create_bridge();
        let actor_handle = tokio::spawn(run_core_actor(
            AppState::empty_logged_out(),
            Arc::clone(&backend),
            endpoints,
        ));

        // 1. CreateSpace triggers SpaceReady -> active_space_id selected and pending toast cleared.
        bridge
            .cmd_tx
            .send_async(CoreCommand::CreateSpace {
                name: "Ops".to_owned(),
                topic: Some("Infra".to_owned()),
                invite_user_ids: vec!["@bob:localhost:8008".to_owned()],
            })
            .await
            .expect("send CreateSpace");

        let ready_snap = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.active_space_id == "!space:localhost:8008" && s.pending_action_status.is_none()
        })
        .await;
        assert!(ready_snap.active_room_id.is_empty());

        // 2. Dispatch profile, avatar, add/remove room, and leave Space commands.
        bridge
            .cmd_tx
            .send_async(CoreCommand::UpdateSpaceProfile {
                space_id: "!space:localhost:8008".to_owned(),
                name: Some("Ops Core".to_owned()),
                topic: Some("Updated".to_owned()),
            })
            .await
            .expect("send UpdateSpaceProfile");
        bridge
            .cmd_tx
            .send_async(CoreCommand::SetSpaceAvatar {
                space_id: "!space:localhost:8008".to_owned(),
                path: PathBuf::from("/tmp/ops.png"),
            })
            .await
            .expect("send SetSpaceAvatar");
        bridge
            .cmd_tx
            .send_async(CoreCommand::AddRoomToSpace {
                space_id: "!space:localhost:8008".to_owned(),
                room_id: "!room1:localhost:8008".to_owned(),
            })
            .await
            .expect("send AddRoomToSpace");
        bridge
            .cmd_tx
            .send_async(CoreCommand::RemoveRoomFromSpace {
                space_id: "!space:localhost:8008".to_owned(),
                room_id: "!room1:localhost:8008".to_owned(),
            })
            .await
            .expect("send RemoveRoomFromSpace");
        bridge
            .cmd_tx
            .send_async(CoreCommand::LeaveSpace {
                space_id: "!space:localhost:8008".to_owned(),
            })
            .await
            .expect("send LeaveSpace");

        let _ = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.pending_action_status.as_deref() == Some("Leaving space...")
        })
        .await;

        bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits cleanly");

        let ops = backend
            .recorded_space_ops
            .lock()
            .expect("lock recorded_space_ops")
            .clone();
        assert!(ops.contains(&"create:Ops:Infra:@bob:localhost:8008".to_owned()));
        assert!(ops.contains(&"update:!space:localhost:8008:Ops Core:Updated".to_owned()));
        assert!(ops.contains(&"avatar:!space:localhost:8008:/tmp/ops.png".to_owned()));
        assert!(ops.contains(&"add_room:!space:localhost:8008:!room1:localhost:8008".to_owned()));
        assert!(ops.contains(&"remove_room:!space:localhost:8008:!room1:localhost:8008".to_owned()));
        assert!(ops.contains(&"leave:!space:localhost:8008".to_owned()));
    }

    #[tokio::test]
    async fn actor_executes_leave_room_command() {
        let backend = Arc::new(MockMatrixBackend::default());
        let (bridge, endpoints) = create_bridge();
        let actor_handle = tokio::spawn(run_core_actor(
            AppState::empty_logged_out(),
            Arc::clone(&backend),
            endpoints,
        ));

        bridge
            .cmd_tx
            .send_async(CoreCommand::LeaveRoom {
                room_id: "  !dm-bob:localhost:8008  ".to_owned(),
            })
            .await
            .expect("send LeaveRoom");

        let snap = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.pending_action_status.as_deref() == Some("Leaving room...")
        })
        .await;
        assert_eq!(
            snap.active_loading_toast().as_deref(),
            Some("Leaving room...")
        );

        bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits cleanly");

        let left_rooms = backend
            .recorded_left_rooms
            .lock()
            .expect("lock recorded_left_rooms")
            .clone();
        assert_eq!(left_rooms, vec!["!dm-bob:localhost:8008".to_owned()]);
    }

    #[tokio::test]
    async fn actor_dispatches_fetch_space_hierarchy_and_join_space_room() {
        let backend = Arc::new(MockMatrixBackend::default());
        let space_id = "!ops:localhost:8008".to_owned();
        let voice_room_id = "!voice:localhost:8008".to_owned();
        let text_room_id = "!announcements:localhost:8008".to_owned();
        let voice_via = vec!["voice.example.org".to_owned(), "localhost:8008".to_owned()];

        backend
            .mock_hierarchy_responses
            .lock()
            .expect("lock mock_hierarchy_responses")
            .insert(
                space_id.clone(),
                vec![
                    crate::domain::SpaceChildPreview {
                        room_id: voice_room_id.clone(),
                        space_id: space_id.clone(),
                        name: "Studio Voice".to_owned(),
                        topic: "48 kHz Opus".to_owned(),
                        is_voice: true,
                        via: voice_via.clone(),
                        member_count: Some(4),
                        join_rule: None,
                    },
                    crate::domain::SpaceChildPreview {
                        room_id: text_room_id.clone(),
                        space_id: space_id.clone(),
                        name: "Announcements".to_owned(),
                        topic: "Release notes".to_owned(),
                        is_voice: false,
                        via: vec!["localhost:8008".to_owned()],
                        member_count: Some(12),
                        join_rule: None,
                    },
                ],
            );

        let mut initial = AppState::empty_logged_out();
        Arc::make_mut(&mut initial.spaces)
            .push(crate::domain::SpaceItem::synthetic_dm_bucket(Vec::new()));
        Arc::make_mut(&mut initial.spaces).push(crate::domain::SpaceItem {
            id: space_id.clone(),
            code: "OP".to_owned(),
            name: "Ops".to_owned(),
            child_room_ids: Vec::new(),
            is_synthetic_dm_bucket: false,
        });
        initial.active_space_id = crate::domain::SYNTHETIC_DM_SPACE_ID.to_owned();

        let (bridge, endpoints) = create_bridge();
        let actor_handle = tokio::spawn(run_core_actor(initial, Arc::clone(&backend), endpoints));

        // 1. FetchSpaceHierarchy populates space_unjoined_rooms via SpaceHierarchyUpdated.
        bridge
            .cmd_tx
            .send_async(CoreCommand::FetchSpaceHierarchy {
                space_id: space_id.clone(),
            })
            .await
            .expect("send FetchSpaceHierarchy");

        let after_fetch = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.unjoined_rooms_for_space(&space_id).len() == 2
        })
        .await;
        let previews = after_fetch.unjoined_rooms_for_space(&space_id);
        assert_eq!(previews[0].room_id, text_room_id);
        assert!(!previews[0].is_voice);
        assert_eq!(previews[1].room_id, voice_room_id);
        assert!(previews[1].is_voice);
        assert_eq!(previews[1].via, voice_via);

        // 2. JoinSpaceRoom dispatches via servers and RoomEntered removes the joined room from previews.
        bridge
            .cmd_tx
            .send_async(CoreCommand::JoinSpaceRoom {
                room_id: voice_room_id.clone(),
                via: voice_via.clone(),
            })
            .await
            .expect("send JoinSpaceRoom");

        let after_join = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.pending_action_status.is_none()
                && s.unjoined_rooms_for_space(&space_id).len() == 1
                && s.unjoined_rooms_for_space(&space_id)[0].room_id == text_room_id
        })
        .await;
        assert_eq!(after_join.unjoined_rooms_for_space(&space_id).len(), 1);
        assert_eq!(
            after_join.unjoined_rooms_for_space(&space_id)[0].room_id,
            text_room_id
        );

        bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits cleanly");

        let fetches = backend
            .recorded_hierarchy_fetches
            .lock()
            .expect("lock recorded_hierarchy_fetches")
            .clone();
        assert_eq!(fetches, vec![space_id]);

        let joins = backend
            .recorded_joined_space_rooms
            .lock()
            .expect("lock recorded_joined_space_rooms")
            .clone();
        assert_eq!(joins, vec![(voice_room_id, voice_via)]);
    }

    #[tokio::test]
    async fn actor_room_members_and_moderation_round_trip() {
        use crate::domain::{
            classify_member_role, RoomMemberItem, RoomMemberMembership, RoomMembersSnapshot,
        };

        let room_id = "!modroom:localhost:8008".to_owned();
        let backend = Arc::new(MockMatrixBackend::default());
        backend
            .mock_room_members
            .lock()
            .expect("lock mock_room_members")
            .insert(
                room_id.clone(),
                RoomMembersSnapshot {
                    members: vec![
                        RoomMemberItem {
                            user_id: "@alice:localhost:8008".to_owned(),
                            display_name: "Alice".to_owned(),
                            avatar_url: None,
                            membership: RoomMemberMembership::Joined,
                            power_level: 100,
                            role: classify_member_role(100),
                        },
                        RoomMemberItem {
                            user_id: "@bob:localhost:8008".to_owned(),
                            display_name: "Bob".to_owned(),
                            avatar_url: None,
                            membership: RoomMemberMembership::Joined,
                            power_level: 0,
                            role: classify_member_role(0),
                        },
                        RoomMemberItem {
                            user_id: "@mallory:localhost:8008".to_owned(),
                            display_name: "Mallory".to_owned(),
                            avatar_url: None,
                            membership: RoomMemberMembership::Joined,
                            power_level: 0,
                            role: classify_member_role(0),
                        },
                    ],
                    local_power_level: 100,
                    invite_level: 0,
                    kick_level: 50,
                    ban_level: 50,
                    ..RoomMembersSnapshot::default()
                },
            );

        let (bridge, endpoints) = create_bridge();
        let actor_handle = tokio::spawn(run_core_actor(
            AppState::empty_logged_out(),
            Arc::clone(&backend),
            endpoints,
        ));

        // 1. Fetch initial members
        bridge
            .cmd_tx
            .send_async(CoreCommand::FetchRoomMembers {
                room_id: room_id.clone(),
            })
            .await
            .expect("send FetchRoomMembers");
        let after_fetch = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_members_for(&room_id)
                .is_some_and(|snap| snap.members.len() == 3)
        })
        .await;
        assert!(after_fetch.loading_members_room_id.is_none());

        // 2. Invite user -> refreshes snapshot with Invited member
        bridge
            .cmd_tx
            .send_async(CoreCommand::InviteUserToRoom {
                room_id: room_id.clone(),
                user_id: "@carol:localhost:8008".to_owned(),
            })
            .await
            .expect("send InviteUserToRoom");
        let after_invite = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_members_for(&room_id).is_some_and(|snap| {
                snap.members.iter().any(|m| {
                    m.user_id == "@carol:localhost:8008"
                        && m.membership == RoomMemberMembership::Invited
                })
            })
        })
        .await;
        assert!(after_invite.pending_action_status.is_none());

        // 3. Kick user -> refreshes snapshot without kicked member
        bridge
            .cmd_tx
            .send_async(CoreCommand::KickUser {
                room_id: room_id.clone(),
                user_id: "@bob:localhost:8008".to_owned(),
                reason: Some("off-topic".to_owned()),
            })
            .await
            .expect("send KickUser");
        let after_kick = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_members_for(&room_id).is_some_and(|snap| {
                !snap
                    .members
                    .iter()
                    .any(|m| m.user_id == "@bob:localhost:8008")
            })
        })
        .await;
        assert!(after_kick.pending_action_status.is_none());

        // 4. Ban user -> refreshes snapshot without banned member
        bridge
            .cmd_tx
            .send_async(CoreCommand::BanUser {
                room_id: room_id.clone(),
                user_id: "@mallory:localhost:8008".to_owned(),
                reason: Some("spam".to_owned()),
            })
            .await
            .expect("send BanUser");
        let after_ban = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_members_for(&room_id).is_some_and(|snap| {
                !snap
                    .members
                    .iter()
                    .any(|m| m.user_id == "@mallory:localhost:8008")
            })
        })
        .await;
        assert!(after_ban.pending_action_status.is_none());

        bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits cleanly");

        let ops = backend
            .recorded_moderation_ops
            .lock()
            .expect("lock recorded_moderation_ops")
            .clone();
        assert_eq!(
            ops,
            vec![
                format!("invite:{room_id}:@carol:localhost:8008"),
                format!("kick:{room_id}:@bob:localhost:8008:off-topic"),
                format!("ban:{room_id}:@mallory:localhost:8008:spam"),
            ]
        );
    }

    #[tokio::test]
    async fn actor_room_settings_mutations_refresh_snapshot_and_surface_scoped_errors() {
        use crate::domain::{
            RoomAliasAction, RoomJoinRuleMode, RoomSettingsPermissions, RoomSettingsSnapshot,
        };

        let room_id = "!settings-room:localhost:8008".to_owned();
        let backend = Arc::new(MockMatrixBackend::default());
        backend.mock_room_settings.lock().expect("lock").insert(
            room_id.clone(),
            RoomSettingsSnapshot {
                room_id: room_id.clone(),
                name: "Initial".to_owned(),
                topic: String::new(),
                avatar_url: None,
                join_rule: RoomJoinRuleMode::Invite,
                canonical_alias: None,
                alt_aliases: Vec::new(),
                is_encrypted: false,
                history_visibility: crate::domain::RoomHistoryVisibility::Shared,
                guest_access: false,
                server_acl: None,
                room_version: Some("11".to_owned()),
                supports_knock: true,
                supports_knock_restricted: true,
                permissions: RoomSettingsPermissions {
                    can_edit_name: true,
                    can_edit_topic: true,
                    can_edit_avatar: true,
                    can_edit_join_rules: true,
                    can_edit_aliases: true,
                    can_enable_encryption: true,
                    can_edit_power_levels: true,
                    can_edit_history_visibility: true,
                    can_edit_guest_access: true,
                    can_edit_server_acl: true,
                },
                local_power_level: 100,
                power_levels: crate::domain::RoomPowerLevelsPolicy::default(),
            },
        );

        let (bridge, endpoints) = create_bridge();
        let actor_handle = tokio::spawn(run_core_actor(
            AppState::empty_logged_out(),
            Arc::clone(&backend),
            endpoints,
        ));

        // 1. FetchRoomSettings -> caches RoomSettingsUpdated
        bridge
            .cmd_tx
            .send_async(CoreCommand::FetchRoomSettings {
                room_id: room_id.clone(),
            })
            .await
            .unwrap();
        let fetched = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_settings_for(&room_id)
                .is_some_and(|snap| snap.name == "Initial")
        })
        .await;
        assert!(fetched.loading_room_settings_id.is_none());

        // 2. UpdateRoomProfile -> refreshes snapshot
        bridge
            .cmd_tx
            .send_async(CoreCommand::UpdateRoomProfile {
                room_id: room_id.clone(),
                name: "Renamed".to_owned(),
                topic: Some("New topic".to_owned()),
            })
            .await
            .unwrap();
        let profiled = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_settings_for(&room_id)
                .is_some_and(|snap| snap.name == "Renamed" && snap.topic == "New topic")
        })
        .await;
        assert!(profiled.pending_action_status.is_none());

        // 3. UpdateRoomJoinRule -> refreshes snapshot
        bridge
            .cmd_tx
            .send_async(CoreCommand::UpdateRoomJoinRule {
                room_id: room_id.clone(),
                join_rule: RoomJoinRuleMode::Public,
            })
            .await
            .unwrap();
        wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_settings_for(&room_id)
                .is_some_and(|snap| snap.join_rule == RoomJoinRuleMode::Public)
        })
        .await;

        // 4. ManageRoomAlias -> refreshes snapshot
        bridge
            .cmd_tx
            .send_async(CoreCommand::ManageRoomAlias {
                room_id: room_id.clone(),
                action: RoomAliasAction::SetCanonical {
                    alias: Some("#renamed:localhost:8008".to_owned()),
                },
            })
            .await
            .unwrap();
        wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_settings_for(&room_id).is_some_and(|snap| {
                snap.canonical_alias.as_deref() == Some("#renamed:localhost:8008")
            })
        })
        .await;

        // 5. EnableRoomEncryption -> refreshes snapshot
        bridge
            .cmd_tx
            .send_async(CoreCommand::EnableRoomEncryption {
                room_id: room_id.clone(),
            })
            .await
            .unwrap();
        wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_settings_for(&room_id)
                .is_some_and(|snap| snap.is_encrypted)
        })
        .await;

        // 6. Scoped error propagation
        *backend.fail_room_settings_op.lock().unwrap() = Some("set_room_avatar".to_owned());
        bridge
            .cmd_tx
            .send_async(CoreCommand::SetRoomAvatar {
                room_id: room_id.clone(),
                file_path: "/tmp/bad.png".to_owned(),
            })
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut saw_scoped_error = false;
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(CoreEvent::ErrorOccurred { scope, .. })) =
                tokio::time::timeout(Duration::from_millis(200), bridge.evt_rx.recv_async()).await
            {
                if scope == "set_room_avatar" {
                    saw_scoped_error = true;
                    break;
                }
            }
        }
        assert!(saw_scoped_error);

        bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .unwrap();
        actor_handle.await.expect("actor exits cleanly");
    }

    #[tokio::test]
    async fn actor_typing_and_mark_room_as_read_round_trip() {
        let room_id = "!typing-read:localhost:8008".to_owned();
        let backend = Arc::new(MockMatrixBackend::default());
        let (bridge, endpoints) = create_bridge();
        let actor_handle = tokio::spawn(run_core_actor(
            AppState::empty_logged_out(),
            Arc::clone(&backend),
            endpoints,
        ));

        bridge
            .cmd_tx
            .send_async(CoreCommand::SetTyping {
                room_id: room_id.clone(),
                typing: true,
            })
            .await
            .expect("send SetTyping");

        bridge
            .cmd_tx
            .send_async(CoreCommand::MarkRoomAsRead {
                room_id: room_id.clone(),
                event_id: Some("$ev-42".to_owned()),
            })
            .await
            .expect("send MarkRoomAsRead");

        let state = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_read_state_for(&room_id)
                .and_then(|rs| rs.last_read_event_id.as_deref())
                == Some("$ev-42")
        })
        .await;
        assert_eq!(
            state
                .room_read_state_for(&room_id)
                .and_then(|rs| rs.unread_divider_after_event_id.as_deref()),
            None
        );

        bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits cleanly");

        assert_eq!(
            backend.recorded_typing.lock().expect("lock").as_slice(),
            &[(room_id.clone(), true)]
        );
        assert_eq!(
            backend.recorded_read_marks.lock().expect("lock").as_slice(),
            &[(room_id, Some("$ev-42".to_owned()))]
        );
    }

    #[tokio::test]
    async fn actor_search_and_pinned_messages_round_trip() {
        let mut initial = AppState::empty_logged_out();
        let room_id = "!search:localhost".to_owned();
        Arc::make_mut(&mut initial.rooms).push(crate::domain::RoomItem {
            id: room_id.clone(),
            space_id: String::new(),
            name: "search".to_owned(),
            topic: String::new(),
            kind: crate::domain::RoomKind::Text,
            is_direct: false,
            dm_peer_mxid: None,
            is_encrypted: false,
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: None,
        });
        Arc::make_mut(&mut initial.timelines).insert(
            room_id.clone(),
            Arc::new(crate::domain::RoomTimelineState {
                items: vec![crate::domain::TimelineEventItem {
                    event_id: "$local-1".to_owned(),
                    room_id: room_id.clone(),
                    sender: "@alice:hs".to_owned(),
                    sender_display_name: Some("Alice".to_owned()),
                    timestamp_ms: 200,
                    formatted_time: "00:00:00".to_owned(),
                    payload: crate::domain::TimelinePayload::Text {
                        body: "local needle".to_owned(),
                        inline_emotes: std::collections::BTreeMap::new(),
                    },
                    in_reply_to: None,
                    thread_root_id: None,
                    thread_summary: None,
                    reactions: Vec::new(),
                    is_encrypted: false,
                    delivery: crate::domain::DeliveryState::Sent,
                    is_edited: false,
                    latest_edit_ts_ms: None,
                }],
                has_more_back: false,
                loading_back: false,
                pending_edits: std::collections::BTreeMap::new(),
            }),
        );

        let backend = Arc::new(MockMatrixBackend::default());
        backend.mock_search_results.lock().expect("lock").insert(
            (room_id.clone(), "needle".to_owned()),
            (
                vec![crate::domain::RoomSearchResult {
                    room_id: room_id.clone(),
                    event_id: "$srv-1".to_owned(),
                    sender_id: "@bob:hs".to_owned(),
                    sender_display_name: "Bob".to_owned(),
                    body: "server needle".to_owned(),
                    timestamp_ms: 100,
                    source: crate::domain::RoomSearchSource::Server,
                }],
                true,
            ),
        );

        let (bridge, endpoints) = create_bridge();
        let actor_handle = tokio::spawn(run_core_actor(initial, Arc::clone(&backend), endpoints));

        // 1. SearchRoomMessages merges local + server results
        bridge
            .cmd_tx
            .send_async(CoreCommand::SearchRoomMessages {
                room_id: room_id.clone(),
                query: "needle".to_owned(),
            })
            .await
            .expect("send SearchRoomMessages");
        let state = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_search
                .as_ref()
                .is_some_and(|rs| !rs.is_loading && rs.results.len() == 2)
        })
        .await;
        let rs = state.room_search.as_ref().expect("room_search");
        assert!(rs.server_search_used);
        assert_eq!(rs.results[0].event_id, "$local-1");
        assert_eq!(rs.results[1].event_id, "$srv-1");

        // 2. FetchPinnedMessages -> empty initially
        bridge
            .cmd_tx
            .send_async(CoreCommand::FetchPinnedMessages {
                room_id: room_id.clone(),
            })
            .await
            .expect("send FetchPinnedMessages");
        let state = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_pinned_for(&room_id).is_some() && s.loading_pinned_room_id.is_none()
        })
        .await;
        assert!(state
            .room_pinned_for(&room_id)
            .expect("pinned")
            .pinned_event_ids
            .is_empty());

        // 3. PinMessage -> refreshes snapshot with $local-1
        bridge
            .cmd_tx
            .send_async(CoreCommand::PinMessage {
                room_id: room_id.clone(),
                event_id: "$local-1".to_owned(),
            })
            .await
            .expect("send PinMessage");
        let state = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_pinned_for(&room_id)
                .is_some_and(|p| p.is_pinned("$local-1"))
        })
        .await;
        assert!(state.room_pinned_for(&room_id).expect("pinned").can_pin);

        // 4. UnpinMessage -> refreshes snapshot without $local-1
        bridge
            .cmd_tx
            .send_async(CoreCommand::UnpinMessage {
                room_id: room_id.clone(),
                event_id: "$local-1".to_owned(),
            })
            .await
            .expect("send UnpinMessage");
        let state = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_pinned_for(&room_id)
                .is_some_and(|p| !p.is_pinned("$local-1"))
        })
        .await;
        assert!(state
            .room_pinned_for(&room_id)
            .expect("pinned")
            .pinned_event_ids
            .is_empty());

        bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits cleanly");
    }

    #[tokio::test]
    async fn actor_handles_notifications_profile_devices_and_ignored_users_roundtrip() {
        let mut initial = AppState::empty_logged_out();
        initial.auth = AuthState::LoggedIn(SessionMeta {
            homeserver_url: "https://hs".to_owned(),
            user_id: "@alice:hs".to_owned(),
            device_id: "DEV_CUR".to_owned(),
            cross_signing_ready: true,
        });

        let backend = Arc::new(MockMatrixBackend::default());
        *backend.mock_devices.lock().expect("lock mock_devices") = vec![
            crate::domain::AccountDeviceItem {
                device_id: "DEV_CUR".to_owned(),
                display_name: Some("Desktop".to_owned()),
                last_seen_ip: Some("127.0.0.1".to_owned()),
                last_seen_ts_ms: Some(100),
                is_current: true,
                is_verified: true,
            },
            crate::domain::AccountDeviceItem {
                device_id: "DEV_OLD".to_owned(),
                display_name: Some("Laptop".to_owned()),
                last_seen_ip: Some("127.0.0.2".to_owned()),
                last_seen_ts_ms: Some(50),
                is_current: false,
                is_verified: false,
            },
        ];

        let (bridge, endpoints) = create_bridge();
        let actor_handle = tokio::spawn(run_core_actor(initial, Arc::clone(&backend), endpoints));

        // 1. SetRoomNotificationMode & FetchRoomNotificationMode
        bridge
            .cmd_tx
            .send_async(CoreCommand::SetRoomNotificationMode {
                room_id: "!r1:hs".to_owned(),
                mode: crate::domain::RoomNotificationMode::MentionsOnly,
            })
            .await
            .expect("send SetRoomNotificationMode");
        let state = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_notification_mode_for("!r1:hs")
                == crate::domain::RoomNotificationMode::MentionsOnly
                && s.pending_action_status.is_none()
        })
        .await;
        assert_eq!(
            state.room_notification_mode_for("!r1:hs"),
            crate::domain::RoomNotificationMode::MentionsOnly
        );

        // 2. UpdateOwnDisplayName & UpdateOwnAvatar -> emits AccountProfileUpdated
        bridge
            .cmd_tx
            .send_async(CoreCommand::UpdateOwnDisplayName {
                display_name: "Alice Updated".to_owned(),
            })
            .await
            .expect("send UpdateOwnDisplayName");
        let _ = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.account_profile
                .as_ref()
                .is_some_and(|p| p.display_name == "Alice Updated")
        })
        .await;

        bridge
            .cmd_tx
            .send_async(CoreCommand::UpdateOwnAvatar {
                file_path: "/tmp/avatar.png".to_owned(),
            })
            .await
            .expect("send UpdateOwnAvatar");
        let state = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.account_profile
                .as_ref()
                .is_some_and(|p| p.avatar_url.as_deref() == Some("mxc://hs/new-avatar"))
        })
        .await;
        assert_eq!(
            state
                .account_profile
                .as_ref()
                .map(|p| p.display_name.as_str()),
            Some("Alice Updated")
        );

        // 3. FetchAccountDevices & DeleteAccountDevice
        bridge
            .cmd_tx
            .send_async(CoreCommand::FetchAccountDevices)
            .await
            .expect("send FetchAccountDevices");
        let state = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.account_devices.len() == 2 && !s.loading_account_devices
        })
        .await;
        assert_eq!(state.account_devices[0].device_id, "DEV_CUR");

        bridge
            .cmd_tx
            .send_async(CoreCommand::DeleteAccountDevice {
                device_id: "DEV_OLD".to_owned(),
                password: Some(crate::domain::SecretString::new("pw123")),
            })
            .await
            .expect("send DeleteAccountDevice");
        let state = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.account_devices.len() == 1 && s.pending_action_status.is_none()
        })
        .await;
        assert_eq!(state.account_devices[0].device_id, "DEV_CUR");

        // 4. IgnoreUser & UnignoreUser
        bridge
            .cmd_tx
            .send_async(CoreCommand::IgnoreUser {
                user_id: "@spammer:hs".to_owned(),
            })
            .await
            .expect("send IgnoreUser");
        let state =
            wait_for_actor_state(&bridge.evt_rx, |s| s.is_user_ignored("@spammer:hs")).await;
        assert_eq!(state.ignored_users, vec!["@spammer:hs".to_owned()]);

        bridge
            .cmd_tx
            .send_async(CoreCommand::UnignoreUser {
                user_id: "@spammer:hs".to_owned(),
            })
            .await
            .expect("send UnignoreUser");
        let state =
            wait_for_actor_state(&bridge.evt_rx, |s| !s.is_user_ignored("@spammer:hs")).await;
        assert!(state.ignored_users.is_empty());

        bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits cleanly");
    }

    #[tokio::test]
    async fn actor_round_trips_retry_message_decryption_success_and_missing_key() {
        let mut initial = AppState::empty_logged_out();
        let room_id = "!r1:hs".to_owned();
        Arc::make_mut(&mut initial.timelines).insert(
            room_id.clone(),
            Arc::new(crate::domain::RoomTimelineState {
                items: vec![crate::domain::TimelineEventItem {
                    event_id: "$utd-1".to_owned(),
                    room_id: room_id.clone(),
                    sender: "@bob:hs".to_owned(),
                    sender_display_name: Some("Bob".to_owned()),
                    timestamp_ms: 100,
                    formatted_time: "00:00:00".to_owned(),
                    payload: crate::domain::TimelinePayload::UnableToDecrypt {
                        session_id: Some("sess-1".to_owned()),
                    },
                    in_reply_to: None,
                    thread_root_id: None,
                    thread_summary: None,
                    reactions: Vec::new(),
                    is_encrypted: true,
                    delivery: crate::domain::DeliveryState::Sent,
                    is_edited: false,
                    latest_edit_ts_ms: None,
                }],
                has_more_back: false,
                loading_back: false,
                pending_edits: std::collections::BTreeMap::new(),
            }),
        );

        let backend = Arc::new(MockMatrixBackend::default());
        let (bridge, endpoints) = create_bridge();
        let actor_handle = tokio::spawn(run_core_actor(initial, Arc::clone(&backend), endpoints));

        // Login so MockMatrixBackend captures evt_tx.
        bridge
            .cmd_tx
            .send_async(CoreCommand::Login {
                homeserver_url: "https://matrix.org".to_owned(),
                username: "alice".to_owned(),
                password: crate::domain::SecretString::new("pw"),
                store_dir: std::path::PathBuf::from("/tmp/ratrix-test-utd"),
                store_passphrase: crate::domain::SecretString::new("pass"),
            })
            .await
            .expect("send Login");
        wait_for_actor_state(&bridge.evt_rx, |s| {
            matches!(s.auth, crate::domain::AuthState::LoggedIn(_))
        })
        .await;

        // 1. Key unavailable -> clears pending_action_status and surfaces error
        bridge
            .cmd_tx
            .send_async(CoreCommand::RetryMessageDecryption {
                room_id: room_id.clone(),
                event_id: "$utd-1".to_owned(),
            })
            .await
            .expect("send RetryMessageDecryption");
        let state = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.pending_action_status.is_none() && s.last_error.is_some()
        })
        .await;
        assert!(state
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("not yet available")));

        // 2. Key available -> emits decrypted TimelineDiff and replaces UTD item
        backend.mock_retry_decrypted.lock().expect("lock").insert(
            (room_id.clone(), "$utd-1".to_owned()),
            crate::domain::TimelineEventItem {
                event_id: "$utd-1".to_owned(),
                room_id: room_id.clone(),
                sender: "@bob:hs".to_owned(),
                sender_display_name: Some("Bob".to_owned()),
                timestamp_ms: 100,
                formatted_time: "00:00:00".to_owned(),
                payload: crate::domain::TimelinePayload::Text {
                    body: "healed!".to_owned(),
                    inline_emotes: std::collections::BTreeMap::new(),
                },
                in_reply_to: None,
                thread_root_id: None,
                thread_summary: None,
                reactions: Vec::new(),
                is_encrypted: true,
                delivery: crate::domain::DeliveryState::Sent,
                is_edited: false,
                latest_edit_ts_ms: None,
            },
        );
        bridge
            .cmd_tx
            .send_async(CoreCommand::RetryMessageDecryption {
                room_id: room_id.clone(),
                event_id: "$utd-1".to_owned(),
            })
            .await
            .expect("send RetryMessageDecryption");
        let state = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.pending_action_status.is_none()
                && s.timelines.get(&room_id).is_some_and(|tl| {
                    tl.items.iter().any(|i| {
                    i.event_id == "$utd-1"
                        && matches!(
                            &i.payload,
                            crate::domain::TimelinePayload::Text { body, .. } if body == "healed!"
                        )
                })
                })
        })
        .await;
        assert!(state.last_error.is_none());

        bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits cleanly");
    }

    #[tokio::test]
    async fn actor_dispatches_pass7a_verification_and_recovery_commands() {
        let backend = Arc::new(MockMatrixBackend::default());
        let (bridge, endpoints) = create_bridge();
        let actor_handle = tokio::spawn(run_core_actor(
            AppState::empty_logged_out(),
            Arc::clone(&backend),
            endpoints,
        ));

        // Login first
        bridge
            .cmd_tx
            .send_async(CoreCommand::Login {
                homeserver_url: "https://matrix.org".to_owned(),
                username: "alice".to_owned(),
                password: crate::domain::SecretString::new("pw"),
                store_dir: std::path::PathBuf::from("/tmp/ratrix-pass7a-test"),
                store_passphrase: crate::domain::SecretString::new("store-pw"),
            })
            .await
            .expect("send Login");
        let _ = wait_for_actor_state(&bridge.evt_rx, |s| {
            matches!(s.auth, crate::domain::AuthState::LoggedIn(_))
        })
        .await;

        // 1. FetchEncryptionRecoveryState -> Incomplete
        bridge
            .cmd_tx
            .send_async(CoreCommand::FetchEncryptionRecoveryState)
            .await
            .expect("send FetchEncryptionRecoveryState");
        let state = wait_for_actor_state(&bridge.evt_rx, |s| {
            !s.recovery_status.busy
                && s.recovery_status.state == crate::domain::RecoveryStateKind::Incomplete
        })
        .await;
        assert!(state.recovery_status.is_cross_signing_ready);

        // 2. RecoverWithKey -> Enabled
        bridge
            .cmd_tx
            .send_async(CoreCommand::RecoverWithKey {
                recovery_key: crate::domain::RedactedSecret::new("EsTc-actor-key"),
            })
            .await
            .expect("send RecoverWithKey");
        let state = wait_for_actor_state(&bridge.evt_rx, |s| {
            !s.recovery_status.busy
                && s.recovery_status.state == crate::domain::RecoveryStateKind::Enabled
                && s.recovery_status.is_backup_enabled
                && s.recovery_status.is_current_device_verified
        })
        .await;
        assert!(state.session_verified);

        // 3. ResetRecoveryKey -> surfaces generated_recovery_key
        bridge
            .cmd_tx
            .send_async(CoreCommand::ResetRecoveryKey)
            .await
            .expect("send ResetRecoveryKey");
        let state = wait_for_actor_state(&bridge.evt_rx, |s| {
            !s.recovery_status.busy
                && s.recovery_status
                    .generated_recovery_key
                    .as_ref()
                    .is_some_and(|k| k.as_str() == "EsTc-mock-reset-key")
        })
        .await;
        assert_eq!(
            state
                .recovery_status
                .generated_recovery_key
                .as_ref()
                .map(|k| k.as_str()),
            Some("EsTc-mock-reset-key")
        );

        // 4. RequestDeviceVerification (device + user-level), AcceptVerification, ConfirmSasMatch, CancelVerification
        bridge
            .cmd_tx
            .send_async(CoreCommand::RequestDeviceVerification {
                user_id: "@alice:matrix.org".to_owned(),
                device_id: "OTHERDEV".to_owned(),
            })
            .await
            .expect("send RequestDeviceVerification");
        bridge
            .cmd_tx
            .send_async(CoreCommand::RequestDeviceVerification {
                user_id: "@bob:matrix.org".to_owned(),
                device_id: String::new(),
            })
            .await
            .expect("send RequestDeviceVerification empty device");
        bridge
            .cmd_tx
            .send_async(CoreCommand::AcceptVerification {
                flow_id: "flow-actor-1".to_owned(),
            })
            .await
            .expect("send AcceptVerification");
        bridge
            .cmd_tx
            .send_async(CoreCommand::ConfirmSasMatch {
                flow_id: "flow-actor-1".to_owned(),
            })
            .await
            .expect("send ConfirmSasMatch");
        bridge
            .cmd_tx
            .send_async(CoreCommand::CancelVerification {
                flow_id: "flow-actor-1".to_owned(),
            })
            .await
            .expect("send CancelVerification");

        bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits cleanly");

        let ops = backend.recorded_e2ee_ops.lock().expect("lock").clone();
        assert_eq!(
            ops,
            vec![
                "fetch_encryption_recovery_state",
                "recover_with_key",
                "reset_recovery_key",
                "request_device_verification:@alice:matrix.org:OTHERDEV",
                "request_user_verification:@bob:matrix.org",
                "accept_verification:flow-actor-1",
                "confirm_sas:flow-actor-1",
                "cancel_verification:flow-actor-1",
            ]
        );
    }

    #[tokio::test]
    async fn actor_dispatches_space_settings_and_channel_organization_commands() {
        let space_id = "!ops:localhost:8008".to_owned();
        let backend = Arc::new(MockMatrixBackend::default());
        backend.mock_space_settings.lock().expect("lock").insert(
            space_id.clone(),
            crate::domain::SpaceSettingsSnapshot {
                space_id: space_id.clone(),
                name: "Ops".to_owned(),
                topic: "Infra".to_owned(),
                avatar_url: None,
                can_edit_profile: true,
                can_manage_children: true,
                can_edit_power_levels: true,
                local_power_level: 100,
                power_levels: crate::domain::RoomPowerLevelsPolicy::default(),
                join_rule: crate::domain::RoomJoinRuleMode::Invite,
                can_edit_join_rules: true,
                history_visibility: crate::domain::RoomHistoryVisibility::Shared,
                can_edit_history_visibility: true,
                guest_access: false,
                can_edit_guest_access: true,
                server_acl: None,
                can_edit_server_acl: true,
                room_version: Some("11".to_owned()),
                supports_knock: true,
                supports_knock_restricted: true,
                children: Vec::new(),
                busy: false,
                last_error: None,
            },
        );

        let (bridge, endpoints) = create_bridge();
        let actor_handle = tokio::spawn(run_core_actor(
            AppState::empty_logged_out(),
            Arc::clone(&backend),
            endpoints,
        ));

        // 1. FetchSpaceSettings
        bridge
            .cmd_tx
            .send_async(CoreCommand::FetchSpaceSettings {
                space_id: space_id.clone(),
            })
            .await
            .expect("send FetchSpaceSettings");
        let s1 = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.space_settings_for(&space_id).is_some_and(|ss| !ss.busy)
        })
        .await;
        assert_eq!(s1.space_settings_for(&space_id).unwrap().name, "Ops");

        // 2. UpdateSpaceAvatar
        let png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec();
        bridge
            .cmd_tx
            .send_async(CoreCommand::UpdateSpaceAvatar {
                space_id: space_id.clone(),
                data: png_bytes,
                mime_type: "image/png".to_owned(),
            })
            .await
            .expect("send UpdateSpaceAvatar");
        let s2 = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.space_settings_for(&space_id)
                .is_some_and(|ss| !ss.busy && ss.avatar_url.is_some())
        })
        .await;
        assert!(s2
            .space_settings_for(&space_id)
            .unwrap()
            .avatar_url
            .is_some());

        // 3. CreateSpaceChannel (Text + Voice)
        bridge
            .cmd_tx
            .send_async(CoreCommand::CreateSpaceChannel {
                space_id: space_id.clone(),
                name: "general".to_owned(),
                topic: Some("Main".to_owned()),
                kind: crate::domain::SpaceChannelKind::Text,
                encrypted: true,
                suggested: true,
                access: crate::domain::SpaceChannelAccess::SpaceMembers,
            })
            .await
            .expect("send CreateSpaceChannel text");
        bridge
            .cmd_tx
            .send_async(CoreCommand::CreateSpaceChannel {
                space_id: space_id.clone(),
                name: "lounge".to_owned(),
                topic: None,
                kind: crate::domain::SpaceChannelKind::Voice,
                encrypted: false,
                suggested: false,
                access: crate::domain::SpaceChannelAccess::SpaceMembers,
            })
            .await
            .expect("send CreateSpaceChannel voice");

        // 4. AddSpaceChild
        bridge
            .cmd_tx
            .send_async(CoreCommand::AddSpaceChild {
                space_id: space_id.clone(),
                child_room_id: "!alerts:localhost:8008".to_owned(),
                suggested: false,
            })
            .await
            .expect("send AddSpaceChild");

        let s3 = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.space_settings_for(&space_id)
                .is_some_and(|ss| !ss.busy && ss.children.len() == 3)
        })
        .await;
        let ids_before: Vec<String> = s3
            .space_settings_for(&space_id)
            .unwrap()
            .children
            .iter()
            .map(|c| c.room_id.clone())
            .collect();
        assert_eq!(
            ids_before,
            vec![
                "!chan1:localhost:8008",
                "!chan2:localhost:8008",
                "!alerts:localhost:8008"
            ]
        );

        // 5. SetSpaceChildSuggested + ReorderSpaceChild (move !alerts to index 0)
        bridge
            .cmd_tx
            .send_async(CoreCommand::SetSpaceChildSuggested {
                space_id: space_id.clone(),
                child_room_id: "!alerts:localhost:8008".to_owned(),
                suggested: true,
            })
            .await
            .expect("send SetSpaceChildSuggested");
        bridge
            .cmd_tx
            .send_async(CoreCommand::ReorderSpaceChild {
                space_id: space_id.clone(),
                child_room_id: "!alerts:localhost:8008".to_owned(),
                new_index: 0,
            })
            .await
            .expect("send ReorderSpaceChild");

        let s4 = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.space_settings_for(&space_id).is_some_and(|ss| {
                !ss.busy
                    && ss
                        .children
                        .first()
                        .is_some_and(|c| c.room_id == "!alerts:localhost:8008" && c.suggested)
            })
        })
        .await;
        let ids_after: Vec<String> = s4
            .space_settings_for(&space_id)
            .unwrap()
            .children
            .iter()
            .map(|c| c.room_id.clone())
            .collect();
        assert_eq!(
            ids_after,
            vec![
                "!alerts:localhost:8008",
                "!chan1:localhost:8008",
                "!chan2:localhost:8008"
            ]
        );

        // 6. RemoveSpaceChild
        bridge
            .cmd_tx
            .send_async(CoreCommand::RemoveSpaceChild {
                space_id: space_id.clone(),
                child_room_id: "!alerts:localhost:8008".to_owned(),
            })
            .await
            .expect("send RemoveSpaceChild");
        let s5 = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.space_settings_for(&space_id)
                .is_some_and(|ss| !ss.busy && ss.children.len() == 2)
        })
        .await;
        assert_eq!(s5.space_settings_for(&space_id).unwrap().children.len(), 2);

        // 7. Backend failure sets last_error and clears busy
        *backend.fail_space_settings_op.lock().expect("lock") =
            Some("M_FORBIDDEN: cannot edit space".to_owned());
        bridge
            .cmd_tx
            .send_async(CoreCommand::RemoveSpaceChild {
                space_id: space_id.clone(),
                child_room_id: "!chan1:localhost:8008".to_owned(),
            })
            .await
            .expect("send failing RemoveSpaceChild");
        let s_err = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.space_settings_for(&space_id)
                .is_some_and(|ss| !ss.busy && ss.last_error.is_some())
        })
        .await;
        assert!(s_err
            .space_settings_for(&space_id)
            .unwrap()
            .last_error
            .is_some());

        bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits cleanly");
    }

    #[tokio::test]
    async fn core_actor_dispatches_room_drafts_to_sink_and_send_voice_note() {
        let mut initial = AppState::empty_logged_out();
        initial.auth = AuthState::LoggedIn(SessionMeta {
            homeserver_url: "https://example.org".to_owned(),
            user_id: "@alice:example.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        });

        let (bridge, endpoints) = create_bridge();
        let backend = Arc::new(MockMatrixBackend::default());
        let media_cache = SplitMediaCache::new_ephemeral_ram_only();
        let (draft_tx, mut draft_rx) =
            tokio::sync::watch::channel(std::collections::BTreeMap::new());
        let actor_handle = tokio::spawn(super::run_core_actor_with_cache_and_draft_sink(
            initial,
            Arc::clone(&backend),
            media_cache,
            endpoints,
            Some(draft_tx),
        ));

        // 1. HydrateRoomDrafts updates AppState without triggering a redundant sink write.
        let mut hydrated = std::collections::BTreeMap::new();
        hydrated.insert(
            "!r1:example.org".to_owned(),
            crate::domain::RoomDraft {
                body: "hydrated draft".to_owned(),
                reply_to_event_id: None,
            },
        );
        bridge
            .cmd_tx
            .send_async(CoreCommand::HydrateRoomDrafts { drafts: hydrated })
            .await
            .expect("send HydrateRoomDrafts");
        let s1 = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_draft_for("!r1:example.org")
                .is_some_and(|d| d.body == "hydrated draft")
        })
        .await;
        assert_eq!(s1.room_drafts.len(), 1);
        assert!(!draft_rx.has_changed().unwrap());

        // 2. SetRoomDraft updates AppState and notifies the watch sink.
        bridge
            .cmd_tx
            .send_async(CoreCommand::SetRoomDraft {
                room_id: "!r1:example.org".to_owned(),
                body: "updated draft".to_owned(),
                reply_to_event_id: Some("$ev1".to_owned()),
            })
            .await
            .expect("send SetRoomDraft");
        draft_rx.changed().await.expect("draft sink updated");
        assert_eq!(
            draft_rx.borrow().get("!r1:example.org").unwrap().body,
            "updated draft"
        );

        // 3. SendVoiceNote clears the room draft, notifies sink, and invokes backend.send_voice_note.
        bridge
            .cmd_tx
            .send_async(CoreCommand::SendVoiceNote {
                room_id: "!r1:example.org".to_owned(),
                filename: "voice-note.wav".to_owned(),
                mime_type: "audio/wav".to_owned(),
                duration_ms: 1_200,
                waveform: vec![100, 500, 1024],
                data: vec![0x52, 0x49, 0x46, 0x46],
                reply_to_event_id: Some("$ev1".to_owned()),
            })
            .await
            .expect("send SendVoiceNote");
        draft_rx
            .changed()
            .await
            .expect("draft sink cleared on SendVoiceNote");
        assert!(!draft_rx.borrow().contains_key("!r1:example.org"));

        // Wait briefly for the spawned effect to complete.
        for _ in 0..40 {
            if !backend.recorded_voice_notes.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        {
            let sent = backend.recorded_voice_notes.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].room_id, "!r1:example.org");
            assert_eq!(sent[0].duration_ms, 1_200);
            assert_eq!(sent[0].waveform, vec![100, 500, 1024]);
            assert_eq!(sent[0].reply_to_event_id.as_deref(), Some("$ev1"));
        }

        bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits cleanly");
    }

    #[tokio::test]
    async fn core_actor_preserves_persisted_draft_sink_across_auth_failed_and_session_established()
    {
        use std::collections::BTreeMap;

        use crate::domain::{RoomDraft, SecretString};

        let mut initial_drafts = BTreeMap::new();
        initial_drafts.insert(
            "!persisted:example.org".to_owned(),
            RoomDraft {
                body: "keep me across restart".to_owned(),
                reply_to_event_id: None,
            },
        );

        let mut initial_state = AppState::empty_logged_out();
        initial_state.room_drafts = initial_drafts.clone();

        let (bridge, endpoints) = create_bridge();
        let backend = Arc::new(MockMatrixBackend::default());
        let (draft_tx, draft_rx) = tokio::sync::watch::channel(initial_drafts.clone());
        let actor_handle = tokio::spawn(super::run_core_actor_with_cache_and_draft_sink(
            initial_state,
            Arc::clone(&backend),
            SplitMediaCache::new_ephemeral_ram_only(),
            endpoints,
            Some(draft_tx),
        ));

        // 1. Failed restore emits AuthFailed -> must NOT wipe draft_sink.
        bridge
            .cmd_tx
            .send_async(CoreCommand::RestoreSession {
                store_dir: PathBuf::from("/tmp/missing"),
                store_passphrase: SecretString::new("wrong"),
            })
            .await
            .expect("send RestoreSession");

        let mut saw_failed = false;
        for _ in 0..8 {
            if let Ok(CoreEvent::StateChanged(snap)) = bridge.evt_rx.recv_async().await {
                if matches!(snap.auth, AuthState::Failed { .. }) {
                    assert_eq!(snap.room_drafts, initial_drafts);
                    saw_failed = true;
                    break;
                }
            }
        }
        assert!(saw_failed);
        assert!(
            !draft_rx.has_changed().unwrap_or(false),
            "AuthFailed must not push an overwrite to draft_sink"
        );
        assert_eq!(*draft_rx.borrow(), initial_drafts);

        // 2. Successful OAuth login emits SessionEstablished -> must NOT wipe draft_sink.
        bridge
            .cmd_tx
            .send_async(CoreCommand::StartOAuthLogin {
                homeserver_input: "matrix.org".to_owned(),
                store_dir: PathBuf::from("/tmp/store"),
                store_passphrase: SecretString::new("pass"),
                prompt_create: true,
            })
            .await
            .expect("send StartOAuthLogin");

        let mut saw_logged_in = false;
        for _ in 0..8 {
            if let Ok(CoreEvent::StateChanged(snap)) = bridge.evt_rx.recv_async().await {
                if matches!(snap.auth, AuthState::LoggedIn(_)) {
                    assert_eq!(snap.room_drafts, initial_drafts);
                    saw_logged_in = true;
                    break;
                }
            }
        }
        assert!(saw_logged_in);
        assert!(
            !draft_rx.has_changed().unwrap_or(false),
            "SessionEstablished must not push an overwrite to draft_sink"
        );
        assert_eq!(*draft_rx.borrow(), initial_drafts);

        bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits cleanly");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn burst_of_queued_backend_events_coalesces_into_single_state_changed_snapshot() {
        let initial = AppState::empty_logged_out();
        let (bridge, endpoints) = create_bridge();
        let backend = Arc::new(MockMatrixBackend::default());
        let actor_handle = tokio::spawn(run_core_actor(initial, Arc::clone(&backend), endpoints));

        bridge
            .cmd_tx
            .send_async(CoreCommand::Login {
                homeserver_url: "http://localhost:8008".to_owned(),
                username: "burst".to_owned(),
                password: crate::domain::SecretString::new("pw"),
                store_dir: PathBuf::from("/tmp/ratrix-burst"),
                store_passphrase: crate::domain::SecretString::new("pw"),
            })
            .await
            .expect("send Login");
        let _ = wait_for_actor_state(&bridge.evt_rx, |s| {
            matches!(s.auth, AuthState::LoggedIn(_)) && s.sync == SyncLifecycle::Syncing
        })
        .await;

        let evt_tx = backend
            .evt_tx
            .lock()
            .expect("lock evt_tx")
            .clone()
            .expect("captured evt_tx");

        // On a current-thread runtime the actor cannot run during this synchronous try_send
        // loop, so all events are guaranteed to be queued before the actor wakes.
        for idx in 0..12 {
            evt_tx
                .try_send(BackendEvent::TypingUsersUpdated {
                    room_id: format!("!burst{idx}:hs"),
                    users: vec![crate::domain::TypingUser {
                        user_id: format!("@u{idx}:hs"),
                        display_name: format!("User {idx}"),
                    }],
                })
                .expect("queue typing event");
        }
        // Edge events with deterministic FIFO payloads.
        for idx in 0..3 {
            evt_tx
                .try_send(BackendEvent::MessageDeliveryFailed {
                    room_id: format!("!burst{idx}:hs"),
                    client_txn_id: format!("txn-{idx}"),
                    error: format!("boom-{idx}"),
                })
                .expect("queue delivery failure");
        }

        let mut state_changed_snapshots = 0usize;
        let mut error_messages = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while error_messages.len() < 3 && tokio::time::Instant::now() < deadline {
            let evt = tokio::time::timeout(Duration::from_millis(200), bridge.evt_rx.recv_async())
                .await
                .expect("timed out waiting for coalesced events")
                .expect("evt stream closed");
            match evt {
                CoreEvent::StateChanged(snap) => {
                    state_changed_snapshots += 1;
                    if error_messages.is_empty() {
                        for idx in 0..12 {
                            assert_eq!(
                                snap.typing_users_for(&format!("!burst{idx}:hs")).len(),
                                1,
                                "all queued mutations must be in the single snapshot"
                            );
                        }
                    }
                }
                CoreEvent::ErrorOccurred { message, .. } => {
                    error_messages.push(message);
                }
                _ => {}
            }
        }

        assert_eq!(state_changed_snapshots, 1);
        assert_eq!(
            error_messages,
            vec![
                "boom-0".to_owned(),
                "boom-1".to_owned(),
                "boom-2".to_owned()
            ]
        );

        bridge
            .cmd_tx
            .send_async(CoreCommand::Shutdown)
            .await
            .expect("send Shutdown");
        actor_handle.await.expect("actor exits cleanly");
    }

    #[tokio::test]
    async fn core_actor_shutdown_unblocks_when_ui_event_channel_is_full() {
        let initial = AppState::empty_logged_out();
        let (ui_bridge, worker_endpoints) = create_bridge();
        let fill_evt_tx = worker_endpoints.evt_tx.clone();
        for idx in 0..crate::actor::BOUNDED_CHANNEL_CAPACITY {
            fill_evt_tx
                .try_send(CoreEvent::ErrorOccurred {
                    scope: "fill".to_owned(),
                    message: format!("queued-{idx}"),
                })
                .expect("fill UI event channel");
        }
        let backend = Arc::new(MockMatrixBackend::default());
        let actor_handle = tokio::spawn(run_core_actor(
            initial,
            Arc::clone(&backend),
            worker_endpoints,
        ));

        ui_bridge.send(CoreCommand::SetLayout(LayoutMode::LayoutB));

        let start = tokio::time::Instant::now();
        ui_bridge.request_shutdown();
        tokio::time::timeout(Duration::from_secs(2), actor_handle)
            .await
            .expect("actor must exit promptly when shutdown is requested")
            .expect("actor task join");
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "actor exit took {:?}",
            start.elapsed()
        );
        drop(fill_evt_tx);
    }

    #[tokio::test]
    async fn core_actor_drain_shutdown_bounds_stalled_effect_and_wipes_private_cache() {
        let initial = AppState::empty_logged_out();
        let cache = SplitMediaCache::new_ephemeral_ram_only();
        let stats = cache.put_private("!r:hs", "$e1", "secret.png", "image/png", b"secret-bytes");
        assert!(stats.private_ram_bytes_used > 0);

        let (ui_bridge, worker_endpoints) = create_bridge();
        let backend = Arc::new(MockMatrixBackend::default());
        backend.stall_create_space.store(true, Ordering::SeqCst);
        let actor_handle = tokio::spawn(run_core_actor_with_cache(
            initial,
            Arc::clone(&backend),
            Arc::clone(&cache),
            worker_endpoints,
        ));

        ui_bridge.send(CoreCommand::CreateSpace {
            name: "Stalled".to_owned(),
            topic: None,
            invite_user_ids: Vec::new(),
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if backend
                    .recorded_space_ops
                    .lock()
                    .expect("lock recorded_space_ops")
                    .iter()
                    .any(|op| op.starts_with("create:"))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("stalled CreateSpace effect should start");

        let start = tokio::time::Instant::now();
        ui_bridge.send(CoreCommand::Shutdown);
        tokio::time::timeout(Duration::from_secs(4), actor_handle)
            .await
            .expect("actor must exit within bounded shutdown budget")
            .expect("actor task join");
        assert!(
            start.elapsed() < Duration::from_millis(3_500),
            "bounded shutdown took {:?}",
            start.elapsed()
        );
        assert_eq!(cache.stats().private_ram_bytes_used, 0);
    }

    #[tokio::test]
    async fn actor_dm_unlock_emits_state_changed_on_member_join_and_peer_message() {
        use std::collections::BTreeMap;

        use crate::domain::{
            DeliveryState, DmPeerStatus, RoomItem, RoomKind, SecretString, TimelineEventItem,
            TimelinePayload, SYNTHETIC_DM_SPACE_ID,
        };

        let initial = AppState::empty_logged_out();
        let (ui_bridge, worker_endpoints) = create_bridge();
        let backend = Arc::new(MockMatrixBackend::default());
        let actor_handle = tokio::spawn(run_core_actor(
            initial,
            Arc::clone(&backend),
            worker_endpoints,
        ));

        ui_bridge.send(CoreCommand::Login {
            homeserver_url: "http://localhost:8008".to_owned(),
            username: "alice".to_owned(),
            password: SecretString::new("pw"),
            store_dir: PathBuf::from("/tmp/mock_dm_unlock"),
            store_passphrase: SecretString::new("pass"),
        });
        let _ = wait_for_actor_state(&ui_bridge.evt_rx, |s| s.auth.user_id().is_some()).await;
        let backend_evt_tx = backend
            .evt_tx
            .lock()
            .expect("lock evt_tx")
            .clone()
            .expect("backend evt_tx installed on login");

        let dm_room = RoomItem {
            id: "!dm-live:hs".to_owned(),
            space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
            name: "Bob".to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_direct: true,
            dm_peer_mxid: Some("@bob:hs".to_owned()),
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: None,
        };
        let mut invited_statuses = BTreeMap::new();
        invited_statuses.insert("!dm-live:hs".to_owned(), DmPeerStatus::Invited);
        backend_evt_tx
            .send_async(BackendEvent::TopologyUpdated {
                spaces: Vec::new(),
                rooms: vec![dm_room.clone()],
                space_topics: BTreeMap::new(),
                space_unjoined_rooms: BTreeMap::new(),
                dm_peer_statuses: invited_statuses.clone(),
            })
            .await
            .expect("send invited topology");

        let s_invited = wait_for_actor_state(&ui_bridge.evt_rx, |s| {
            s.dm_peer_status("!dm-live:hs") == Some(DmPeerStatus::Invited)
        })
        .await;
        assert_eq!(
            s_invited.dm_peer_status("!dm-live:hs"),
            Some(DmPeerStatus::Invited)
        );

        // Path A: live `m.room.member` join reflected via TopologyUpdated emits StateChanged -> Joined.
        let mut joined_statuses = BTreeMap::new();
        joined_statuses.insert("!dm-live:hs".to_owned(), DmPeerStatus::Joined);
        backend_evt_tx
            .send_async(BackendEvent::TopologyUpdated {
                spaces: Vec::new(),
                rooms: vec![dm_room.clone()],
                space_topics: BTreeMap::new(),
                space_unjoined_rooms: BTreeMap::new(),
                dm_peer_statuses: joined_statuses,
            })
            .await
            .expect("send joined topology");
        let s_joined = wait_for_actor_state(&ui_bridge.evt_rx, |s| {
            s.dm_peer_status("!dm-live:hs") == Some(DmPeerStatus::Joined)
        })
        .await;
        assert_eq!(
            s_joined.dm_peer_status("!dm-live:hs"),
            Some(DmPeerStatus::Joined)
        );

        // Path B: even if member state lags back on Invited, a live message from the peer
        // immediately emits StateChanged with DmPeerStatus::Joined and unlocks SendMessage.
        backend_evt_tx
            .send_async(BackendEvent::TopologyUpdated {
                spaces: Vec::new(),
                rooms: vec![dm_room],
                space_topics: BTreeMap::new(),
                space_unjoined_rooms: BTreeMap::new(),
                dm_peer_statuses: invited_statuses,
            })
            .await
            .expect("send lagging invited topology");
        let _ = wait_for_actor_state(&ui_bridge.evt_rx, |s| {
            s.dm_peer_status("!dm-live:hs") == Some(DmPeerStatus::Invited)
        })
        .await;

        backend_evt_tx
            .send_async(BackendEvent::TimelineDiff {
                room_id: "!dm-live:hs".to_owned(),
                items: vec![TimelineEventItem {
                    event_id: "$peer-hi".to_owned(),
                    room_id: "!dm-live:hs".to_owned(),
                    sender: "@bob:hs".to_owned(),
                    sender_display_name: Some("Bob".to_owned()),
                    timestamp_ms: 4_200,
                    formatted_time: "00:00:04".to_owned(),
                    payload: TimelinePayload::Text {
                        body: "hi there".to_owned(),
                        inline_emotes: std::collections::BTreeMap::new(),
                    },
                    in_reply_to: None,
                    thread_root_id: None,
                    thread_summary: None,
                    reactions: Vec::new(),
                    is_encrypted: true,
                    delivery: DeliveryState::Sent,
                    is_edited: false,
                    latest_edit_ts_ms: None,
                }],
                prepend_history: false,
                has_more_back: None,
            })
            .await
            .expect("send peer timeline message");

        let s_healed = wait_for_actor_state(&ui_bridge.evt_rx, |s| {
            s.dm_peer_status("!dm-live:hs") == Some(DmPeerStatus::Joined)
        })
        .await;
        assert_eq!(
            s_healed.dm_peer_status("!dm-live:hs"),
            Some(DmPeerStatus::Joined)
        );

        ui_bridge.send(CoreCommand::Shutdown);
        let _ = actor_handle.await;
    }

    #[tokio::test]
    async fn actor_space_cascade_invite_and_moderation_surface_partial_failures() {
        let backend = Arc::new(MockMatrixBackend::default());
        let space_id = "!sp:localhost:8008".to_owned();
        let child_ok = "!c1:localhost:8008".to_owned();
        let child_fail = "!c2:localhost:8008".to_owned();
        {
            let mut members = backend.mock_room_members.lock().expect("lock members");
            members.insert(
                space_id.clone(),
                crate::domain::RoomMembersSnapshot {
                    local_power_level: 100,
                    invite_level: 0,
                    kick_level: 50,
                    ban_level: 50,
                    ..Default::default()
                },
            );
            members.insert(
                child_ok.clone(),
                crate::domain::RoomMembersSnapshot {
                    local_power_level: 100,
                    invite_level: 0,
                    kick_level: 50,
                    ban_level: 50,
                    ..Default::default()
                },
            );
        }
        backend
            .fail_invite_rooms
            .lock()
            .expect("lock fail_invite_rooms")
            .insert(child_fail.clone());

        let (bridge, endpoints) = create_bridge();
        let mut initial = AppState::empty_logged_out();
        initial.auth = AuthState::LoggedIn(SessionMeta {
            homeserver_url: "http://localhost:8008".to_owned(),
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: true,
        });
        let actor_handle = tokio::spawn(run_core_actor(initial, Arc::clone(&backend), endpoints));

        bridge
            .cmd_tx
            .send_async(CoreCommand::InviteUserToSpace {
                space_id: space_id.clone(),
                user_id: "@bob:localhost:8008".to_owned(),
                child_room_ids: vec![child_ok.clone(), child_fail.clone()],
            })
            .await
            .expect("send InviteUserToSpace");

        let state_after =
            wait_for_actor_state(&bridge.evt_rx, |s| s.last_space_cascade_report.is_some()).await;
        let report = state_after
            .last_space_cascade_report
            .as_ref()
            .expect("cascade report");
        assert_eq!(report.space_id, space_id);
        assert_eq!(report.target_user_id, "@bob:localhost:8008");
        assert_eq!(report.succeeded_rooms, vec![child_ok]);
        assert_eq!(report.failed_rooms.len(), 1);
        assert_eq!(report.failed_rooms[0].room_id, child_fail);
        assert!(report.has_failures());

        bridge.send(CoreCommand::Shutdown);
        let _ = actor_handle.await;
    }

    #[tokio::test]
    async fn actor_bulk_redact_aggregates_partial_failures_and_updates_timeline() {
        use crate::domain::{
            DeliveryState, RoomMembersSnapshot, TimelineEventItem, TimelinePayload,
        };

        let room_id = "!bulk-mod:localhost:8008".to_owned();
        let backend = Arc::new(MockMatrixBackend::default());
        let (bridge, endpoints) = create_bridge();

        let mut initial = AppState::empty_logged_out();
        initial.auth = AuthState::LoggedIn(SessionMeta {
            homeserver_url: "http://localhost:8008".to_owned(),
            user_id: "@admin:localhost:8008".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: true,
        });
        initial.reduce_backend_event(BackendEvent::RoomMembersUpdated {
            room_id: room_id.clone(),
            snapshot: RoomMembersSnapshot {
                local_power_level: 100,
                redact_level: 50,
                ..Default::default()
            },
        });
        let mk_ev = |eid: &str, sender: &str, ts: u64| TimelineEventItem {
            event_id: eid.to_owned(),
            room_id: room_id.clone(),
            sender: sender.to_owned(),
            sender_display_name: None,
            timestamp_ms: ts,
            formatted_time: "00:00".to_owned(),
            payload: TimelinePayload::Text {
                body: format!("msg {eid}"),
                inline_emotes: std::collections::BTreeMap::new(),
            },
            in_reply_to: None,
            thread_root_id: None,
            thread_summary: None,
            reactions: Vec::new(),
            is_encrypted: false,
            delivery: DeliveryState::Sent,
            is_edited: false,
            latest_edit_ts_ms: None,
        };
        initial.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: room_id.clone(),
            items: vec![
                mk_ev("$m1", "@spam:localhost:8008", 1),
                mk_ev("$m2", "@spam:localhost:8008", 2),
                mk_ev("$m3", "@admin:localhost:8008", 3),
            ],
            prepend_history: false,
            has_more_back: None,
        });

        let actor_handle = tokio::spawn(run_core_actor(initial, Arc::clone(&backend), endpoints));

        bridge
            .cmd_tx
            .send_async(CoreCommand::RedactUserRecentMessages {
                room_id: room_id.clone(),
                user_id: "@spam:localhost:8008".to_owned(),
                limit: Some(20),
                reason: Some("spam".to_owned()),
            })
            .await
            .expect("send RedactUserRecentMessages");

        let after =
            wait_for_actor_state(&bridge.evt_rx, |s| s.last_bulk_redact_report.is_some()).await;
        let report = after
            .last_bulk_redact_report
            .as_ref()
            .expect("bulk redact report");
        assert_eq!(report.attempted, 2);
        assert_eq!(report.removed, 2);
        assert_eq!(report.failed, 0);
        assert_eq!(report.summary, "Removed 2 of 2 messages");
        let tl = &after.timelines[&room_id].items;
        assert!(matches!(tl[0].payload, TimelinePayload::Redacted));
        assert!(matches!(tl[1].payload, TimelinePayload::Redacted));
        assert!(!matches!(tl[2].payload, TimelinePayload::Redacted));

        bridge.send(CoreCommand::Shutdown);
        let _ = actor_handle.await;
    }

    #[tokio::test]
    async fn actor_security_privacy_round_trip_history_guest_acl_and_knock_queue() {
        use crate::domain::{
            KnockedMemberItem, RoomHistoryVisibility, RoomJoinRuleMode, RoomMembersSnapshot,
            RoomServerAcl, RoomSettingsPermissions, RoomSettingsSnapshot,
        };

        let room_id = "!sec-room:localhost:8008".to_owned();
        let backend = Arc::new(MockMatrixBackend::default());
        backend.mock_room_settings.lock().expect("lock").insert(
            room_id.clone(),
            RoomSettingsSnapshot {
                room_id: room_id.clone(),
                name: "Security".to_owned(),
                topic: String::new(),
                avatar_url: None,
                join_rule: RoomJoinRuleMode::Public,
                canonical_alias: None,
                alt_aliases: Vec::new(),
                is_encrypted: false,
                history_visibility: RoomHistoryVisibility::Shared,
                guest_access: false,
                server_acl: None,
                room_version: Some("11".to_owned()),
                supports_knock: true,
                supports_knock_restricted: true,
                permissions: RoomSettingsPermissions {
                    can_edit_name: true,
                    can_edit_topic: true,
                    can_edit_avatar: true,
                    can_edit_join_rules: true,
                    can_edit_aliases: true,
                    can_enable_encryption: true,
                    can_edit_power_levels: true,
                    can_edit_history_visibility: true,
                    can_edit_guest_access: true,
                    can_edit_server_acl: true,
                },
                local_power_level: 100,
                power_levels: crate::domain::RoomPowerLevelsPolicy::default(),
            },
        );
        backend.mock_room_members.lock().expect("lock").insert(
            room_id.clone(),
            RoomMembersSnapshot {
                knocked_members: vec![
                    KnockedMemberItem {
                        user_id: "@approveme:localhost:8008".to_owned(),
                        display_name: "Approve Me".to_owned(),
                        avatar_url: None,
                        reason: Some("Colleague".to_owned()),
                        power_level: 0,
                    },
                    KnockedMemberItem {
                        user_id: "@denyme:localhost:8008".to_owned(),
                        display_name: "Deny Me".to_owned(),
                        avatar_url: None,
                        reason: Some("Spam".to_owned()),
                        power_level: 0,
                    },
                ],
                local_power_level: 100,
                invite_level: 0,
                kick_level: 50,
                ban_level: 50,
                ..Default::default()
            },
        );
        backend
            .knock_required_rooms
            .lock()
            .expect("lock")
            .insert("#knock-only:localhost:8008".to_owned());

        let mut initial = AppState::empty_logged_out();
        initial.auth = AuthState::LoggedIn(SessionMeta {
            homeserver_url: "https://localhost:8008".to_owned(),
            user_id: "@admin:localhost:8008".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: true,
        });

        let (bridge, endpoints) = create_bridge();
        let actor_handle = tokio::spawn(run_core_actor(initial, Arc::clone(&backend), endpoints));

        // 1. UpdateRoomHistoryVisibility, UpdateRoomGuestAccess, UpdateRoomServerAcl round-trip.
        bridge
            .cmd_tx
            .send_async(CoreCommand::UpdateRoomHistoryVisibility {
                room_id: room_id.clone(),
                history_visibility: RoomHistoryVisibility::Joined,
            })
            .await
            .unwrap();
        wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_settings_for(&room_id)
                .is_some_and(|snap| snap.history_visibility == RoomHistoryVisibility::Joined)
        })
        .await;

        bridge
            .cmd_tx
            .send_async(CoreCommand::UpdateRoomGuestAccess {
                room_id: room_id.clone(),
                guest_access: true,
            })
            .await
            .unwrap();
        wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_settings_for(&room_id)
                .is_some_and(|snap| snap.guest_access)
        })
        .await;

        bridge
            .cmd_tx
            .send_async(CoreCommand::UpdateRoomServerAcl {
                room_id: room_id.clone(),
                allow: vec!["*".to_owned()],
                deny: vec!["evil.example".to_owned()],
                allow_ip_literals: true,
            })
            .await
            .unwrap();
        wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_settings_for(&room_id).is_some_and(|snap| {
                snap.server_acl
                    == Some(RoomServerAcl {
                        allow: vec!["*".to_owned()],
                        deny: vec!["evil.example".to_owned()],
                        allow_ip_literals: true,
                    })
            })
        })
        .await;

        // 2. Knock queue approve (invite) & deny (kick) remove users from knocked_members live.
        bridge
            .cmd_tx
            .send_async(CoreCommand::InviteUserToRoom {
                room_id: room_id.clone(),
                user_id: "@approveme:localhost:8008".to_owned(),
            })
            .await
            .unwrap();
        wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_members_for(&room_id)
                .is_some_and(|snap| snap.knocked_members.len() == 1)
        })
        .await;

        bridge
            .cmd_tx
            .send_async(CoreCommand::KickUser {
                room_id: room_id.clone(),
                user_id: "@denyme:localhost:8008".to_owned(),
                reason: Some("Join request denied".to_owned()),
            })
            .await
            .unwrap();
        wait_for_actor_state(&bridge.evt_rx, |s| {
            s.room_members_for(&room_id)
                .is_some_and(|snap| snap.knocked_members.is_empty())
        })
        .await;

        // 3. Requester JoinRoom -> KnockRequired -> KnockRoom -> knocked_room_ids.
        bridge
            .cmd_tx
            .send_async(CoreCommand::JoinRoom {
                room_id: "#knock-only:localhost:8008".to_owned(),
            })
            .await
            .unwrap();
        let prompted = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.pending_knock_prompt
                .as_ref()
                .is_some_and(|p| p.target == "#knock-only:localhost:8008")
        })
        .await;
        assert!(prompted.pending_knock_prompt.is_some());

        bridge
            .cmd_tx
            .send_async(CoreCommand::KnockRoom {
                room_id_or_alias: "#knock-only:localhost:8008".to_owned(),
                via: vec!["localhost:8008".to_owned()],
                reason: Some("Please add me".to_owned()),
            })
            .await
            .unwrap();
        let knocked = wait_for_actor_state(&bridge.evt_rx, |s| {
            s.knocked_room_ids.contains("#knock-only:localhost:8008")
                && s.pending_knock_prompt.is_none()
        })
        .await;
        assert!(knocked
            .knocked_room_ids
            .contains("#knock-only:localhost:8008"));

        bridge.send(CoreCommand::Shutdown);
        let _ = actor_handle.await;
    }

    #[test]
    fn reduce_actor_backend_event_forwards_call_moderation_updates_to_sink() {
        use super::{reduce_actor_backend_event, LocalCallModerationUpdate};

        let mut state = AppState::empty_logged_out();
        let mut pack_coord = PackCoordinator::default();
        let mut suppress_draft_sink = false;
        let (tx, rx) = flume::bounded::<LocalCallModerationUpdate>(8);

        let _ = reduce_actor_backend_event(
            &mut state,
            BackendEvent::RoomMembersUpdated {
                room_id: "!voice:hs".to_owned(),
                snapshot: crate::domain::RoomMembersSnapshot {
                    local_power_level: -1,
                    events_default: 0,
                    call_member_level: -1,
                    call_member_explicit: true,
                    ..Default::default()
                },
            },
            &mut pack_coord,
            &mut suppress_draft_sink,
            Some(&tx),
        );
        assert_eq!(
            rx.try_recv().expect("PowerLevelsUpdated forwarded"),
            LocalCallModerationUpdate::PowerLevelsUpdated {
                room_id: "!voice:hs".to_owned(),
                local_power_level: -1,
                events_default: 0,
                call_member_level: -1,
            }
        );

        let _ = reduce_actor_backend_event(
            &mut state,
            BackendEvent::LocalRoomMembershipRevoked {
                room_id: "!voice:hs".to_owned(),
                banned: true,
                reason: Some("Removed by moderator".to_owned()),
            },
            &mut pack_coord,
            &mut suppress_draft_sink,
            Some(&tx),
        );
        assert_eq!(
            rx.try_recv().expect("MembershipRevoked forwarded"),
            LocalCallModerationUpdate::MembershipRevoked {
                room_id: "!voice:hs".to_owned(),
                banned: true,
                reason: Some("Removed by moderator".to_owned()),
            }
        );

        let _ = reduce_actor_backend_event(
            &mut state,
            BackendEvent::LocalCallForceDisconnected {
                room_id: "!general:hs".to_owned(),
                moderator_id: "@mod:hs".to_owned(),
                reason: Some("Disconnected from call".to_owned()),
            },
            &mut pack_coord,
            &mut suppress_draft_sink,
            Some(&tx),
        );
        assert_eq!(
            rx.try_recv().expect("CallMembershipRedacted forwarded"),
            LocalCallModerationUpdate::CallMembershipRedacted {
                room_id: "!general:hs".to_owned(),
                moderator_id: "@mod:hs".to_owned(),
                reason: Some("Disconnected from call".to_owned()),
            }
        );

        let _ = reduce_actor_backend_event(
            &mut state,
            BackendEvent::LocalRoomPowerLevelsUpdated {
                room_id: "!cold:hs".to_owned(),
                local_power_level: -1,
                events_default: 0,
                call_member_level: -1,
            },
            &mut pack_coord,
            &mut suppress_draft_sink,
            Some(&tx),
        );
        assert_eq!(
            rx.try_recv()
                .expect("cold-join PowerLevelsUpdated forwarded"),
            LocalCallModerationUpdate::PowerLevelsUpdated {
                room_id: "!cold:hs".to_owned(),
                local_power_level: -1,
                events_default: 0,
                call_member_level: -1,
            }
        );
    }

    #[tokio::test]
    async fn core_actor_single_shot_expiry_timer_prunes_zombie_and_disarms_without_sync() {
        let mut initial = AppState::default();
        let now_ms = crate::state::current_unix_ms();
        initial.rooms = Arc::new(vec![crate::domain::RoomItem {
            id: "!voice:hs".to_owned(),
            space_id: "!sp:hs".to_owned(),
            name: "Voice".to_owned(),
            topic: String::new(),
            kind: crate::domain::RoomKind::Voice,
            is_direct: false,
            dm_peer_mxid: None,
            is_encrypted: false,
            is_invited: false,
            unread_count: 0,
            active_participants: 1,
            last_activity_ts: None,
        }]);
        // Member expiring in 50 ms: clamped to 1 s minimum wake-up, then pruned automatically
        // with zero incoming Matrix sync events.
        initial.active_call_members.insert(
            "!voice:hs".to_owned(),
            vec![crate::state::ActiveCallMember {
                user_id: "@zombie:hs".to_owned(),
                device_id: "ZDEV".to_owned(),
                created_ts_ms: now_ms.saturating_sub(1_000),
                expires_ms: 1_050,
                display_name: Some("Zombie".to_owned()),
                avatar_url: None,
            }],
        );

        let (bridge, endpoints) = create_bridge();
        let backend = Arc::new(crate::backend::NoopMatrixBackend);
        let handle = tokio::spawn(run_core_actor(initial, backend, endpoints));

        // Wait up to 3 s for the single-shot expiry wake-up to prune `@zombie:hs` and emit
        // a StateChanged snapshot with empty `active_call_members`.
        let pruned_state = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(CoreEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st.active_call_members.is_empty() {
                        break st;
                    }
                }
            }
        })
        .await
        .expect("single-shot expiry timer must prune zombie without incoming sync");

        assert!(pruned_state.active_call_members.is_empty());
        assert_eq!(pruned_state.rooms[0].active_participants, 0);
        assert_eq!(pruned_state.next_call_expiry_deadline_ms(), None);

        bridge.send(CoreCommand::Shutdown);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("core actor exits cleanly")
            .expect("core actor join");
    }

    #[tokio::test]
    async fn actor_shutdown_and_logout_offline_publish_respects_status_and_presence_disabled() {
        use std::sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Mutex as StdMutex,
        };

        use crate::domain::SelectableUserStatus;

        #[derive(Default)]
        struct PresenceRecordingBackend {
            saved_account_data: StdMutex<Option<SelectableUserStatus>>,
            presence_puts: StdMutex<Vec<String>>,
            shutdown_offline_calls: AtomicUsize,
            simulate_presence_disabled_403: AtomicBool,
            presence_api_disabled_latched: AtomicBool,
        }

        impl MatrixBackend for PresenceRecordingBackend {
            async fn discover_homeserver_auth(
                &self,
                _input: &str,
            ) -> Result<crate::domain::HomeserverAuthDiscovery, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn start_oauth_login(
                &self,
                _cfg: OAuthLoginConfig,
                _evt_tx: flume::Sender<BackendEvent>,
            ) -> Result<crate::domain::SessionMeta, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn cancel_oauth_login(&self) -> Result<(), BackendError> {
                Ok(())
            }
            async fn login(
                &self,
                _cfg: LoginConfig,
                _evt_tx: flume::Sender<BackendEvent>,
            ) -> Result<crate::domain::SessionMeta, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn restore_session(
                &self,
                _cfg: RestoreConfig,
                _evt_tx: flume::Sender<BackendEvent>,
            ) -> Result<crate::domain::SessionMeta, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn logout(&self) -> Result<(), BackendError> {
                Ok(())
            }
            async fn create_space(
                &self,
                _name: String,
                _topic: Option<String>,
                _invite_user_ids: Vec<String>,
            ) -> Result<String, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn update_space_profile(
                &self,
                _space_id: &str,
                _name: Option<String>,
                _topic: Option<String>,
            ) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn set_space_avatar(
                &self,
                _space_id: &str,
                _path: PathBuf,
            ) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn add_room_to_space(
                &self,
                _space_id: &str,
                _room_id: &str,
            ) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn remove_room_from_space(
                &self,
                _space_id: &str,
                _room_id: &str,
            ) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn leave_space(&self, _space_id: &str) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn fetch_space_hierarchy(
                &self,
                _space_id: &str,
            ) -> Result<Vec<crate::domain::SpaceChildPreview>, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn create_room(&self, _req: CreateRoomRequest) -> Result<String, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn join_room(&self, _room_id_or_alias: &str) -> Result<String, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn join_space_room(
                &self,
                _room_id: &str,
                _via: &[String],
            ) -> Result<String, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn leave_room(&self, _room_id: &str) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn search_users(
                &self,
                _query: &str,
                _limit: u32,
            ) -> Result<Vec<crate::domain::UserSearchResult>, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn start_direct_message(&self, _user_id: &str) -> Result<String, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn accept_invite(&self, _room_id: &str) -> Result<String, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn decline_invite(&self, _room_id: &str) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn fetch_room_members(
                &self,
                _room_id: &str,
            ) -> Result<crate::domain::RoomMembersSnapshot, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn invite_user_to_room(
                &self,
                _room_id: &str,
                _user_id: &str,
            ) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn kick_user(
                &self,
                _room_id: &str,
                _user_id: &str,
                _reason: Option<String>,
            ) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn ban_user(
                &self,
                _room_id: &str,
                _user_id: &str,
                _reason: Option<String>,
            ) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn fetch_room_settings(
                &self,
                _room_id: &str,
            ) -> Result<crate::domain::RoomSettingsSnapshot, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn update_room_profile(
                &self,
                _room_id: &str,
                _name: String,
                _topic: Option<String>,
            ) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn set_room_avatar(
                &self,
                _room_id: &str,
                _file_path: PathBuf,
            ) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn update_room_join_rule(
                &self,
                _room_id: &str,
                _join_rule: crate::domain::RoomJoinRuleMode,
            ) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn manage_room_alias(
                &self,
                _room_id: &str,
                _action: crate::domain::RoomAliasAction,
            ) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn enable_room_encryption(&self, _room_id: &str) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn paginate_back(
                &self,
                _room_id: &str,
                _limit: u16,
            ) -> Result<crate::backend::PaginatedBatch, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn send_message(&self, _req: SendMessageRequest) -> Result<String, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn edit_message(&self, _req: EditMessageRequest) -> Result<String, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn redact_message(
                &self,
                _room_id: &str,
                _target_event_id: &str,
                _reason: Option<String>,
            ) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn toggle_reaction(
                &self,
                _room_id: &str,
                _target_event_id: &str,
                _key: &str,
            ) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn send_attachment(
                &self,
                _req: SendAttachmentRequest,
            ) -> Result<String, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn download_attachment(
                &self,
                _room_id: &str,
                _event_id: &str,
            ) -> Result<crate::backend::DownloadedAttachment, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn recover_encryption(
                &self,
                _recovery_key: crate::domain::SecretString,
                _fix_backup: bool,
            ) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn enable_recovery(
                &self,
                _passphrase: Option<crate::domain::SecretString>,
            ) -> Result<crate::domain::SecretString, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn bootstrap_cross_signing(
                &self,
                _password: Option<crate::domain::SecretString>,
            ) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn request_user_verification(
                &self,
                _user_id: &str,
            ) -> Result<String, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn request_device_verification(
                &self,
                _user_id: &str,
                _device_id: &str,
            ) -> Result<String, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn accept_verification(&self, _flow_id: &str) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn confirm_sas(&self, _flow_id: &str) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn mismatch_sas(&self, _flow_id: &str) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn cancel_verification(&self, _flow_id: &str) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn download_public_media(
                &self,
                _mxc_uri: &str,
            ) -> Result<(String, Vec<u8>), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn put_room_image_pack(
                &self,
                _target_id: &str,
                _state_key: &str,
                _pack: Option<ImagePack>,
            ) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn upload_public_media(
                &self,
                _mime_type: &str,
                _bytes: Vec<u8>,
            ) -> Result<String, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn put_room_soundboard(
                &self,
                _target_id: &str,
                _state_key: &str,
                _pack: Option<SoundboardPack>,
            ) -> Result<(), BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn send_sticker(&self, _req: SendStickerRequest) -> Result<String, BackendError> {
                Err(BackendError::NotAuthenticated)
            }
            async fn set_user_status(
                &self,
                status: SelectableUserStatus,
            ) -> Result<(), BackendError> {
                // Account data persistence always succeeds even if presence API is disabled.
                *self.saved_account_data.lock().unwrap() = Some(status);
                if !self.presence_api_disabled_latched.load(Ordering::Relaxed) {
                    if self.simulate_presence_disabled_403.load(Ordering::Relaxed) {
                        if crate::domain::is_presence_api_disabled_error(
                            Some(403),
                            Some("M_UNRECOGNIZED"),
                            "presence disabled",
                        ) {
                            self.presence_api_disabled_latched
                                .store(true, Ordering::Relaxed);
                        }
                    } else {
                        let target = crate::domain::resolve_matrix_presence_target(status, false);
                        self.presence_puts.lock().unwrap().push(target.presence);
                    }
                }
                Ok(())
            }
            async fn publish_shutdown_offline(&self, _current_status: SelectableUserStatus) {
                self.shutdown_offline_calls.fetch_add(1, Ordering::SeqCst);
                // NEVER overwrites `saved_account_data`.
            }
        }

        let logged_in_state = |status: SelectableUserStatus| {
            let mut st = AppState::empty_logged_out();
            st.auth = crate::domain::AuthState::LoggedIn(crate::domain::SessionMeta {
                homeserver_url: "https://matrix.org".to_owned(),
                user_id: "@alice:matrix.org".to_owned(),
                device_id: "DEV1".to_owned(),
                cross_signing_ready: true,
            });
            st.user_status = status;
            st
        };

        // 1. Online -> DND -> Shutdown: publishes shutdown Offline WITHOUT overwriting saved DND.
        let backend_dnd = Arc::new(PresenceRecordingBackend::default());
        let (bridge, endpoints) = create_bridge();
        let handle = tokio::spawn(run_core_actor(
            logged_in_state(SelectableUserStatus::Online),
            Arc::clone(&backend_dnd),
            endpoints,
        ));
        bridge.send(CoreCommand::SetUserStatus(
            SelectableUserStatus::DoNotDisturb,
        ));
        let updated = tokio::time::timeout(Duration::from_secs(2), bridge.evt_rx.recv_async())
            .await
            .expect("state event")
            .expect("ok");
        assert!(matches!(
            updated,
            CoreEvent::StateChanged(ref st) if st.user_status == SelectableUserStatus::DoNotDisturb
        ));
        bridge.send(CoreCommand::Shutdown);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("actor exit")
            .expect("join");
        assert_eq!(
            *backend_dnd.saved_account_data.lock().unwrap(),
            Some(SelectableUserStatus::DoNotDisturb)
        );
        assert_eq!(backend_dnd.shutdown_offline_calls.load(Ordering::SeqCst), 1);

        // 2. Invisible -> Shutdown: skipped (0 calls).
        let backend_inv = Arc::new(PresenceRecordingBackend::default());
        let (bridge, endpoints) = create_bridge();
        let handle = tokio::spawn(run_core_actor(
            logged_in_state(SelectableUserStatus::Invisible),
            Arc::clone(&backend_inv),
            endpoints,
        ));
        bridge.send(CoreCommand::Shutdown);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("actor exit")
            .expect("join");
        assert_eq!(backend_inv.shutdown_offline_calls.load(Ordering::SeqCst), 0);

        // 3. Logged out -> Shutdown: skipped (0 calls).
        let backend_out = Arc::new(PresenceRecordingBackend::default());
        let (bridge, endpoints) = create_bridge();
        let handle = tokio::spawn(run_core_actor(
            AppState::empty_logged_out(),
            Arc::clone(&backend_out),
            endpoints,
        ));
        bridge.send(CoreCommand::Shutdown);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("actor exit")
            .expect("join");
        assert_eq!(backend_out.shutdown_offline_calls.load(Ordering::SeqCst), 0);

        // 4. Homeserver presence-disabled (403/M_UNRECOGNIZED): latches disabled flag silently
        //    while `dev.ratrix.presence` account data persistence continues working.
        let backend_403 = Arc::new(PresenceRecordingBackend::default());
        backend_403
            .simulate_presence_disabled_403
            .store(true, Ordering::Relaxed);
        let (bridge, endpoints) = create_bridge();
        let handle = tokio::spawn(run_core_actor(
            logged_in_state(SelectableUserStatus::Online),
            Arc::clone(&backend_403),
            endpoints,
        ));
        bridge.send(CoreCommand::SetUserStatus(
            SelectableUserStatus::DoNotDisturb,
        ));
        let _ = bridge.evt_rx.recv_async().await;
        bridge.send(CoreCommand::SetUserStatus(SelectableUserStatus::Invisible));
        let _ = bridge.evt_rx.recv_async().await;
        bridge.send(CoreCommand::Shutdown);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("actor exit")
            .expect("join");
        assert!(backend_403
            .presence_api_disabled_latched
            .load(Ordering::Relaxed));
        assert!(backend_403.presence_puts.lock().unwrap().is_empty());
        assert_eq!(
            *backend_403.saved_account_data.lock().unwrap(),
            Some(SelectableUserStatus::Invisible)
        );
    }
}
