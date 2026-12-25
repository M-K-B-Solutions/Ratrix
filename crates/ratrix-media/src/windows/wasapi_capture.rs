#![forbid(unsafe_code)]

//! Windows WASAPI isolated process/system loopback audio capture (`wasapi` 0.27).
//!
//! Runs COM MTA initialization and event-driven capture on a dedicated OS thread
//! (`ratrix-wasapi-loopback`), keeping GPUI's STA UI thread and Tokio workers unblocked.

use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use wasapi::{
    initialize_mta, AudioClient, DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat,
};
use windows_capture::window::Window;

use crate::{
    audio::{
        convert_interleaved_channels, pcm_le_f32_bytes_to_vec, AudioChannels, LinearResampler,
        RawAudioFrame, CANONICAL_AUDIO_SAMPLE_RATE_HZ,
    },
    channel::{try_frame_channel, FrameSender},
    error::MediaError,
    traits::{
        AppAudioCaptureRequest, AppAudioCaptureSource, AppAudioTarget, AppAudioTargetDescriptor,
        AudioCaptureSession, SessionController,
    },
};

/// Windows WASAPI system & per-application loopback capture source.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsAppAudioCapture;

const WASAPI_STOP_TIMEOUT: Duration = Duration::from_secs(2);
const WASAPI_START_TIMEOUT: Duration = Duration::from_secs(5);
/// Non-fatal startup warning surfaced when Windows `< 20348` lacks process-tree loopback exclusion.
pub const WINDOWS_LEGACY_LOOPBACK_WARNING: &str =
    "Windows 10 build < 20348 detected: using full system audio loopback — call voices may echo.";

struct WasapiController {
    stop_flag: Arc<AtomicBool>,
    join_handle: Mutex<Option<JoinHandle<()>>>,
}

impl SessionController for WasapiController {
    fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
    }

    fn stop_blocking(&mut self) {
        self.signal_stop();
        let handle = self
            .join_handle
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }

    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = Result<(), MediaError>> + Send + '_>> {
        Box::pin(async move {
            let started = Instant::now();
            tracing::info!(
                stream_kind = "audio",
                "WASAPI loopback capture stop started"
            );
            self.signal_stop();
            let handle = self
                .join_handle
                .lock()
                .ok()
                .and_then(|mut guard| guard.take());
            if let Some(handle) = handle {
                match tokio::time::timeout(
                    WASAPI_STOP_TIMEOUT,
                    tokio::task::spawn_blocking(move || {
                        let _ = handle.join();
                    }),
                )
                .await
                {
                    Ok(Ok(())) => {
                        tracing::info!(
                            stream_kind = "audio",
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "WASAPI loopback capture thread joined"
                        );
                    }
                    Ok(Err(err)) => {
                        tracing::warn!(?err, "WASAPI loopback join task failed");
                    }
                    Err(_) => {
                        tracing::warn!("Timed out waiting for WASAPI loopback thread exit");
                    }
                }
            }
            tracing::info!(
                stream_kind = "audio",
                elapsed_ms = started.elapsed().as_millis() as u64,
                "WASAPI loopback capture stop finished"
            );
            Ok(())
        })
    }
}

impl Drop for WasapiController {
    fn drop(&mut self) {
        self.signal_stop();
    }
}

/// Why the capture thread did not report a running loopback stream.
#[derive(Debug)]
struct WasapiStartFailure {
    reason: String,
    /// The thread is still blocked in WASAPI, so joining it would block too.
    stalled: bool,
}

/// Waits for the capture thread to report that the loopback stream started, returning any
/// non-fatal degraded-mode startup warning.
async fn await_wasapi_ready(
    ready_rx: tokio::sync::oneshot::Receiver<Result<Option<String>, String>>,
    timeout: Duration,
) -> Result<Option<String>, WasapiStartFailure> {
    let failed = |reason: String| WasapiStartFailure {
        reason,
        stalled: false,
    };
    match tokio::time::timeout(timeout, ready_rx).await {
        Ok(Ok(result)) => result.map_err(failed),
        Ok(Err(_)) => Err(failed(
            "WASAPI capture thread exited during startup".to_owned(),
        )),
        Err(_) => Err(WasapiStartFailure {
            reason: format!("WASAPI loopback startup timed out after {timeout:?}"),
            stalled: true,
        }),
    }
}

