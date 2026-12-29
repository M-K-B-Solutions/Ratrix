//! Windows WASAPI isolated process/system loopback audio capture (`wasapi` 0.28).
//!
//! Runs COM MTA initialization and event-driven capture on dedicated OS threads
//! (`ratrix-wasapi-loopback` and lightweight per-PID readers in selective mode),
//! keeping GPUI's STA UI thread and Tokio workers unblocked.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use wasapi::{
    initialize_mta, AudioClient, DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat,
};
use windows::{
    core::{Interface, PWSTR},
    Win32::{
        Foundation::CloseHandle,
        Media::Audio::{
            eConsole, eRender, AudioSessionStateActive, AudioSessionStateInactive,
            IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator, MMDeviceEnumerator,
        },
        System::{
            Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL},
            Threading::{
                OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
    },
};
use windows_capture::window::Window;

use crate::{
    audio::{
        convert_interleaved_channels, pcm_le_f32_bytes_to_vec, AudioChannels, LinearResampler,
        RawAudioFrame, CANONICAL_AUDIO_SAMPLE_RATE_HZ,
    },
    channel::{try_frame_channel, FrameSender},
    error::MediaError,
    screenshare_audio::{
        group_audio_app_entries, soft_limit_sample, AudioAppEntry, RawAudioAppStream,
        ScreenshareAudioFilter,
    },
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
const WASAPI_SELECTIVE_MIX_INTERVAL: Duration = Duration::from_millis(10);
const WASAPI_SELECTIVE_RECONCILE_INTERVAL: Duration = Duration::from_millis(1_000);
const WASAPI_CHUNK_FRAMES_48K: usize = CANONICAL_AUDIO_SAMPLE_RATE_HZ as usize / 100; // 480 frames = 10 ms
const WASAPI_MAX_QUEUE_FRAMES: usize = WASAPI_CHUNK_FRAMES_48K * 10; // 100 ms bounded cap per PID
/// Non-fatal startup warning surfaced when Windows `< 20348` lacks process-tree loopback exclusion.
pub const WINDOWS_LEGACY_LOOPBACK_WARNING: &str =
    "Windows 10 build < 20348 detected: using full system audio loopback — call voices may echo.";

struct WasapiController {
    stop_flag: Arc<AtomicBool>,
    filter_state: Arc<Mutex<ScreenshareAudioFilter>>,
    filter_rev: Arc<AtomicU64>,
    join_handle: Mutex<Option<JoinHandle<()>>>,
}

impl SessionController for WasapiController {
    fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
    }

    fn update_audio_filter(&self, filter: &ScreenshareAudioFilter) {
        if self.stop_flag.load(Ordering::Acquire) {
            return;
        }
        if let Ok(mut guard) = self.filter_state.lock() {
            *guard = filter.sanitized();
            self.filter_rev.fetch_add(1, Ordering::AcqRel);
        }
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

    async fn enumerate_audio_apps(&self) -> Result<Vec<AudioAppEntry>, MediaError> {
        tokio::task::spawn_blocking(enumerate_windows_audio_apps)
            .await
            .map_err(|err| {
                MediaError::Backend(format!("WASAPI audio app enumeration failed: {err}"))
            })
    }

    async fn start_capture(
        &self,
        req: AppAudioCaptureRequest,
    ) -> Result<AudioCaptureSession, MediaError> {
        let (frame_tx, frame_rx) = try_frame_channel(req.queue_capacity)?;
        let (ended_tx, ended_rx) = flume::bounded(1);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_flag_thread = Arc::clone(&stop_flag);
        let filter_state = Arc::new(Mutex::new(req.audio_filter.sanitized()));
        let filter_state_thread = Arc::clone(&filter_state);
        let filter_rev = Arc::new(AtomicU64::new(0));
        let filter_rev_thread = Arc::clone(&filter_rev);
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
                    filter_state_thread,
                    filter_rev_thread,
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
                filter_state,
                filter_rev,
                join_handle: Mutex::new(Some(join_handle)),
            }),
        )
        .with_ended_receiver(ended_rx)
        .with_startup_warning(startup_warning))
    }
}

