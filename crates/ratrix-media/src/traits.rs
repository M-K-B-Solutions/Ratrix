#![forbid(unsafe_code)]

//! OS-agnostic capture, Push-to-Talk, and hardware probe traits and session handles.
//!
//! All session handles (`ScreenCaptureSession`, `AudioCaptureSession`, `GlobalPttSession`) keep
//! GPUI and Tokio unblocked: `Drop` sends an immediate non-blocking stop signal, while `stop().await`
//! performs clean async portal teardown and `spawn_blocking` thread joins.

use std::{future::Future, pin::Pin};

use serde::{Deserialize, Serialize};

use crate::{
    audio::{AudioChannels, RawAudioFrame},
    channel::{FrameReceiver, DEFAULT_AUDIO_QUEUE_CAPACITY, DEFAULT_VIDEO_QUEUE_CAPACITY},
    error::MediaError,
    frame::{PixelFormat, RawVideoFrame},
    hardware::HardwareCapabilities,
    screenshare_audio::{AudioAppEntry, ScreenshareAudioFilter},
};

/// Internal object-safe lifecycle controller held by concrete session handles.
pub(crate) trait SessionController: Send + Sync {
    /// Must never block (safe inside `Drop`).
    fn signal_stop(&self);

    /// Non-blocking live update for selective screenshare audio filtering (no-op for video/PTT).
    fn update_audio_filter(&self, _filter: &ScreenshareAudioFilter) {}

    /// Synchronously signals stop and joins any worker thread (for non-async teardown / Drop outside Tokio).
    fn stop_blocking(&mut self) {
        self.signal_stop();
    }

    /// Asynchronously stops the OS stream / portal session and joins worker threads.
    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = Result<(), MediaError>> + Send + '_>>;
}

/// Probes host GPUs and hardware video encoder capabilities.
pub trait HardwareProbe: Send + Sync {
    fn probe(&self) -> HardwareCapabilities;
}

/// Deterministic [`HardwareProbe`] implementation for unit tests and offline previews.
#[derive(Debug, Clone)]
pub struct StaticHardwareProbe(pub HardwareCapabilities);

impl HardwareProbe for StaticHardwareProbe {
    fn probe(&self) -> HardwareCapabilities {
        self.0.clone()
    }
}

/// Cursor inclusion policy for screen capture sessions.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CursorMode {
    Hidden,
    #[default]
    Embedded,
    Metadata,
}

/// Capture target selector passed to [`ScreenCaptureSource::start_capture`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScreenCaptureTarget {
    /// Interactive compositor portal picker (primary on Linux Wayland).
    PortalPicker {
        allow_monitors: bool,
        allow_windows: bool,
    },
    /// Specific display/monitor identifier (primary on Windows WGC).
    MonitorId(String),
    /// Specific application window identifier (primary on Windows WGC).
    WindowId(String),
}

impl Default for ScreenCaptureTarget {
    fn default() -> Self {
        Self::PortalPicker {
            allow_monitors: true,
            allow_windows: true,
        }
    }
}

/// High-level kind of a discoverable screen capture target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CaptureTargetKind {
    PortalPicker,
    Monitor,
    Window,
}

/// Human-readable screen/window target descriptor returned by [`ScreenCaptureSource::list_targets`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureTargetDescriptor {
    pub id: String,
    pub name: String,
    pub kind: CaptureTargetKind,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// Configuration for starting a screen or window video capture session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenCaptureRequest {
    pub target: ScreenCaptureTarget,
    pub cursor_mode: CursorMode,
    pub preferred_format: PixelFormat,
    pub target_fps: u32,
    pub restore_token: Option<String>,
    pub persist_restore_token: bool,
    pub queue_capacity: usize,
}

impl Default for ScreenCaptureRequest {
    fn default() -> Self {
        Self {
            target: ScreenCaptureTarget::default(),
            cursor_mode: CursorMode::Embedded,
            preferred_format: PixelFormat::Bgra,
            target_fps: 60,
            restore_token: None,
            persist_restore_token: false,
            queue_capacity: DEFAULT_VIDEO_QUEUE_CAPACITY,
        }
    }
}

/// Metadata negotiated when a screen capture session opens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenCaptureMetadata {
    pub source_kind: CaptureTargetKind,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub restore_token: Option<String>,
}

/// Active screen capture session producing [`RawVideoFrame`]s over a bounded drop-oldest channel.
pub struct ScreenCaptureSession {
    receiver: Option<FrameReceiver<RawVideoFrame>>,
    metadata: ScreenCaptureMetadata,
    controller: Option<Box<dyn SessionController>>,
}

