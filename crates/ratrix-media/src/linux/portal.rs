#![forbid(unsafe_code)]

//! Linux XDG Desktop Portal integration (`ashpd` 0.14):
//! - `ScreenCast` portal for Wayland monitor/window picker, PipeWire `OwnedFd`, node ID, and `restore_token`.
//! - `GlobalShortcuts` portal for optional compositor-managed global Push-to-Talk.

use std::{
    future::Future,
    os::fd::OwnedFd,
    pin::Pin,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ashpd::desktop::{
    global_shortcuts::{GlobalShortcuts, NewShortcut},
    screencast::{CursorMode as PortalCursorMode, Screencast, SelectSourcesOptions, SourceType},
    PersistMode, ResponseError, Session,
};
use futures_util::StreamExt;
use tokio::sync::{oneshot, Mutex};

use crate::{
    error::MediaError,
    traits::{
        CaptureTargetKind, CursorMode, GlobalPttBackend, GlobalPttSession, PttEvent,
        PttShortcutSpec, ScreenCaptureMetadata, ScreenCaptureRequest, ScreenCaptureTarget,
        SessionController,
    },
};

const PTT_EVENT_CHANNEL_CAPACITY: usize = 64;

pub(crate) struct PortalScreenCastLease {
    pub pw_fd: OwnedFd,
    pub node_id: u32,
    pub metadata: ScreenCaptureMetadata,
    pub session: Session<Screencast>,
}

/// Single stream descriptor returned by an XDG Desktop Portal `ScreenCast` session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortalScreenCastStream {
    pub node_id: u32,
    pub metadata: ScreenCaptureMetadata,
}

/// Pure, unit-testable mapping plan for a `multiple: true` Dual-App ScreenCast portal response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DualPortalStreamPlan {
    /// Single `multiple: true` dialog returned `>= 2` streams: Stream 0 -> Slot A, Stream 1 -> Slot B.
    DualStreams {
        slot_a: PortalScreenCastStream,
        slot_b: PortalScreenCastStream,
    },
    /// Dialog returned only `1` stream (user selected one source or compositor ignored `multiple: true`);
    /// attach Stream 0 -> Slot A and open a second single-source picker ONLY for Slot B.
    SingleStreamFallback { slot_a: PortalScreenCastStream },
}

/// Maps the streams returned by a `multiple: true` XDG ScreenCast portal response into either a
/// ready Dual-App pair (zero second picker) or a single-stream fallback requiring a Slot B picker.
pub fn plan_dual_portal_streams(
    streams: &[PortalScreenCastStream],
) -> Result<DualPortalStreamPlan, MediaError> {
    match streams {
        [] => Err(MediaError::SourceUnavailable(
            "XDG ScreenCast portal returned zero streams".to_owned(),
        )),
        [only] => Ok(DualPortalStreamPlan::SingleStreamFallback {
            slot_a: only.clone(),
        }),
        [first, second, ..] => Ok(DualPortalStreamPlan::DualStreams {
            slot_a: first.clone(),
            slot_b: second.clone(),
        }),
    }
}

pub(crate) struct PortalScreenCastMultiLease {
    pub pw_fd: OwnedFd,
    pub streams: Vec<PortalScreenCastStream>,
    pub session: Session<Screencast>,
}

/// Opens a single-source XDG Desktop Portal `ScreenCast` session and returns the PipeWire remote
/// `OwnedFd`, primary stream node ID, negotiated metadata, and live `Session<Screencast>`.
pub(crate) async fn open_screencast_portal(
    req: &ScreenCaptureRequest,
) -> Result<PortalScreenCastLease, MediaError> {
    let mut lease = open_screencast_portal_inner(req, false).await?;
    let primary = lease.streams.drain(..).next().ok_or_else(|| {
        MediaError::SourceUnavailable("XDG ScreenCast portal returned zero streams".to_owned())
    })?;
    Ok(PortalScreenCastLease {
        pw_fd: lease.pw_fd,
        node_id: primary.node_id,
        metadata: primary.metadata,
        session: lease.session,
    })
}

/// Opens a `multiple: true` XDG Desktop Portal `ScreenCast` session so KDE/Wayland compositors
/// present ONE picker dialog where the user can check 2 windows/screens and click Share once.
pub(crate) async fn request_screencast_portal_multi(
    req: &ScreenCaptureRequest,
) -> Result<PortalScreenCastMultiLease, MediaError> {
    open_screencast_portal_inner(req, true).await
}