/// Queries the full Win32 executable path for `pid` using `PROCESS_QUERY_LIMITED_INFORMATION`.
#[allow(unsafe_code)]
fn query_process_image_name(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    // SAFETY: Standard Win32 `OpenProcess` with read-only limited query rights and a bounded
    // stack UTF-16 buffer passed to `QueryFullProcessImageNameW`; handle is always closed.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 520];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        let trimmed = path.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    }
}

/// Queries active & inactive WASAPI render sessions on the default console endpoint.
#[allow(unsafe_code)]
fn enumerate_wasapi_render_sessions() -> Option<Vec<(u32, Option<String>)>> {
    let _ = initialize_mta();
    // SAFETY: Standard MMDevice / WASAPI COM enumeration on an MTA-initialized thread. Any
    // returned display-name `PWSTR` is freed via `CoTaskMemFree`.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
        let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None).ok()?;
        let session_enum = manager.GetSessionEnumerator().ok()?;
        let count = session_enum.GetCount().ok()?;
        let mut out = Vec::with_capacity(count.max(0) as usize);
        for idx in 0..count {
            let Ok(ctrl) = session_enum.GetSession(idx) else {
                continue;
            };
            let state = ctrl.GetState().ok();
            if !matches!(
                state,
                Some(s) if s == AudioSessionStateActive || s == AudioSessionStateInactive
            ) {
                continue;
            }
            let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                continue;
            };
            if ctrl2.IsSystemSoundsSession().is_ok() {
                continue;
            }
            let Ok(pid) = ctrl2.GetProcessId() else {
                continue;
            };
            if pid == 0 {
                continue;
            }
            let display_name = ctrl2.GetDisplayName().ok().and_then(|raw| {
                let s = raw.to_string().ok();
                CoTaskMemFree(Some(raw.0.cast()));
                s.map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty() && !v.starts_with('@'))
            });
            out.push((pid, display_name));
        }
        Some(out)
    }
}

/// On-demand Windows audio-producing application enumeration grouped by normalized executable/app
/// name so multi-process apps (Chrome/Firefox/Discord) appear once while tracking all audio PIDs.
fn enumerate_windows_audio_apps() -> Vec<AudioAppEntry> {
    let self_pid = std::process::id();
    let mut window_titles: BTreeMap<u32, String> = BTreeMap::new();
    if let Ok(windows) = Window::enumerate() {
        for win in windows {
            let Ok(pid) = win.process_id() else {
                continue;
            };
            if pid == 0 || pid == self_pid {
                continue;
            }
            let title = win.title().unwrap_or_default();
            if !title.trim().is_empty() {
                window_titles.entry(pid).or_insert(title);
            }
        }
    }

    let mut raw_streams: Vec<RawAudioAppStream> = Vec::new();
    if let Some(sessions) = enumerate_wasapi_render_sessions() {
        for (pid, session_display) in sessions {
            if pid == 0 || pid == self_pid {
                continue;
            }
            let image_path = query_process_image_name(pid);
            let exe_stem = image_path.as_deref().and_then(|p| {
                let base = p.rsplit(['/', '\\']).next().unwrap_or(p).trim();
                let stem = if base.len() >= 4 && base[base.len() - 4..].eq_ignore_ascii_case(".exe")
                {
                    &base[..base.len() - 4]
                } else {
                    base
                };
                (!stem.is_empty()).then(|| stem.to_owned())
            });
            let app_name = session_display
                .or_else(|| exe_stem.clone())
                .or_else(|| window_titles.get(&pid).cloned());
            raw_streams.push(RawAudioAppStream {
                pid: Some(pid),
                node_name: exe_stem.or_else(|| Some(format!("pid:{pid}"))),
                app_name,
                binary_name: image_path,
            });
        }
    } else {
        for (pid, title) in &window_titles {
            let image_path = query_process_image_name(*pid);
            raw_streams.push(RawAudioAppStream {
                pid: Some(*pid),
                node_name: Some(format!("pid:{pid}")),
                app_name: Some(title.clone()),
                binary_name: image_path,
            });
        }
    }

    group_audio_app_entries(&raw_streams, self_pid)
}

