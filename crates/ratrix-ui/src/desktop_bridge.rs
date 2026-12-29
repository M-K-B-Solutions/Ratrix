//! Platform-agnostic System Tray & Desktop Notification channel boundary for `ratrix-ui`.
//!
//! Zero `tokio` and zero OS-specific tray/notification dependencies live inside `ratrix-ui`.
//! The thin `ratrix` binary spawns platform backends on Linux (`ksni` + `notify-rust`) and
//! Windows (`tray-icon` + `notify-rust`) and communicates exclusively via bounded `flume` channels.

use std::{
    io::Cursor,
    path::{Path, PathBuf},
    sync::Arc,
};

use image::{ImageFormat, ImageReader};

pub const DESKTOP_CHANNEL_CAPACITY: usize = 64;

/// Maximum attachment payload size accepted for clipboard/drag-and-drop staging (32 MiB).
pub const MAX_STAGED_ATTACHMENT_BYTES: usize = 32 * 1024 * 1024;

/// Maximum number of files staged from a single drag-and-drop batch.
pub const MAX_DROPPED_ATTACHMENTS_PER_BATCH: usize = 8;

/// Maximum width or height accepted when decoding staged/clipboard images.
pub const MAX_STAGED_IMAGE_DIMENSION: u32 = 16_384;

/// Maximum total pixel count accepted when decoding staged/clipboard images.
pub const MAX_STAGED_IMAGE_PIXELS: u64 = 64_000_000;

/// Staged attachment payload ready for Pass 7J's composer preview tray and send path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedAttachment {
    pub id: String,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub data: Arc<[u8]>,
    pub is_image: bool,
}

impl StagedAttachment {
    /// Converts this staged attachment into `ratrix_core::CoreCommand::SendAttachment`.
    pub fn into_send_command(
        self,
        room_id: String,
        thread_root_event_id: Option<String>,
    ) -> ratrix_core::CoreCommand {
        ratrix_core::CoreCommand::SendAttachment {
            room_id,
            filename: self.filename,
            mime_type: self.mime_type,
            bytes: self.data,
            thread_root_event_id,
        }
    }
}

/// Normalized PNG image bytes and dimensions produced from clipboard paste bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedClipboardImage {
    pub png_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// Main-thread tray initializer (used on Windows to register `Shell_NotifyIconW` directly on
/// GPUI's Win32 message pump without `tokio` or `unsafe` in workspace crates).
pub use crate::foreground_tray::ForegroundTrayInit;

/// Host-injected callback staging an external desktop activation token (e.g. Wayland
/// `xdg_activation_v1` token captured from SNI tray clicks) without pulling OS crates into
/// `ratrix-ui`.
pub type ActivationTokenSinkFn = Arc<dyn Fn(Option<String>) + Send + Sync>;

/// Kind of synthesized desktop call ringtone played via [`DesktopMediaHost`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RingtoneKind {
    Incoming,
    OutgoingRingback,
}

/// Commands dispatched from foreground GPUI coordinator to the OS desktop host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopCommand {
    UpdateTray {
        tooltip: String,
        unread_count: u32,
        window_visible: bool,
        can_hide_to_tray: bool,
        logged_in: bool,
    },
    SendNotification {
        room_id: String,
        room_name: String,
        sender: String,
        summary: String,
    },
    SaveAttachmentToFile {
        path: PathBuf,
        filename: String,
        data: Arc<[u8]>,
    },
    ReadSpaceAvatarFile {
        space_id: String,
        path: PathBuf,
    },
    PlayAudioAttachment {
        room_id: String,
        event_id: String,
        filename: String,
        mime_type: String,
        data: Arc<[u8]>,
    },
    TogglePauseAudioAttachment,
    StopAudioAttachment,
    StageClipboardImage {
        bytes: Vec<u8>,
        suggested_filename: Option<String>,
        format_hint: Option<String>,
    },
    StageDroppedPaths {
        paths: Vec<PathBuf>,
    },
    StartVoiceNoteRecording,
    StopVoiceNoteRecording,
    CancelVoiceNoteRecording,
    StartRingtone {
        kind: RingtoneKind,
    },
    StopRingtone,
    OpenPath {
        path: PathBuf,
    },
    SetAnyWindowVisible {
        visible: bool,
    },
    Shutdown,
}