impl ScreenCaptureSession {
    pub(crate) fn new(
        receiver: FrameReceiver<RawVideoFrame>,
        metadata: ScreenCaptureMetadata,
        controller: Box<dyn SessionController>,
    ) -> Self {
        Self {
            receiver: Some(receiver),
            metadata,
            controller: Some(controller),
        }
    }

    #[inline]
    pub fn receiver(&self) -> Option<&FrameReceiver<RawVideoFrame>> {
        self.receiver.as_ref()
    }

    /// Takes ownership of the single-consumer video [`FrameReceiver`].
    #[inline]
    pub fn take_receiver(&mut self) -> Option<FrameReceiver<RawVideoFrame>> {
        self.receiver.take()
    }

    #[inline]
    pub fn metadata(&self) -> &ScreenCaptureMetadata {
        &self.metadata
    }

    /// Gracefully closes the capture stream/portal and awaits worker teardown.
    pub async fn stop(&mut self) -> Result<(), MediaError> {
        self.receiver.take();
        if let Some(mut ctrl) = self.controller.take() {
            ctrl.stop_async().await
        } else {
            Ok(())
        }
    }
}

impl Drop for ScreenCaptureSession {
    fn drop(&mut self) {
        if let Some(ctrl) = self.controller.take() {
            ctrl.signal_stop();
        }
    }
}

/// OS-agnostic screen/window video capture backend.
pub trait ScreenCaptureSource: Send + Sync + 'static {
    fn list_targets(
        &self,
    ) -> impl Future<Output = Result<Vec<CaptureTargetDescriptor>, MediaError>> + Send;

    fn start_capture(
        &self,
        req: ScreenCaptureRequest,
    ) -> impl Future<Output = Result<ScreenCaptureSession, MediaError>> + Send;
}

/// Isolated application or system loopback audio source (strictly separate from microphone input).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AppAudioTarget {
    /// System playback loopback / PipeWire sink monitor.
    SystemLoopback,
    /// Specific running application audio output stream.
    Application {
        id: String,
        process_id: Option<u32>,
        include_child_processes: bool,
    },
}

/// Discoverable application/system audio stream descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppAudioTargetDescriptor {
    pub target: AppAudioTarget,
    pub display_name: String,
    pub binary_name: Option<String>,
    pub process_id: Option<u32>,
}

/// Configuration for starting an isolated screenshare audio capture session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppAudioCaptureRequest {
    pub target: AppAudioTarget,
    pub channels: AudioChannels,
    pub queue_capacity: usize,
    #[serde(default)]
    pub audio_filter: ScreenshareAudioFilter,
}

impl Default for AppAudioCaptureRequest {
    fn default() -> Self {
        Self {
            target: AppAudioTarget::SystemLoopback,
            channels: AudioChannels::Stereo,
            queue_capacity: DEFAULT_AUDIO_QUEUE_CAPACITY,
            audio_filter: ScreenshareAudioFilter::default(),
        }
    }
}

/// Active application/system audio capture session producing `48 kHz` [`RawAudioFrame`] packets.
pub struct AudioCaptureSession {
    receiver: Option<FrameReceiver<RawAudioFrame>>,
    ended_rx: Option<flume::Receiver<Option<String>>>,
    startup_warning: Option<String>,
    target: AppAudioTarget,
    controller: Option<Box<dyn SessionController>>,
}

impl AudioCaptureSession {
    pub(crate) fn new(
        receiver: FrameReceiver<RawAudioFrame>,
        target: AppAudioTarget,
        controller: Box<dyn SessionController>,
    ) -> Self {
        Self {
            receiver: Some(receiver),
            ended_rx: None,
            startup_warning: None,
            target,
            controller: Some(controller),
        }
    }