fn enumerate_windows_audio_targets() -> Vec<AppAudioTargetDescriptor> {
    let mut out = vec![AppAudioTargetDescriptor {
        target: AppAudioTarget::SystemLoopback,
        display_name: "System Audio (WASAPI Default Render Loopback)".to_owned(),
        binary_name: None,
        process_id: None,
    }];

    for app in enumerate_windows_audio_apps() {
        let primary_pid = app.process_ids.first().copied();
        out.push(AppAudioTargetDescriptor {
            target: AppAudioTarget::Application {
                id: app.app_id.clone(),
                process_id: primary_pid,
                include_child_processes: true,
            },
            display_name: app.display_name,
            binary_name: app.binary_name,
            process_id: primary_pid,
        });
    }

    out
}

/// Resolves the sorted, deduplicated set of active Windows PIDs to capture in selective
/// `INCLUDE_TARGET_PROCESS_TREE` mode for `filter`, unconditionally excluding `self_pid` and `0`.
pub(crate) fn resolve_windows_target_pids(
    apps: &[AudioAppEntry],
    filter: &ScreenshareAudioFilter,
    self_pid: u32,
) -> Vec<u32> {
    let sanitized = filter.sanitized();
    let mut pids = BTreeSet::new();
    for app in apps {
        if !sanitized.is_app_captured(&app.app_id) {
            continue;
        }
        for &pid in &app.process_ids {
            if pid != 0 && pid != self_pid {
                pids.insert(pid);
            }
        }
    }
    pids.into_iter().collect()
}

struct WasapiPidReader {
    stop_flag: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    queue: Arc<Mutex<VecDeque<f32>>>,
    join_handle: Option<JoinHandle<()>>,
}

impl WasapiPidReader {
    fn spawn(pid: u32, dst_channels: AudioChannels) -> Result<Self, String> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let exited = Arc::new(AtomicBool::new(false));
        let ch_count = dst_channels.count();
        let max_queue_samples = WASAPI_MAX_QUEUE_FRAMES * ch_count;
        let queue = Arc::new(Mutex::new(VecDeque::with_capacity(
            max_queue_samples + 4096 * ch_count,
        )));

        let stop_thread = Arc::clone(&stop_flag);
        let exited_thread = Arc::clone(&exited);
        let queue_thread = Arc::clone(&queue);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

        let join_handle = thread::Builder::new()
            .name(format!("ratrix-wasapi-pid-{pid}"))
            .spawn(move || {
                run_single_pid_loopback_reader(
                    pid,
                    dst_channels,
                    max_queue_samples,
                    stop_thread,
                    exited_thread,
                    queue_thread,
                    ready_tx,
                );
            })
            .map_err(|err| format!("failed spawning WASAPI PID reader for {pid}: {err}"))?;

        match ready_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(())) => Ok(Self {
                stop_flag,
                exited,
                queue,
                join_handle: Some(join_handle),
            }),
            Ok(Err(err)) => {
                stop_flag.store(true, Ordering::Release);
                let _ = join_handle.join();
                Err(err)
            }
            Err(_) => {
                stop_flag.store(true, Ordering::Release);
                Err(format!(
                    "timed out activating WASAPI process loopback for PID {pid}"
                ))
            }
        }
    }

    fn stop_and_join(mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WasapiPidReader {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
    }
}