/// Events emitted by the OS tray & desktop media host back into GPUI's foreground coordinator.
#[derive(Debug, Clone, PartialEq)]
pub enum DesktopEvent {
    ShowWindow {
        activation_token: Option<String>,
    },
    HideWindow,
    QuitRequested,
    AttachmentSaved {
        filename: String,
        path_display: String,
    },
    AttachmentSaveFailed {
        filename: String,
        reason: String,
    },
    SpaceAvatarFileLoaded {
        space_id: String,
        data: Vec<u8>,
        mime_type: String,
    },
    SpaceAvatarFileReadFailed {
        space_id: String,
        reason: String,
    },
    AudioPlaybackProgress {
        room_id: String,
        event_id: String,
        is_playing: bool,
        position_ms: u64,
        duration_ms: u64,
    },
    AudioPlaybackFinished {
        room_id: String,
        event_id: String,
        error: Option<String>,
    },
    AttachmentsStaged {
        attachments: Vec<StagedAttachment>,
    },
    AttachmentStageFailed {
        errors: Vec<String>,
    },
    VoiceNoteRecordingProgress {
        elapsed_ms: u64,
        peak_level: f32,
        preview_bars: Vec<f32>,
    },
    VoiceNoteRecorded {
        filename: String,
        mime_type: String,
        duration_ms: u64,
        waveform: Vec<u16>,
        data: Vec<u8>,
    },
    VoiceNoteRecordingCancelled,
    VoiceNoteRecordingFailed {
        message: String,
    },
    OpenPathFailed {
        path_display: String,
        reason: String,
    },
    /// Emitted after an external theme file (`colors.toml`) is loaded, updated, or removed.
    ThemeReloaded,
}

/// Foreground GPUI handle for communicating with the OS tray & notification host.
#[derive(Clone)]
pub struct DesktopBridge {
    pub cmd_tx: flume::Sender<DesktopCommand>,
    pub evt_rx: flume::Receiver<DesktopEvent>,
    pub tray_available: bool,
}

impl DesktopBridge {
    /// Non-blocking dispatch suitable for GPUI callbacks.
    pub fn send(&self, cmd: DesktopCommand) {
        self.try_send(cmd);
    }

    /// Like [`Self::send`], but reports whether the command was queued.
    pub(crate) fn try_send(&self, cmd: DesktopCommand) -> bool {
        match self.cmd_tx.try_send(cmd) {
            Ok(()) => true,
            Err(err) => {
                tracing::debug!(?err, "Dropped DesktopCommand (channel full or closed)");
                false
            }
        }
    }

    /// Creates a disconnected no-op bridge for standalone tests.
    pub fn noop() -> Self {
        let (bridge, _endpoints) = create_desktop_bridge(false);
        bridge
    }
}

/// Background worker endpoints consumed by the platform tray/notification host in `crates/ratrix`.
pub struct DesktopWorkerEndpoints {
    pub cmd_rx: flume::Receiver<DesktopCommand>,
    pub evt_tx: flume::Sender<DesktopEvent>,
}

/// Creates a bounded `DesktopBridge` / `DesktopWorkerEndpoints` pair.
pub fn create_desktop_bridge(tray_available: bool) -> (DesktopBridge, DesktopWorkerEndpoints) {
    let (cmd_tx, cmd_rx) = flume::bounded(DESKTOP_CHANNEL_CAPACITY);
    let (evt_tx, evt_rx) = flume::bounded(DESKTOP_CHANNEL_CAPACITY);
    (
        DesktopBridge {
            cmd_tx,
            evt_rx,
            tray_available,
        },
        DesktopWorkerEndpoints { cmd_rx, evt_tx },
    )
}