    pub(crate) fn with_ended_receiver(mut self, ended_rx: flume::Receiver<Option<String>>) -> Self {
        self.ended_rx = Some(ended_rx);
        self
    }

    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) fn with_startup_warning(mut self, warning: Option<String>) -> Self {
        self.startup_warning = warning;
        self
    }

    #[inline]
    pub fn startup_warning(&self) -> Option<&str> {
        self.startup_warning.as_deref()
    }

    #[inline]
    pub fn receiver(&self) -> Option<&FrameReceiver<RawAudioFrame>> {
        self.receiver.as_ref()
    }

    /// Takes ownership of the single-consumer audio [`FrameReceiver`].
    #[inline]
    pub fn take_receiver(&mut self) -> Option<FrameReceiver<RawAudioFrame>> {
        self.receiver.take()
    }

    /// Takes ownership of the optional unexpected-end/error notification receiver.
    ///
    /// Receives `Some(reason)` on backend error or `None` on unexpected disconnect/EOF.
    #[inline]
    pub fn take_ended_receiver(&mut self) -> Option<flume::Receiver<Option<String>>> {
        self.ended_rx.take()
    }

    #[inline]
    pub fn target(&self) -> &AppAudioTarget {
        &self.target
    }

    /// Updates the active screenshare audio filter in place without stopping capture.
    #[inline]
    pub fn update_filter(&self, filter: &ScreenshareAudioFilter) {
        if let Some(ctrl) = self.controller.as_ref() {
            ctrl.update_audio_filter(filter);
        }
    }

    /// Gracefully stops the audio capture thread.
    pub async fn stop(&mut self) -> Result<(), MediaError> {
        self.receiver.take();
        if let Some(mut ctrl) = self.controller.take() {
            ctrl.stop_async().await
        } else {
            Ok(())
        }
    }

    /// Synchronously signals stop and joins the capture worker thread (do not call from Tokio/GPUI foreground threads).
    pub fn stop_blocking(&mut self) {
        self.receiver.take();
        if let Some(mut ctrl) = self.controller.take() {
            ctrl.stop_blocking();
        }
    }
}

impl Drop for AudioCaptureSession {
    fn drop(&mut self) {
        if let Some(ctrl) = self.controller.take() {
            ctrl.signal_stop();
        }
    }
}

/// OS-agnostic isolated application/system audio capture backend.
pub trait AppAudioCaptureSource: Send + Sync + 'static {
    fn list_targets(
        &self,
    ) -> impl Future<Output = Result<Vec<AppAudioTargetDescriptor>, MediaError>> + Send;

    /// Lazily enumerates active audio-producing applications grouped by canonical app identity,
    /// always excluding Ratrix itself and EasyEffects/virtual monitor plumbing.
    fn enumerate_audio_apps(
        &self,
    ) -> impl Future<Output = Result<Vec<AudioAppEntry>, MediaError>> + Send;

    fn start_capture(
        &self,
        req: AppAudioCaptureRequest,
    ) -> impl Future<Output = Result<AudioCaptureSession, MediaError>> + Send;
}

/// Global Push-to-Talk shortcut registration descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PttShortcutSpec {
    pub id: String,
    pub description: String,
    /// Optional OS trigger hint (e.g. `"Control+Alt+v"` on XDG Portal, `"F13"` / `"V"` on Win32).
    pub preferred_trigger: Option<String>,
}

/// Global Push-to-Talk state transitions emitted over a bounded `flume` channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PttEvent {
    Pressed {
        shortcut_id: String,
        timestamp_us: u64,
    },
    Released {
        shortcut_id: String,
        timestamp_us: u64,
    },
    BindingChanged {
        shortcut_id: String,
        trigger_description: String,
    },
}

/// Active global Push-to-Talk session.
pub struct GlobalPttSession {
    events: flume::Receiver<PttEvent>,
    bound_trigger: Option<String>,
    controller: Option<Box<dyn SessionController>>,
}

impl GlobalPttSession {
    pub(crate) fn new(
        events: flume::Receiver<PttEvent>,
        bound_trigger: Option<String>,
        controller: Box<dyn SessionController>,
    ) -> Self {
        Self {
            events,
            bound_trigger,
            controller: Some(controller),
        }
    }

    #[inline]
    pub fn events(&self) -> &flume::Receiver<PttEvent> {
        &self.events
    }

    #[inline]
    pub fn bound_trigger(&self) -> Option<&str> {
        self.bound_trigger.as_deref()
    }

    /// Gracefully unregisters the shortcut / closes the portal session.
    pub async fn stop(&mut self) -> Result<(), MediaError> {
        if let Some(mut ctrl) = self.controller.take() {
            ctrl.stop_async().await
        } else {
            Ok(())
        }
    }
}

impl Drop for GlobalPttSession {
    fn drop(&mut self) {
        if let Some(ctrl) = self.controller.take() {
            ctrl.signal_stop();
        }
    }
}