fn run_single_pid_loopback_reader(
    pid: u32,
    dst_channels: AudioChannels,
    max_queue_samples: usize,
    stop_flag: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    queue: Arc<Mutex<VecDeque<f32>>>,
    ready_tx: std::sync::mpsc::SyncSender<Result<(), String>>,
) {
    struct ExitGuard(Arc<AtomicBool>);
    impl Drop for ExitGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    let _exit_guard = ExitGuard(exited);

    if let Err(err) = initialize_mta().ok() {
        let _ = ready_tx.send(Err(format!("WASAPI COM MTA init failed: {err}")));
        return;
    }

    let mut client = match AudioClient::new_application_loopback_client(pid, true) {
        Ok(c) => c,
        Err(err) => {
            let _ = ready_tx.send(Err(format!(
                "WASAPI INCLUDE_TARGET_PROCESS_TREE unavailable for PID {pid}: {err}"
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
            "WASAPI process loopback initialize_client failed for PID {pid}: {err}"
        )));
        return;
    }
    let event_handle = match client.set_get_eventhandle() {
        Ok(h) => h,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("WASAPI event handle failed: {err}")));
            return;
        }
    };
    let capture_client = match client.get_audiocaptureclient() {
        Ok(c) => c,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("WASAPI get_audiocaptureclient failed: {err}")));
            return;
        }
    };
    if let Err(err) = client.start_stream() {
        let _ = ready_tx.send(Err(format!("WASAPI start_stream failed: {err}")));
        return;
    }

    let _ = ready_tx.send(Ok(()));

    let ch_count = dst_channels.count();
    let mut deque: VecDeque<u8> = VecDeque::with_capacity(16_384);
    let mut consecutive_errors = 0u32;
    while !stop_flag.load(Ordering::Acquire) {
        let _ = event_handle.wait_for_event(50);
        if stop_flag.load(Ordering::Acquire) {
            break;
        }
        deque.clear();
        if let Err(err) = capture_client.read_from_device_to_deque(&mut deque) {
            consecutive_errors = consecutive_errors.saturating_add(1);
            if consecutive_errors >= 20 {
                tracing::debug!(pid, %err, "WASAPI per-PID loopback reader ended");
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
        if samples.is_empty() {
            continue;
        }
        if let Ok(mut q) = queue.lock() {
            q.extend(samples);
            if q.len() > max_queue_samples {
                let excess = ((q.len() - max_queue_samples) / ch_count) * ch_count;
                q.drain(..excess);
            }
        }
    }

    let _ = client.stop_stream();
}

/// Probes whether Windows 10 `>= 20348` / Windows 11 process-tree loopback is supported by opening
/// an echo-free `EXCLUDE_TARGET_PROCESS_TREE(self_pid)` client.
fn open_self_excluded_loopback_client(
    self_pid: u32,
    dst_channels: AudioChannels,
) -> Result<(AudioClient, u32, usize), String> {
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
    let mut client = AudioClient::new_application_loopback_client(self_pid, false)
        .map_err(|err| format!("{err}"))?;
    client
        .initialize_client(&desired, Direction::Capture, mode, None)
        .map_err(|err| format!("{err}"))?;
    Ok((client, CANONICAL_AUDIO_SAMPLE_RATE_HZ, dst_channels.count()))
}

fn open_legacy_default_render_loopback_client() -> Result<(AudioClient, u32, usize), String> {
    let enumerator =
        DeviceEnumerator::new().map_err(|err| format!("WASAPI DeviceEnumerator failed: {err}"))?;
    let device = enumerator
        .get_default_device(Direction::Render)
        .map_err(|err| format!("WASAPI default render endpoint unavailable: {err}"))?;
    let mut client = device
        .get_iaudioclient()
        .map_err(|err| format!("WASAPI get_iaudioclient failed: {err}"))?;
    let mix_format = client
        .get_mixformat()
        .map_err(|err| format!("WASAPI get_mixformat failed: {err}"))?;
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
    client
        .initialize_client(&fallback_desired, Direction::Capture, fallback_mode, None)
        .map_err(|err| format!("WASAPI system loopback initialize_client failed: {err}"))?;
    Ok((client, src_rate, src_channels))
}

#[allow(clippy::too_many_arguments)]
fn run_single_client_capture(
    audio_client: AudioClient,
    src_rate: u32,
    src_channels: usize,
    dst_channels: AudioChannels,
    frame_tx: &FrameSender<RawAudioFrame>,
    ended_tx: &flume::Sender<Option<String>>,
    stop_flag: &AtomicBool,
    filter_rev: Option<(&AtomicU64, u64)>,
    ready_tx: &mut Option<tokio::sync::oneshot::Sender<Result<Option<String>, String>>>,
    startup_warning: Option<String>,
) -> bool {
    let event_handle = match audio_client.set_get_eventhandle() {
        Ok(h) => h,
        Err(err) => {
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(Err(format!("WASAPI event handle failed: {err}")));
            }
            return false;
        }
    };
    let capture_client = match audio_client.get_audiocaptureclient() {
        Ok(c) => c,
        Err(err) => {
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(Err(format!("WASAPI get_audiocaptureclient failed: {err}")));
            }
            return false;
        }
    };
    if let Err(err) = audio_client.start_stream() {
        if let Some(tx) = ready_tx.take() {
            let _ = tx.send(Err(format!("WASAPI start_stream failed: {err}")));
        }
        return false;
    }

    let mut resampler = if src_rate != CANONICAL_AUDIO_SAMPLE_RATE_HZ {
        LinearResampler::new(dst_channels, src_rate, CANONICAL_AUDIO_SAMPLE_RATE_HZ).ok()
    } else {
        None
    };

    if let Some(tx) = ready_tx.take() {
        let _ = tx.send(Ok(startup_warning));
    }

    let mut deque: VecDeque<u8> = VecDeque::with_capacity(16_384);
    let mut consecutive_errors = 0u32;
    let mut filter_changed = false;
    while !stop_flag.load(Ordering::Acquire) && !frame_tx.is_closed() {
        if let Some((rev_atomic, expected_rev)) = filter_rev {
            if rev_atomic.load(Ordering::Acquire) != expected_rev {
                filter_changed = true;
                break;
            }
        }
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
    filter_changed
}