/// Opens a one-shot monitor-only (`allow_monitors: true, allow_windows: false`) XDG ScreenCast
/// portal picker with `persist_mode = 2` (`PersistMode::ExplicitlyRevoked`), extracts the
/// resulting `restore_token`, and immediately closes the portal session without spawning PipeWire.
pub async fn pick_wayland_monitor_restore_token() -> Result<Option<String>, MediaError> {
    let req = ScreenCaptureRequest {
        target: ScreenCaptureTarget::PortalPicker {
            allow_monitors: true,
            allow_windows: false,
        },
        persist_restore_token: true,
        restore_token: None,
        ..Default::default()
    };
    let lease = open_screencast_portal(&req).await?;
    let token = lease.metadata.restore_token.clone();
    let _ = lease.session.close().await;
    Ok(token)
}

async fn open_screencast_portal_inner(
    req: &ScreenCaptureRequest,
    multiple: bool,
) -> Result<PortalScreenCastMultiLease, MediaError> {
    tracing::info!(
        target = ?req.target,
        multiple,
        "ScreenCast portal session requested"
    );
    let proxy = Screencast::new().await.map_err(map_portal_error)?;
    let session = proxy
        .create_session(Default::default())
        .await
        .map_err(map_portal_error)?;

    let source_types = match req.target {
        ScreenCaptureTarget::PortalPicker {
            allow_monitors,
            allow_windows,
        } => {
            let mut flags = SourceType::empty();
            if allow_monitors {
                flags |= SourceType::MONITOR;
            }
            if allow_windows {
                flags |= SourceType::WINDOW;
            }
            if flags.is_empty() {
                SourceType::MONITOR | SourceType::WINDOW
            } else {
                flags
            }
        }
        ScreenCaptureTarget::MonitorId(_) => SourceType::MONITOR,
        ScreenCaptureTarget::WindowId(_) => SourceType::WINDOW,
    };

    let cursor_mode = match req.cursor_mode {
        CursorMode::Hidden => PortalCursorMode::HIDDEN,
        CursorMode::Embedded => PortalCursorMode::EMBEDDED,
        CursorMode::Metadata => PortalCursorMode::METADATA,
    };

    let persist_mode = if !multiple && req.persist_restore_token {
        PersistMode::ExplicitlyRevoked
    } else {
        PersistMode::DoNot
    };

    let mut select_opts = SelectSourcesOptions::default()
        .set_sources(source_types)
        .set_cursor_mode(cursor_mode)
        .set_multiple(multiple)
        .set_persist_mode(persist_mode);
    if !multiple {
        if let Some(token) = req.restore_token.as_deref() {
            select_opts = select_opts.set_restore_token(token);
        }
    }

    if let Err(err) = proxy.select_sources(&session, select_opts).await {
        let _ = session.close().await;
        return Err(map_portal_error(err));
    }

    let start_resp = match proxy.start(&session, None, Default::default()).await {
        Ok(req_handle) => match req_handle.response() {
            Ok(resp) => resp,
            Err(err) => {
                let _ = session.close().await;
                return Err(map_portal_error(err));
            }
        },
        Err(err) => {
            let _ = session.close().await;
            return Err(map_portal_error(err));
        }
    };

    let raw_streams = start_resp.streams();
    if raw_streams.is_empty() {
        let _ = session.close().await;
        return Err(MediaError::SourceUnavailable(
            "XDG ScreenCast portal returned zero streams".to_owned(),
        ));
    }

    let restore_token = if multiple {
        None
    } else {
        start_resp.restore_token().map(str::to_owned)
    };

    let streams: Vec<PortalScreenCastStream> = raw_streams
        .iter()
        .enumerate()
        .map(|(idx, s)| {
            let node_id = s.pipe_wire_node_id();
            let (width, height) = s
                .size()
                .map(|(w, h)| (u32::try_from(w).ok(), u32::try_from(h).ok()))
                .unwrap_or((None, None));
            let source_kind = match s.source_type() {
                Some(SourceType::WINDOW) => CaptureTargetKind::Window,
                Some(SourceType::MONITOR) => CaptureTargetKind::Monitor,
                _ => CaptureTargetKind::PortalPicker,
            };
            PortalScreenCastStream {
                node_id,
                metadata: ScreenCaptureMetadata {
                    source_kind,
                    width,
                    height,
                    restore_token: if idx == 0 {
                        restore_token.clone()
                    } else {
                        None
                    },
                },
            }
        })
        .collect();

    let pw_fd = match proxy
        .open_pipe_wire_remote(&session, Default::default())
        .await
    {
        Ok(fd) => fd,
        Err(err) => {
            let _ = session.close().await;
            return Err(map_portal_error(err));
        }
    };

    let node_ids: Vec<u32> = streams.iter().map(|s| s.node_id).collect();
    tracing::info!(
        multiple,
        stream_count = streams.len(),
        node_ids = ?node_ids,
        has_restore_token = restore_token.is_some(),
        "XDG ScreenCast portal session started"
    );

    Ok(PortalScreenCastMultiLease {
        pw_fd,
        streams,
        session,
    })
}