impl AppAudioCaptureSource for WindowsAppAudioCapture {
    async fn list_targets(&self) -> Result<Vec<AppAudioTargetDescriptor>, MediaError> {
        tokio::task::spawn_blocking(enumerate_windows_audio_targets)
            .await
            .map_err(|err| MediaError::Backend(format!("WASAPI target discovery failed: {err}")))
    }

    async fn start_capture(
        &self,
        req: AppAudioCaptureRequest,
    ) -> Result<AudioCaptureSession, MediaError> {
        let (frame_tx, frame_rx) = try_frame_channel(req.queue_capacity)?;
        let (ended_tx, ended_rx) = flume::bounded(1);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_flag_thread = Arc::clone(&stop_flag);
        let (ready_tx, ready_rx) =
            tokio::sync::oneshot::channel::<Result<Option<String>, String>>();

        let target_clone = req.target.clone();
        let dst_channels = req.channels;

        let join_handle = thread::Builder::new()
            .name("ratrix-wasapi-loopback".to_owned())
            .spawn(move || {
                run_wasapi_loop(
                    target_clone,
                    dst_channels,
                    frame_tx,
                    ended_tx,
                    stop_flag_thread,
                    ready_tx,
                );
            })
            .map_err(|err| {
                MediaError::Backend(format!("failed to spawn WASAPI capture thread: {err}"))
            })?;

        let startup_warning = match await_wasapi_ready(ready_rx, WASAPI_START_TIMEOUT).await {
            Ok(warning) => warning,
            Err(failure) => {
                stop_flag.store(true, Ordering::Release);
                // A stalled thread is left detached; `stop_flag` ends it if activation ever returns.
                if !failure.stalled {
                    let _ = tokio::time::timeout(
                        WASAPI_STOP_TIMEOUT,
                        tokio::task::spawn_blocking(move || {
                            let _ = join_handle.join();
                        }),
                    )
                    .await;
                }
                return Err(MediaError::Backend(failure.reason));
            }
        };

        Ok(AudioCaptureSession::new(
            frame_rx,
            req.target,
            Box::new(WasapiController {
                stop_flag,
                join_handle: Mutex::new(Some(join_handle)),
            }),
        )
        .with_ended_receiver(ended_rx)
        .with_startup_warning(startup_warning))
    }
}

fn enumerate_windows_audio_targets() -> Vec<AppAudioTargetDescriptor> {
    let mut out = vec![AppAudioTargetDescriptor {
        target: AppAudioTarget::SystemLoopback,
        display_name: "System Audio (WASAPI Default Render Loopback)".to_owned(),
        binary_name: None,
        process_id: None,
    }];

    let self_pid = std::process::id();
    let mut by_pid: BTreeMap<u32, String> = BTreeMap::new();
    if let Ok(windows) = Window::enumerate() {
        for win in windows {
            let Ok(pid) = win.process_id() else {
                continue;
            };
            if pid == 0 || pid == self_pid {
                continue;
            }
            let title = win.title().unwrap_or_default();
            if title.trim().is_empty() {
                continue;
            }
            by_pid.entry(pid).or_insert(title);
        }
    }

    for (pid, title) in by_pid {
        out.push(AppAudioTargetDescriptor {
            target: AppAudioTarget::Application {
                id: format!("pid:{pid}"),
                process_id: Some(pid),
                include_child_processes: true,
            },
            display_name: title,
            binary_name: None,
            process_id: Some(pid),
        });
    }

    out
}

