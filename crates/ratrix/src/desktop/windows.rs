//! Windows `Shell_NotifyIconW` system tray (`tray-icon`) & WinRT toast notifications (`notify-rust`).
//!
//! Zero `unsafe` code: attaches to GPUI's existing Win32 message pump via `ForegroundTrayInit`.

use std::{
    any::Any,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

use ratrix_ui::{
    create_desktop_bridge, DesktopBridge, DesktopCommand, DesktopEvent, ForegroundTrayInit,
};
use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
};

use crate::desktop::{
    icon::{generate_rgba32, TRAY_ICON_SIZE},
    media_host::DesktopMediaHost,
};

struct WindowsTrayGuard {
    _tray_icon: TrayIcon,
}

pub fn start_windows_host(
    bg_runtime: &tokio::runtime::Runtime,
) -> (
    DesktopBridge,
    Option<ForegroundTrayInit>,
    tokio::task::JoinHandle<()>,
) {
    let (bridge, endpoints) = create_desktop_bridge(true);
    let tray_slot: Arc<Mutex<Option<TrayIcon>>> = Arc::new(Mutex::new(None));
    let tray_slot_for_init = Arc::clone(&tray_slot);
    let active_flag = Arc::new(AtomicBool::new(true));
    let active_for_init = Arc::clone(&active_flag);
    let evt_tx = endpoints.evt_tx.clone();

    let init_fn: ForegroundTrayInit = Box::new(move || {
        let menu = Menu::new();
        let toggle_item = MenuItem::new("Show / Hide Ratrix", true, None);
        let quit_item = MenuItem::new("Quit Ratrix", true, None);
        let toggle_id = toggle_item.id().clone();
        let quit_id = quit_item.id().clone();

        let _ = menu.append(&toggle_item);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&quit_item);

        let icon = match Icon::from_rgba(
            generate_rgba32(false),
            TRAY_ICON_SIZE as u32,
            TRAY_ICON_SIZE as u32,
        ) {
            Ok(i) => i,
            Err(err) => {
                tracing::warn!(?err, "Failed to build Windows tray icon");
                return None;
            }
        };

        let tray_icon = match TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("Ratrix")
            .with_icon(icon)
            .build()
        {
            Ok(t) => t,
            Err(err) => {
                tracing::warn!(?err, "Failed to create Windows tray icon");
                return None;
            }
        };

        // Keep an updatable clone for tooltip/icon updates; return guard so TrayIcon lives on main thread.
        if let Ok(mut guard) = tray_slot_for_init.lock() {
            *guard = Some(tray_icon.clone());
        }

        // Push-based event callbacks invoked directly from Win32 message dispatch — zero polling
        // thread and zero idle CPU wakeups.
        let evt_tx_icon = evt_tx.clone();
        let active_for_icon = Arc::clone(&active_for_init);
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if !active_for_icon.load(Ordering::Acquire) {
                return;
            }
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                let _ = evt_tx_icon.try_send(DesktopEvent::ToggleWindow);
            }
        }));

        let evt_tx_menu = evt_tx.clone();
        let active_for_menu = Arc::clone(&active_for_init);
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if !active_for_menu.load(Ordering::Acquire) {
                return;
            }
            if event.id == toggle_id {
                let _ = evt_tx_menu.try_send(DesktopEvent::ToggleWindow);
            } else if event.id == quit_id {
                let _ = evt_tx_menu.try_send(DesktopEvent::QuitRequested);
            }
        }));

        Some(Box::new(WindowsTrayGuard {
            _tray_icon: tray_icon,
        }) as Box<dyn Any>)
    });

    let evt_tx_media = endpoints.evt_tx.clone();
    let cmd_handle = bg_runtime.spawn(async move {
        let mut media_host = DesktopMediaHost::new(evt_tx_media);
        while let Ok(cmd) = endpoints.cmd_rx.recv_async().await {
            match cmd {
                DesktopCommand::UpdateTray {
                    tooltip,
                    unread_count,
                    ..
                } => {
                    if let Ok(guard) = tray_slot.lock() {
                        if let Some(ref tray) = *guard {
                            let _ = tray.set_tooltip(Some(&tooltip));
                            if let Ok(icon) = Icon::from_rgba(
                                generate_rgba32(unread_count > 0),
                                TRAY_ICON_SIZE as u32,
                                TRAY_ICON_SIZE as u32,
                            ) {
                                let _ = tray.set_icon(Some(icon));
                            }
                        }
                    }
                }
                DesktopCommand::SendNotification {
                    room_name,
                    sender,
                    summary,
                    ..
                } => {
                    tokio::task::spawn_blocking(move || {
                        let title = format_notification_title(&sender, &room_name);
                        if let Err(err) = notify_rust::Notification::new()
                            .appname("Ratrix")
                            .summary(&title)
                            .body(&summary)
                            .show()
                        {
                            tracing::debug!(?err, "Failed to send Windows toast notification");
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
                DesktopCommand::StartRingtone { kind } => {
                    media_host.handle_start_ringtone(kind);
                }
                DesktopCommand::StopRingtone => {
                    media_host.handle_stop_ringtone();
                }
                DesktopCommand::OpenPath { path } => {
                    media_host.handle_open_path(path);
                }
                DesktopCommand::Shutdown => {
                    media_host.shutdown().await;
                    active_flag.store(false, Ordering::Release);
                    if let Ok(mut guard) = tray_slot.lock() {
                        guard.take();
                    }
                    break;
                }
            }
        }
        media_host.shutdown().await;
        active_flag.store(false, Ordering::Release);
    });

    (bridge, Some(init_fn), cmd_handle)
}

fn format_notification_title(sender: &str, room_name: &str) -> String {
    let trimmed_sender = sender.trim();
    let display_sender = if let Some(rest) = trimmed_sender.strip_prefix('@') {
        rest.split(':').next().unwrap_or(trimmed_sender)
    } else {
        trimmed_sender
    };
    let clean_room = room_name.trim().trim_start_matches('#');
    if clean_room.is_empty() {
        display_sender.to_owned()
    } else {
        format!("{display_sender} in #{clean_room}")
    }
}