/// Linux Wayland global Push-to-Talk backend via `org.freedesktop.portal.GlobalShortcuts`.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxGlobalPtt;

struct PortalPttController {
    stop_tx: Arc<std::sync::Mutex<Option<oneshot::Sender<()>>>>,
    task_handle: Option<tokio::task::JoinHandle<()>>,
    session: Arc<Mutex<Option<Session<GlobalShortcuts>>>>,
}

impl SessionController for PortalPttController {
    fn signal_stop(&self) {
        if let Ok(mut guard) = self.stop_tx.lock() {
            if let Some(tx) = guard.take() {
                let _ = tx.send(());
            }
        }
    }

    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = Result<(), MediaError>> + Send + '_>> {
        Box::pin(async move {
            self.signal_stop();
            let shutdown = async {
                if let Some(handle) = self.task_handle.take() {
                    let _ = handle.await;
                }
                if let Some(sess) = self.session.lock().await.take() {
                    let _ = sess.close().await;
                }
            };
            if tokio::time::timeout(Duration::from_millis(1_000), shutdown)
                .await
                .is_err()
            {
                tracing::warn!("Timed out waiting for portal GlobalShortcuts session to shut down");
            }
            Ok(())
        })
    }
}

impl GlobalPttBackend for LinuxGlobalPtt {
    async fn start(&self, shortcut: PttShortcutSpec) -> Result<GlobalPttSession, MediaError> {
        let proxy = GlobalShortcuts::new().await.map_err(|err| {
            MediaError::Unsupported(format!(
                "XDG GlobalShortcuts portal unavailable on this compositor: {err}"
            ))
        })?;
        let session = proxy
            .create_session(Default::default())
            .await
            .map_err(map_portal_error)?;

        let mut new_shortcut = NewShortcut::new(shortcut.id.clone(), shortcut.description.clone());
        if let Some(trigger) = shortcut.preferred_trigger.as_deref() {
            new_shortcut = new_shortcut.preferred_trigger(trigger);
        }

        let bind_resp = match proxy
            .bind_shortcuts(&session, &[new_shortcut], None, Default::default())
            .await
        {
            Ok(req) => match req.response() {
                Ok(resp) => resp,
                Err(err) => {
                    let _ = session.close().await;
                    return Err(map_portal_error(err));
                }
            },
            Err(err) => {
                let _ = session.close().await;
                return Err(map_portal_error(err));
            }
        };

        let bound_trigger = bind_resp
            .shortcuts()
            .iter()
            .find(|s| s.id() == shortcut.id)
            .or_else(|| bind_resp.shortcuts().first())
            .map(|s| s.trigger_description().to_owned());

        let mut activated = proxy.receive_activated().await.map_err(map_portal_error)?;
        let mut deactivated = proxy
            .receive_deactivated()
            .await
            .map_err(map_portal_error)?;
        let mut changed = proxy
            .receive_shortcuts_changed()
            .await
            .map_err(map_portal_error)?;

        let (evt_tx, evt_rx) = flume::bounded::<PttEvent>(PTT_EVENT_CHANNEL_CAPACITY);
        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        let stop_tx_arc = Arc::new(std::sync::Mutex::new(Some(stop_tx)));
        let session_arc = Arc::new(Mutex::new(Some(session)));
        let session_task = Arc::clone(&session_arc);
        let shortcut_id = shortcut.id;

        let task_handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stop_rx => break,
                    maybe_act = activated.next() => {
                        let Some(act) = maybe_act else { break; };
                        if act.shortcut_id() == shortcut_id {
                            let _ = evt_tx.try_send(PttEvent::Pressed {
                                shortcut_id: act.shortcut_id().to_owned(),
                                timestamp_us: now_us(),
                            });
                        }
                    }
                    maybe_deact = deactivated.next() => {
                        let Some(deact) = maybe_deact else { break; };
                        if deact.shortcut_id() == shortcut_id {
                            let _ = evt_tx.try_send(PttEvent::Released {
                                shortcut_id: deact.shortcut_id().to_owned(),
                                timestamp_us: now_us(),
                            });
                        }
                    }
                    maybe_chg = changed.next() => {
                        let Some(chg) = maybe_chg else { break; };
                        if let Some(found) = chg.shortcuts().iter().find(|s| s.id() == shortcut_id) {
                            let _ = evt_tx.try_send(PttEvent::BindingChanged {
                                shortcut_id: shortcut_id.clone(),
                                trigger_description: found.trigger_description().to_owned(),
                            });
                        }
                    }
                }
            }

            if let Some(sess) = session_task.lock().await.take() {
                let _ = sess.close().await;
            }
        });

        Ok(GlobalPttSession::new(
            evt_rx,
            bound_trigger,
            Box::new(PortalPttController {
                stop_tx: stop_tx_arc,
                task_handle: Some(task_handle),
                session: session_arc,
            }),
        ))
    }
}