#[allow(clippy::too_many_arguments)]
fn run_selective_pid_loopback_mixer(
    self_pid: u32,
    dst_channels: AudioChannels,
    filter_state: &Arc<Mutex<ScreenshareAudioFilter>>,
    filter_rev: &Arc<AtomicU64>,
    frame_tx: &FrameSender<RawAudioFrame>,
    stop_flag: &AtomicBool,
    ready_tx: &mut Option<tokio::sync::oneshot::Sender<Result<Option<String>, String>>>,
) -> bool {
    if let Some(tx) = ready_tx.take() {
        let _ = tx.send(Ok(None));
    }

    let ch_count = dst_channels.count();
    let chunk_samples = WASAPI_CHUNK_FRAMES_48K * ch_count;
    let mut mix_buf = vec![0.0_f32; chunk_samples];
    let mut readers: HashMap<u32, WasapiPidReader> = HashMap::new();
    let mut last_rev = u64::MAX;
    let mut last_reconcile = Instant::now() - WASAPI_SELECTIVE_RECONCILE_INTERVAL;
    let mut switch_to_fast_path = false;

    while !stop_flag.load(Ordering::Acquire) && !frame_tx.is_closed() {
        let cur_rev = filter_rev.load(Ordering::Acquire);
        let filter_updated = cur_rev != last_rev;
        let need_reconcile =
            filter_updated || last_reconcile.elapsed() >= WASAPI_SELECTIVE_RECONCILE_INTERVAL;

        if need_reconcile {
            let active_filter = filter_state
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default()
                .sanitized();
            last_rev = cur_rev;
            last_reconcile = Instant::now();

            if active_filter.is_all_desktop_default() {
                switch_to_fast_path = true;
                break;
            }

            let apps = enumerate_windows_audio_apps();
            let desired_pids: BTreeSet<u32> =
                resolve_windows_target_pids(&apps, &active_filter, self_pid)
                    .into_iter()
                    .collect();

            // Detach readers whose PID is no longer matched or whose thread already exited.
            let stale_pids: Vec<u32> = readers
                .iter()
                .filter_map(|(&pid, r)| {
                    (!desired_pids.contains(&pid) || r.exited.load(Ordering::Acquire))
                        .then_some(pid)
                })
                .collect();
            for pid in stale_pids {
                if let Some(reader) = readers.remove(&pid) {
                    reader.stop_and_join();
                }
            }

            // Attach readers for newly matched PIDs.
            for pid in desired_pids {
                if readers.contains_key(&pid) {
                    continue;
                }
                match WasapiPidReader::spawn(pid, dst_channels) {
                    Ok(reader) => {
                        tracing::info!(
                            pid,
                            "Attached WASAPI INCLUDE_TARGET_PROCESS_TREE loopback reader"
                        );
                        readers.insert(pid, reader);
                    }
                    Err(err) => {
                        tracing::debug!(
                            pid,
                            %err,
                            "Skipping WASAPI per-PID loopback reader that failed to activate"
                        );
                    }
                }
            }
        }

        mix_buf.fill(0.0);
        let mut any_samples = false;
        for reader in readers.values() {
            if let Ok(mut q) = reader.queue.lock() {
                let take = q.len().min(chunk_samples);
                let aligned = (take / ch_count) * ch_count;
                if aligned == 0 {
                    continue;
                }
                any_samples = true;
                for (dst, src) in mix_buf[..aligned].iter_mut().zip(q.drain(..aligned)) {
                    *dst += src;
                }
            }
        }
        if any_samples {
            for s in mix_buf.iter_mut() {
                *s = soft_limit_sample(*s);
            }
        }
        if let Ok(frame) = RawAudioFrame::new_48khz(dst_channels, mix_buf.clone(), now_us()) {
            let _ = frame_tx.send_drop_oldest(frame);
        }

        thread::sleep(WASAPI_SELECTIVE_MIX_INTERVAL);
    }

    for (_, reader) in readers.drain() {
        reader.stop_and_join();
    }
    switch_to_fast_path
}

