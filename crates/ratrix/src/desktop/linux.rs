//! Linux StatusNotifierItem tray (`ksni`) & XDG D-Bus notifications (`notify-rust` / `zbus`).

use std::time::Duration;

use ksni::{menu::StandardItem, Icon, MenuItem, Tray, TrayMethods};
use ratrix_ui::{
    create_desktop_bridge, DesktopBridge, DesktopCommand, DesktopEvent, ForegroundTrayInit,
};

use crate::desktop::{
    icon::{generate_argb32, TRAY_ICON_SIZE},
    media_host::DesktopMediaHost,
};

struct RatrixLinuxTray {
    evt_tx: flume::Sender<DesktopEvent>,
    tooltip: String,
    unread_count: u32,
    window_visible: bool,
    logged_in: bool,
}

impl Tray for RatrixLinuxTray {
    fn id(&self) -> String {
        "dev.ratrix.desktop".to_owned()
    }

    fn title(&self) -> String {
        self.tooltip.clone()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        vec![Icon {
            width: TRAY_ICON_SIZE as i32,
            height: TRAY_ICON_SIZE as i32,
            data: generate_argb32(self.unread_count > 0),
        }]
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.evt_tx.try_send(DesktopEvent::ToggleWindow);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let toggle_label = if self.window_visible {
            "Hide Ratrix"
        } else {
            "Show Ratrix"
        };
        let status_label = if self.logged_in {
            if self.unread_count > 0 {
                format!("{} ({} unread)", self.tooltip, self.unread_count)
            } else {
                self.tooltip.clone()
            }
        } else {
            "Ratrix (Signed Out)".to_owned()
        };

        vec![
            StandardItem {
                label: status_label,
                enabled: false,
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: toggle_label.to_owned(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.evt_tx.try_send(DesktopEvent::ToggleWindow);
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit Ratrix".to_owned(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.evt_tx.try_send(DesktopEvent::QuitRequested);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

pub fn start_linux_host(
    bg_runtime: &tokio::runtime::Runtime,
) -> (
    DesktopBridge,
    Option<ForegroundTrayInit>,
    tokio::task::JoinHandle<()>,
) {
    let initial_tray_probe = bg_runtime.block_on(async {
        let (probe_tx, _probe_rx) = flume::bounded(1);
        let probe_tray = RatrixLinuxTray {
            evt_tx: probe_tx,
            tooltip: "Ratrix".to_owned(),
            unread_count: 0,
            window_visible: true,
            logged_in: false,
        };
        match tokio::time::timeout(Duration::from_secs(2), probe_tray.spawn()).await {
            Ok(Ok(handle)) => {
                let _ = handle.shutdown().await;
                true
            }
            Ok(Err(err)) => {
                tracing::info!(?err, "Linux StatusNotifierItem tray unavailable");
                false
            }
            Err(_) => {
                tracing::info!("Timed out probing Linux StatusNotifierItem tray");
                false
            }
        }
    });

    let (bridge, endpoints) = create_desktop_bridge(initial_tray_probe);

    let handle = bg_runtime.spawn(async move {
        let tray_handle = if initial_tray_probe {
            let tray = RatrixLinuxTray {
                evt_tx: endpoints.evt_tx.clone(),
                tooltip: "Ratrix".to_owned(),
                unread_count: 0,
                window_visible: true,
                logged_in: false,
            };
            match tokio::time::timeout(Duration::from_secs(2), tray.spawn()).await {
                Ok(Ok(h)) => Some(h),
                Ok(Err(err)) => {
                    tracing::warn!(?err, "Failed to register Linux SNI tray icon");
                    None
                }
                Err(_) => None,
            }
        } else {
            None
        };

        let mut media_host = DesktopMediaHost::new(endpoints.evt_tx.clone());

        while let Ok(cmd) = endpoints.cmd_rx.recv_async().await {
            match cmd {
                DesktopCommand::UpdateTray {
                    tooltip,
                    unread_count,
                    window_visible,
                    logged_in,
                } => {
                    if let Some(ref h) = tray_handle {
                        let _ = h
                            .update(|t| {
                                t.tooltip = tooltip;
                                t.unread_count = unread_count;
                                t.window_visible = window_visible;
                                t.logged_in = logged_in;
                            })
                            .await;
                    }
                }
                DesktopCommand::SendNotification {
                    room_name,
                    sender,
                    summary,
                    ..
                } => {
                    tokio::spawn(async move {
                        let title = format!("{sender} in #{room_name}");
                        if let Err(err) = notify_rust::Notification::new()
                            .appname("Ratrix")
                            .summary(&title)
                            .body(&summary)
                            .show_async()
                            .await
                        {
                            tracing::debug!(?err, "Failed to send Linux desktop notification");
                        }
                    });
                }
                DesktopCommand::SaveAttachmentToFile {
                    path,
                    filename,
                    data,
                } => {
                    media_host.handle_save_attachment(path, filename, data);
                }
                DesktopCommand::ReadSpaceAvatarFile { space_id, path } => {
                    media_host.handle_read_space_avatar(space_id, path);
                }
                DesktopCommand::PlayAudioAttachment {
                    room_id,
                    event_id,
                    filename,
                    mime_type,
                    data,
                } => {
                    media_host.handle_play_audio(room_id, event_id, filename, mime_type, data);
                }
                DesktopCommand::TogglePauseAudioAttachment => {
                    media_host.handle_toggle_pause_audio();
                }
                DesktopCommand::StopAudioAttachment => {
                    media_host.handle_stop_audio();
                }
                DesktopCommand::StageClipboardImage {
                    bytes,
                    suggested_filename,
                    format_hint,
                } => {
                    media_host.handle_stage_clipboard_image(bytes, suggested_filename, format_hint);
                }
                DesktopCommand::StageDroppedPaths { paths } => {
                    media_host.handle_stage_dropped_paths(paths);
                }
                DesktopCommand::StartVoiceNoteRecording => {
                    media_host.handle_start_voice_note_recording();
                }
                DesktopCommand::StopVoiceNoteRecording => {
                    media_host.handle_stop_voice_note_recording();
                }
                DesktopCommand::CancelVoiceNoteRecording => {
                    media_host.handle_cancel_voice_note_recording();
                }
                DesktopCommand::Shutdown => {
                    media_host.shutdown().await;
                    if let Some(ref h) = tray_handle {
                        let _ = h.shutdown().await;
                    }
                    break;
                }
            }
        }
        media_host.shutdown().await;
    });

    (bridge, None, handle)
}