fn run_wasapi_loop(
    target: AppAudioTarget,
    dst_channels: AudioChannels,
    frame_tx: FrameSender<RawAudioFrame>,
    ended_tx: flume::Sender<Option<String>>,
    stop_flag: Arc<AtomicBool>,
    ready_tx: tokio::sync::oneshot::Sender<Result<Option<String>, String>>,
) {
    if let Err(err) = initialize_mta().ok() {
        let _ = ready_tx.send(Err(format!("WASAPI COM MTA init failed: {err}")));
        return;
    }

    let (audio_client, src_rate, src_channels, startup_warning) = match target {
        AppAudioTarget::Application {
            process_id: Some(pid),
            include_child_processes,
            ..
        } => {
            let mut client =
                match AudioClient::new_application_loopback_client(pid, include_child_processes) {
                    Ok(c) => c,
                    Err(err) => {
                        let _ = ready_tx.send(Err(format!(
                            "WASAPI process loopback unavailable for PID {pid}: {err}"
                        )));
                        return;
                    }
                };
            let desired = WaveFormat::new(
                32,
                32,
                SampleType::Float,
                CANONICAL_AUDIO_SAMPLE_RATE_HZ as usize,
                dst_channels.count(),
                None,
            );
            let mode = StreamMode::EventsShared {
                autoconvert: true,
                buffer_duration_hns: 200_000,
            };
            if let Err(err) = client.initialize_client(&desired, Direction::Capture, mode, None) {
                let _ = ready_tx.send(Err(format!(
                    "WASAPI process loopback initialize_client failed: {err}"
                )));
                return;
            }
            (
                client,
                CANONICAL_AUDIO_SAMPLE_RATE_HZ,
                dst_channels.count(),
                None,
            )
        }
        AppAudioTarget::Application {
            process_id: None, ..
        } => {
            let _ = ready_tx.send(Err(
                "Windows WASAPI application loopback requires a numeric process_id".to_owned(),
            ));
            return;
        }
        AppAudioTarget::SystemLoopback => {
            // Prefer `PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE` (`include_process_tree=false`)
            // so Ratrix's own playback never echoes back during screenshare. Do NOT call
            // `get_mixformat()` / `is_format_supported()` on process loopback clients.
            let self_pid = std::process::id();
            let desired = WaveFormat::new(
                32,
                32,
                SampleType::Float,
                CANONICAL_AUDIO_SAMPLE_RATE_HZ as usize,
                dst_channels.count(),
                None,
            );
            let mode = StreamMode::EventsShared {
                autoconvert: true,
                buffer_duration_hns: 200_000,
            };
            let excluded_setup = AudioClient::new_application_loopback_client(self_pid, false)
                .and_then(|mut client| {
                    client
                        .initialize_client(&desired, Direction::Capture, mode, None)
                        .map(|()| (client, CANONICAL_AUDIO_SAMPLE_RATE_HZ, dst_channels.count()))
                });

            match excluded_setup {
                Ok((client, rate, ch)) => {
                    tracing::info!(
                        self_pid,
                        "WASAPI echo-free SystemLoopback initialized (PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE)"
                    );
                    (client, rate, ch, None)
                }
                Err(exclude_err) => {
                    tracing::warn!(
                        %exclude_err,
                        self_pid,
                        "WASAPI self-process-tree exclusion unavailable (requires Windows 10 build 20348+); falling back to default render loopback — Ratrix playback/call voices may echo"
                    );
                    let enumerator = match DeviceEnumerator::new() {
                        Ok(e) => e,
                        Err(err) => {
                            let _ = ready_tx
                                .send(Err(format!("WASAPI DeviceEnumerator failed: {err}")));
                            return;
                        }
                    };
                    let device = match enumerator.get_default_device(Direction::Render) {
                        Ok(d) => d,
                        Err(err) => {
                            let _ = ready_tx.send(Err(format!(
                                "WASAPI default render endpoint unavailable: {err}"
                            )));
                            return;
                        }
                    };
                    let mut client = match device.get_iaudioclient() {
                        Ok(c) => c,
                        Err(err) => {
                            let _ = ready_tx
                                .send(Err(format!("WASAPI get_iaudioclient failed: {err}")));
                            return;
                        }
                    };
                    let mix_format = match client.get_mixformat() {
                        Ok(f) => f,
                        Err(err) => {
                            let _ =
                                ready_tx.send(Err(format!("WASAPI get_mixformat failed: {err}")));
                            return;
                        }
                    };
                    let src_rate = mix_format.get_samplespersec();
                    let src_channels = mix_format.get_nchannels() as usize;
                    let fallback_desired = WaveFormat::new(
                        32,
                        32,
                        SampleType::Float,
                        src_rate as usize,
                        src_channels,
                        None,
                    );
                    let fallback_mode = StreamMode::EventsShared {
                        autoconvert: true,
                        buffer_duration_hns: 200_000,
                    };
                    if let Err(err) = client.initialize_client(
                        &fallback_desired,
                        Direction::Capture,
                        fallback_mode,
                        None,
                    ) {
                        let _ = ready_tx.send(Err(format!(
                            "WASAPI system loopback initialize_client failed: {err}"
                        )));
                        return;
                    }
                    (
                        client,
                        src_rate,
                        src_channels,
                        Some(WINDOWS_LEGACY_LOOPBACK_WARNING.to_owned()),
                    )
                }
            }
        }
    };

    let event_handle = match audio_client.set_get_eventhandle() {
        Ok(h) => h,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("WASAPI event handle failed: {err}")));
            return;
        }
    };
    let capture_client = match audio_client.get_audiocaptureclient() {
        Ok(c) => c,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("WASAPI get_audiocaptureclient failed: {err}")));
            return;
        }
    };
    if let Err(err) = audio_client.start_stream() {
        let _ = ready_tx.send(Err(format!("WASAPI start_stream failed: {err}")));
        return;
    }

    let mut resampler = if src_rate != CANONICAL_AUDIO_SAMPLE_RATE_HZ {
        LinearResampler::new(dst_channels, src_rate, CANONICAL_AUDIO_SAMPLE_RATE_HZ).ok()
    } else {
        None
    };

    let _ = ready_tx.send(Ok(startup_warning));

    let mut deque: VecDeque<u8> = VecDeque::with_capacity(16_384);
    let mut consecutive_errors = 0u32;
    while !stop_flag.load(Ordering::Acquire) && !frame_tx.is_closed() {
        let _ = event_handle.wait_for_event(50);
        if stop_flag.load(Ordering::Acquire) || frame_tx.is_closed() {
            break;
        }

        deque.clear();
        if let Err(err) = capture_client.read_from_device_to_deque(&mut deque) {
            consecutive_errors = consecutive_errors.saturating_add(1);
            if consecutive_errors >= 20 {
                tracing::warn!(%err, "WASAPI loopback capture failed repeatedly; ending session");
                if !stop_flag.load(Ordering::Acquire) {
                    let _ = ended_tx.try_send(Some(format!("WASAPI loopback error: {err}")));
                }
                break;
            }
            continue;
        }
        consecutive_errors = 0;
        if deque.is_empty() {
            continue;
        }

        let bytes = deque.make_contiguous();
        let Ok(samples) = pcm_le_f32_bytes_to_vec(bytes) else {
            continue;
        };
        let Ok(converted) = convert_interleaved_channels(&samples, src_channels, dst_channels)
        else {
            continue;
        };
        let canonical = if src_rate == CANONICAL_AUDIO_SAMPLE_RATE_HZ {
            converted
        } else if let Some(ref mut rs) = resampler {
            match rs.process(&converted) {
                Ok(r) => r,
                Err(_) => continue,
            }
        } else {
            continue;
        };
        if canonical.is_empty() {
            continue;
        }
        if let Ok(frame) = RawAudioFrame::new_48khz(dst_channels, canonical, now_us()) {
            let _ = frame_tx.send_drop_oldest(frame);
        }
    }

    let _ = audio_client.stop_stream();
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

    #[tokio::test]
    async fn stalled_loopback_startup_times_out_with_an_error() {
        // The sender stays alive and silent, like a hung `ActivateAudioInterfaceAsync`.
        let (_ready_tx, ready_rx) =
            tokio::sync::oneshot::channel::<Result<Option<String>, String>>();
        let outcome = tokio::time::timeout(
            Duration::from_secs(2),
            await_wasapi_ready(ready_rx, Duration::from_millis(20)),
        )
        .await
        .expect("startup wait must enforce its own timeout");
        let failure = outcome.expect_err("stall is an error");
        assert!(failure.stalled);
        assert!(failure.reason.contains("timed out"));
    }
}