#[allow(clippy::too_many_arguments)]
fn run_wasapi_loop(
    target: AppAudioTarget,
    dst_channels: AudioChannels,
    filter_state: Arc<Mutex<ScreenshareAudioFilter>>,
    filter_rev: Arc<AtomicU64>,
    frame_tx: FrameSender<RawAudioFrame>,
    ended_tx: flume::Sender<Option<String>>,
    stop_flag: Arc<AtomicBool>,
    ready_tx: tokio::sync::oneshot::Sender<Result<Option<String>, String>>,
) {
    let mut ready_tx = Some(ready_tx);
    if let Err(err) = initialize_mta().ok() {
        if let Some(tx) = ready_tx.take() {
            let _ = tx.send(Err(format!("WASAPI COM MTA init failed: {err}")));
        }
        return;
    }

    match target {
        AppAudioTarget::Application {
            process_id: Some(pid),
            include_child_processes,
            ..
        } => {
            let mut client =
                match AudioClient::new_application_loopback_client(pid, include_child_processes) {
                    Ok(c) => c,
                    Err(err) => {
                        if let Some(tx) = ready_tx.take() {
                            let _ = tx.send(Err(format!(
                                "WASAPI process loopback unavailable for PID {pid}: {err}"
                            )));
                        }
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
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(Err(format!(
                        "WASAPI process loopback initialize_client failed: {err}"
                    )));
                }
                return;
            }
            let _ = run_single_client_capture(
                client,
                CANONICAL_AUDIO_SAMPLE_RATE_HZ,
                dst_channels.count(),
                dst_channels,
                &frame_tx,
                &ended_tx,
                &stop_flag,
                None,
                &mut ready_tx,
                None,
            );
        }
        AppAudioTarget::Application {
            process_id: None, ..
        } => {
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(Err(
                    "Windows WASAPI application loopback requires a numeric process_id".to_owned(),
                ));
            }
        }
        AppAudioTarget::SystemLoopback => {
            let self_pid = std::process::id();
            // Probe process-loopback capability once up front using our own PID (Win10 >= 20348).
            let mut cached_fast_client = match open_self_excluded_loopback_client(
                self_pid,
                dst_channels,
            ) {
                Ok(c) => Some(c),
                Err(exclude_err) => {
                    tracing::warn!(
                        %exclude_err,
                        self_pid,
                        "WASAPI process-tree loopback unavailable (requires Windows 10 build 20348+); falling back to default render loopback — Ratrix playback/call voices may echo"
                    );
                    let (client, rate, ch) = match open_legacy_default_render_loopback_client() {
                        Ok(v) => v,
                        Err(err) => {
                            if let Some(tx) = ready_tx.take() {
                                let _ = tx.send(Err(err));
                            }
                            return;
                        }
                    };
                    let _ = run_single_client_capture(
                        client,
                        rate,
                        ch,
                        dst_channels,
                        &frame_tx,
                        &ended_tx,
                        &stop_flag,
                        None,
                        &mut ready_tx,
                        Some(WINDOWS_LEGACY_LOOPBACK_WARNING.to_owned()),
                    );
                    return;
                }
            };

            while !stop_flag.load(Ordering::Acquire) && !frame_tx.is_closed() {
                let rev_snapshot = filter_rev.load(Ordering::Acquire);
                let filter = filter_state
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default()
                    .sanitized();

                if filter.is_all_desktop_default() {
                    let fast_client = match cached_fast_client.take() {
                        Some(c) => Ok(c),
                        None => open_self_excluded_loopback_client(self_pid, dst_channels),
                    };
                    match fast_client {
                        Ok((client, rate, ch)) => {
                            tracing::info!(
                                self_pid,
                                "WASAPI echo-free SystemLoopback active (PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE)"
                            );
                            let switched = run_single_client_capture(
                                client,
                                rate,
                                ch,
                                dst_channels,
                                &frame_tx,
                                &ended_tx,
                                &stop_flag,
                                Some((&filter_rev, rev_snapshot)),
                                &mut ready_tx,
                                None,
                            );
                            if !switched {
                                break;
                            }
                        }
                        Err(err) => {
                            if let Some(tx) = ready_tx.take() {
                                let _ = tx.send(Err(format!(
                                    "WASAPI echo-free SystemLoopback failed: {err}"
                                )));
                            }
                            break;
                        }
                    }
                } else {
                    // Release unused fast-path client before entering selective per-PID mode.
                    cached_fast_client = None;
                    tracing::info!(
                        mode = ?filter.mode,
                        app_count = filter.app_ids.len(),
                        "WASAPI selective per-app process loopback active (INCLUDE_TARGET_PROCESS_TREE)"
                    );
                    let back_to_fast = run_selective_pid_loopback_mixer(
                        self_pid,
                        dst_channels,
                        &filter_state,
                        &filter_rev,
                        &frame_tx,
                        &stop_flag,
                        &mut ready_tx,
                    );
                    if !back_to_fast {
                        break;
                    }
                }
            }
        }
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

    #[test]
    fn resolve_windows_target_pids_honors_include_exclude_and_self_exclusion() {
        let self_pid = 5000u32;
        let apps = vec![
            AudioAppEntry {
                app_id: "firefox".to_owned(),
                display_name: "Firefox".to_owned(),
                stream_count: 2,
                process_ids: vec![101, 102],
                node_names: vec!["firefox".to_owned()],
                binary_name: Some("firefox".to_owned()),
            },
            AudioAppEntry {
                app_id: "spotify".to_owned(),
                display_name: "Spotify".to_owned(),
                stream_count: 1,
                process_ids: vec![201],
                node_names: vec!["spotify".to_owned()],
                binary_name: Some("spotify".to_owned()),
            },
            AudioAppEntry {
                app_id: "ratrix".to_owned(),
                display_name: "Ratrix".to_owned(),
                stream_count: 1,
                process_ids: vec![self_pid],
                node_names: vec!["ratrix".to_owned()],
                binary_name: Some("ratrix".to_owned()),
            },
        ];

        let incl = ScreenshareAudioFilter::include(["firefox", "ratrix"]);
        assert_eq!(
            resolve_windows_target_pids(&apps, &incl, self_pid),
            vec![101, 102]
        );

        let excl = ScreenshareAudioFilter::exclude(["firefox"]);
        assert_eq!(
            resolve_windows_target_pids(&apps, &excl, self_pid),
            vec![201]
        );
    }
}