/// Validates raw clipboard image bytes (PNG/JPEG/WebP/GIF), enforces size & dimension caps,
/// and normalizes non-PNG images to PNG without touching disk.
pub fn normalize_clipboard_image_bytes(
    bytes: &[u8],
    format_hint: Option<&str>,
    max_bytes: usize,
) -> Result<NormalizedClipboardImage, String> {
    if bytes.is_empty() {
        return Err("Clipboard image is empty.".to_owned());
    }
    if bytes.len() > max_bytes {
        return Err(format!(
            "Clipboard image exceeds {} MiB limit.",
            max_bytes / (1024 * 1024)
        ));
    }

    let guessed = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("Failed reading clipboard image header: {e}"))?;
    let format = guessed
        .format()
        .or_else(|| format_from_hint(format_hint))
        .ok_or_else(|| {
            "Unsupported clipboard image format (expected PNG, JPEG, WebP, or GIF).".to_owned()
        })?;

    let mut dim_reader = ImageReader::new(Cursor::new(bytes));
    dim_reader.set_format(format);
    let (width, height) = dim_reader
        .into_dimensions()
        .map_err(|e| format!("Invalid clipboard image header: {e}"))?;
    if width == 0 || height == 0 {
        return Err("Clipboard image has zero dimensions.".to_owned());
    }
    if width > MAX_STAGED_IMAGE_DIMENSION
        || height > MAX_STAGED_IMAGE_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_STAGED_IMAGE_PIXELS
    {
        return Err(format!(
            "Clipboard image dimensions ({width}x{height}) exceed safety limit."
        ));
    }

    let mut dec_reader = ImageReader::new(Cursor::new(bytes));
    dec_reader.set_format(format);
    let decoded = dec_reader
        .decode()
        .map_err(|e| format!("Failed decoding clipboard image: {e}"))?;

    let png_bytes = if format == ImageFormat::Png {
        bytes.to_vec()
    } else {
        let mut out = Cursor::new(Vec::new());
        decoded
            .write_to(&mut out, ImageFormat::Png)
            .map_err(|e| format!("Failed encoding clipboard image to PNG: {e}"))?;
        let vec = out.into_inner();
        if vec.len() > max_bytes {
            return Err(format!(
                "Normalized PNG clipboard image exceeds {} MiB limit.",
                max_bytes / (1024 * 1024)
            ));
        }
        vec
    };

    Ok(NormalizedClipboardImage {
        png_bytes,
        width,
        height,
    })
}

fn format_from_hint(hint: Option<&str>) -> Option<ImageFormat> {
    let raw = hint?.trim().to_ascii_lowercase();
    if raw.contains("png") {
        Some(ImageFormat::Png)
    } else if raw.contains("jpeg") || raw.contains("jpg") {
        Some(ImageFormat::Jpeg)
    } else if raw.contains("webp") {
        Some(ImageFormat::WebP)
    } else if raw.contains("gif") {
        Some(ImageFormat::Gif)
    } else {
        None
    }
}

/// Detects canonical MIME type, optional image `(width, height)`, and `is_image` for a staged file.
/// Probes magic bytes for PNG/JPEG/GIF/WebP first, falling back to `mime_guess::from_path`.
pub fn detect_staged_attachment_metadata(
    path: &Path,
    bytes: &[u8],
) -> (String, Option<(u32, u32)>, bool) {
    if let Ok(reader) = ImageReader::new(Cursor::new(bytes)).with_guessed_format() {
        if let Some(format) = reader.format() {
            let mime = match format {
                ImageFormat::Png => Some("image/png"),
                ImageFormat::Jpeg => Some("image/jpeg"),
                ImageFormat::Gif => Some("image/gif"),
                ImageFormat::WebP => Some("image/webp"),
                _ => None,
            };
            if let Some(mime_str) = mime {
                if let Ok((w, h)) = reader.into_dimensions() {
                    if w > 0 && h > 0 {
                        return (mime_str.to_owned(), Some((w, h)), true);
                    }
                }
                return (mime_str.to_owned(), None, true);
            }
        }
    }

    let guessed = mime_guess::from_path(path)
        .first_raw()
        .unwrap_or("application/octet-stream")
        .to_owned();
    let is_image = guessed.starts_with("image/");
    (guessed, None, is_image)
}

/// Action taken when the user clicks the main window close button (`X`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowCloseAction {
    /// Destroy the window and keep the process alive in the system tray.
    HideToTray,
    /// Minimize to the taskbar when tray-on-close is enabled but no tray daemon exists.
    Minimize,
    /// Destroy the window and quit the process cleanly.
    Quit,
}

impl WindowCloseAction {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HideToTray => "hide_to_tray",
            Self::Minimize => "minimize",
            Self::Quit => "quit",
        }
    }
}

/// Pure policy resolving what the main window close button (`X`) should do.
#[inline]
pub const fn resolve_window_close_action(
    minimize_to_tray_on_close: bool,
    tray_available: bool,
    quitting: bool,
) -> WindowCloseAction {
    if quitting || !minimize_to_tray_on_close {
        WindowCloseAction::Quit
    } else if tray_available {
        WindowCloseAction::HideToTray
    } else {
        WindowCloseAction::Minimize
    }
}