/// OS-agnostic global Push-to-Talk backend.
pub trait GlobalPttBackend: Send + Sync + 'static {
    fn start(
        &self,
        shortcut: PttShortcutSpec,
    ) -> impl Future<Output = Result<GlobalPttSession, MediaError>> + Send;
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    use super::*;
    use crate::channel::frame_channel;

    struct MockController {
        signalled: Arc<AtomicUsize>,
        stopped_async: Arc<AtomicUsize>,
    }

    impl SessionController for MockController {
        fn signal_stop(&self) {
            self.signalled.fetch_add(1, Ordering::SeqCst);
        }

        fn stop_async(
            &mut self,
        ) -> Pin<Box<dyn Future<Output = Result<(), MediaError>> + Send + '_>> {
            Box::pin(async move {
                self.signalled.fetch_add(1, Ordering::SeqCst);
                self.stopped_async.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    #[test]
    fn dropping_sessions_signals_stop_non_blockingly() {
        let sig = Arc::new(AtomicUsize::new(0));
        let async_cnt = Arc::new(AtomicUsize::new(0));

        let (_vtx, vrx) = frame_channel::<RawVideoFrame>(1);
        let vsess = ScreenCaptureSession::new(
            vrx,
            ScreenCaptureMetadata {
                source_kind: CaptureTargetKind::Monitor,
                width: Some(1920),
                height: Some(1080),
                restore_token: None,
            },
            Box::new(MockController {
                signalled: Arc::clone(&sig),
                stopped_async: Arc::clone(&async_cnt),
            }),
        );
        drop(vsess);

        let (_atx, arx) = frame_channel::<RawAudioFrame>(1);
        let asess = AudioCaptureSession::new(
            arx,
            AppAudioTarget::SystemLoopback,
            Box::new(MockController {
                signalled: Arc::clone(&sig),
                stopped_async: Arc::clone(&async_cnt),
            }),
        );
        drop(asess);

        let (_ptx, prx) = flume::bounded::<PttEvent>(4);
        let psess = GlobalPttSession::new(
            prx,
            Some("F13".to_owned()),
            Box::new(MockController {
                signalled: Arc::clone(&sig),
                stopped_async: Arc::clone(&async_cnt),
            }),
        );
        drop(psess);

        assert_eq!(sig.load(Ordering::SeqCst), 3);
        assert_eq!(async_cnt.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn stop_async_is_idempotent_and_prevents_duplicate_drop_signal() {
        let sig = Arc::new(AtomicUsize::new(0));
        let async_cnt = Arc::new(AtomicUsize::new(0));
        let (_vtx, vrx) = frame_channel::<RawVideoFrame>(1);

        let mut session = ScreenCaptureSession::new(
            vrx,
            ScreenCaptureMetadata {
                source_kind: CaptureTargetKind::Window,
                width: None,
                height: None,
                restore_token: Some("tok".to_owned()),
            },
            Box::new(MockController {
                signalled: Arc::clone(&sig),
                stopped_async: Arc::clone(&async_cnt),
            }),
        );

        session.stop().await.unwrap();
        session.stop().await.unwrap();
        drop(session);

        assert_eq!(async_cnt.load(Ordering::SeqCst), 1);
        assert_eq!(sig.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn capture_session_take_receiver_and_drop_signals_stop() {
        let sig = Arc::new(AtomicUsize::new(0));
        let async_cnt = Arc::new(AtomicUsize::new(0));
        let (_vtx, vrx) = frame_channel::<RawVideoFrame>(1);

        let mut video_sess = ScreenCaptureSession::new(
            vrx,
            ScreenCaptureMetadata {
                source_kind: CaptureTargetKind::Monitor,
                width: Some(1280),
                height: Some(720),
                restore_token: None,
            },
            Box::new(MockController {
                signalled: Arc::clone(&sig),
                stopped_async: Arc::clone(&async_cnt),
            }),
        );
        assert!(video_sess.receiver().is_some());
        assert!(video_sess.take_receiver().is_some());
        assert!(video_sess.receiver().is_none());
        assert!(video_sess.take_receiver().is_none());
        drop(video_sess);

        let (_atx, arx) = frame_channel::<RawAudioFrame>(1);
        let mut audio_sess = AudioCaptureSession::new(
            arx,
            AppAudioTarget::SystemLoopback,
            Box::new(MockController {
                signalled: Arc::clone(&sig),
                stopped_async: Arc::clone(&async_cnt),
            }),
        );
        assert!(audio_sess.receiver().is_some());
        assert!(audio_sess.take_receiver().is_some());
        assert!(audio_sess.receiver().is_none());
        assert!(audio_sess.take_receiver().is_none());
        drop(audio_sess);

        assert_eq!(sig.load(Ordering::SeqCst), 2);
    }
}