fn map_portal_error(err: ashpd::Error) -> MediaError {
    match err {
        ashpd::Error::Response(ResponseError::Cancelled) => MediaError::Cancelled,
        ashpd::Error::Response(ResponseError::Other) => {
            MediaError::PermissionDenied("XDG portal request rejected".to_owned())
        }
        other => MediaError::Backend(other.to_string()),
    }
}

#[inline]
fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_stream(
        node_id: u32,
        kind: CaptureTargetKind,
        w: u32,
        h: u32,
    ) -> PortalScreenCastStream {
        PortalScreenCastStream {
            node_id,
            metadata: ScreenCaptureMetadata {
                source_kind: kind,
                width: Some(w),
                height: Some(h),
                restore_token: None,
            },
        }
    }

    #[test]
    fn dual_portal_stream_plan_maps_two_streams_to_slot_a_and_b_without_second_picker() {
        let s0 = sample_stream(142, CaptureTargetKind::Window, 1920, 1080);
        let s1 = sample_stream(143, CaptureTargetKind::Monitor, 2560, 1440);
        let s2 = sample_stream(144, CaptureTargetKind::Window, 1280, 720);

        // 2 streams -> maps Stream 0 -> Slot A and Stream 1 -> Slot B cleanly.
        let plan_two = plan_dual_portal_streams(&[s0.clone(), s1.clone()])
            .expect("2-stream portal response succeeds");
        assert_eq!(
            plan_two,
            DualPortalStreamPlan::DualStreams {
                slot_a: s0.clone(),
                slot_b: s1.clone(),
            }
        );

        // >= 2 streams (e.g. user checked 3) deterministically picks Stream 0 -> A and Stream 1 -> B.
        let plan_three = plan_dual_portal_streams(&[s0.clone(), s1.clone(), s2])
            .expect("3-stream portal response succeeds");
        assert_eq!(
            plan_three,
            DualPortalStreamPlan::DualStreams {
                slot_a: s0,
                slot_b: s1,
            }
        );
    }

    #[test]
    fn dual_portal_stream_plan_handles_single_stream_fallback_and_zero_streams() {
        // 1 stream returned on a `multiple: true` portal dialog -> SingleStreamFallback for Slot A
        // so caller opens a second single-source picker ONLY for Slot B.
        let only = sample_stream(200, CaptureTargetKind::Window, 1600, 900);
        let plan_one = plan_dual_portal_streams(std::slice::from_ref(&only))
            .expect("1-stream portal response triggers single-stream fallback");
        assert_eq!(
            plan_one,
            DualPortalStreamPlan::SingleStreamFallback { slot_a: only }
        );

        // 0 streams -> explicit SourceUnavailable error.
        let err = plan_dual_portal_streams(&[]).expect_err("0 streams must fail");
        assert!(matches!(err, MediaError::SourceUnavailable(_)));
    }
}