/// Pure policy deciding whether closing the last GPUI window keeps the app alive in the tray.
#[inline]
pub fn should_keep_alive_on_window_close(
    minimize_to_tray_on_close: bool,
    tray_available: bool,
    quitting: bool,
) -> bool {
    !quitting && minimize_to_tray_on_close && tray_available
}

/// Pure policy gating native OS desktop notifications against window focus and active room.
#[inline]
pub fn should_emit_desktop_notification(
    notifications_enabled: bool,
    window_open_and_active: bool,
    active_room_id: &str,
    incoming_room_id: &str,
) -> bool {
    if !notifications_enabled {
        return false;
    }
    if window_open_and_active && active_room_id == incoming_room_id {
        return false;
    }
    true
}

/// Pure policy gating native OS desktop notifications against Do Not Disturb status, global
/// notification preference, window focus, and active room.
#[inline]
pub fn should_emit_desktop_notification_for_status(
    notifications_enabled: bool,
    user_status: ratrix_core::SelectableUserStatus,
    window_open_and_active: bool,
    active_room_id: &str,
    incoming_room_id: &str,
) -> bool {
    if user_status.is_dnd() {
        return false;
    }
    should_emit_desktop_notification(
        notifications_enabled,
        window_open_and_active,
        active_room_id,
        incoming_room_id,
    )
}

#[cfg(test)]
mod tests {
    use super::{
        resolve_window_close_action, should_emit_desktop_notification,
        should_keep_alive_on_window_close, WindowCloseAction,
    };

    #[test]
    fn window_close_policy_never_strands_process_without_tray() {
        assert!(!should_keep_alive_on_window_close(false, true, false));
        assert!(!should_keep_alive_on_window_close(true, false, false));
        assert!(!should_keep_alive_on_window_close(true, true, true));
        assert!(should_keep_alive_on_window_close(true, true, false));

        assert_eq!(
            resolve_window_close_action(true, true, false),
            WindowCloseAction::HideToTray
        );
        assert_eq!(
            resolve_window_close_action(true, false, false),
            WindowCloseAction::Minimize
        );
        assert_eq!(
            resolve_window_close_action(false, true, false),
            WindowCloseAction::Quit
        );
        assert_eq!(
            resolve_window_close_action(true, true, true),
            WindowCloseAction::Quit
        );
        assert_eq!(WindowCloseAction::HideToTray.as_str(), "hide_to_tray");
        assert_eq!(WindowCloseAction::Minimize.as_str(), "minimize");
        assert_eq!(WindowCloseAction::Quit.as_str(), "quit");
    }

    #[test]
    fn notification_policy_suppresses_only_when_focused_on_same_room() {
        assert!(!should_emit_desktop_notification(false, false, "!a", "!b"));
        assert!(!should_emit_desktop_notification(true, true, "!a", "!a"));
        assert!(should_emit_desktop_notification(true, true, "!a", "!b"));
        assert!(should_emit_desktop_notification(true, false, "!a", "!a"));
    }

    #[test]
    fn normalize_clipboard_image_converts_jpeg_webp_gif_to_png() {
        use image::{ImageBuffer, ImageFormat, Rgba};

        let img: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_fn(4, 3, |x, y| {
            Rgba([(x * 50) as u8, (y * 60) as u8, 128, 255])
        });
        let dyn_img = image::DynamicImage::ImageRgba8(img);

        for (fmt, hint) in [
            (ImageFormat::Jpeg, "image/jpeg"),
            (ImageFormat::WebP, "image/webp"),
            (ImageFormat::Gif, "image/gif"),
        ] {
            let mut cursor = std::io::Cursor::new(Vec::new());
            if fmt == ImageFormat::Jpeg {
                dyn_img
                    .to_rgb8()
                    .write_to(&mut cursor, fmt)
                    .expect("encode");
            } else {
                dyn_img.write_to(&mut cursor, fmt).expect("encode");
            }
            let out = super::normalize_clipboard_image_bytes(
                &cursor.into_inner(),
                Some(hint),
                super::MAX_STAGED_ATTACHMENT_BYTES,
            )
            .expect("normalize to png");
            assert_eq!(out.width, 4);
            assert_eq!(out.height, 3);
            assert!(out.png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        }
    }
}
