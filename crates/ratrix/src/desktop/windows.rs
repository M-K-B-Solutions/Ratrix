//! Windows `Shell_NotifyIconW` system tray (`tray-icon`) & WinRT toast notifications (`notify-rust`).
//!
//! Zero `unsafe` code: attaches to GPUI's existing Win32 message pump via `ForegroundTrayInit`.
//! The `!Send` `TrayIcon` is built, updated (`ForegroundTray::apply`), and dropped exclusively on
//! GPUI's foreground thread by `ratrix_ui::ForegroundTraySlot`; it never crosses into Tokio.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use ratrix_ui::{
    create_desktop_bridge, DesktopBridge, DesktopCommand, DesktopEvent, ForegroundTray,
    ForegroundTrayInit, TrayPrimaryAction, TrayVisual, TrayVisualDelta,
};
use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
};

use crate::desktop::{
    icon::{generate_rgba32, TRAY_ICON_SIZE},
    media_host::DesktopMediaHost,
};

/// Main-thread owner of the `Shell_NotifyIconW` entry. Dropping it removes the icon.
struct WindowsForegroundTray {
    tray_icon: TrayIcon,
    primary_item: MenuItem,
    primary_action_is_hide: Arc<AtomicBool>,
    window_visible: bool,
    can_hide_to_tray: bool,
    active: Arc<AtomicBool>,
    window_visible_tx: tokio::sync::watch::Sender<bool>,
}

impl ForegroundTray for WindowsForegroundTray {
    fn apply(&mut self, delta: TrayVisualDelta<'_>) {
        if let Some(tooltip) = delta.tooltip {
            if let Err(err) = self.tray_icon.set_tooltip(Some(tooltip)) {
                tracing::debug!(?err, "Failed to update Windows tray tooltip");
            }
        }
        if let Some(has_unread) = delta.has_unread {
            match build_tray_icon(has_unread) {
                Ok(icon) => {
                    if let Err(err) = self.tray_icon.set_icon(Some(icon)) {
                        tracing::debug!(?err, "Failed to update Windows tray icon");
                    }
                }
                Err(err) => tracing::warn!(?err, "Failed to build Windows tray icon"),
            }
        }
        if delta.window_visible.is_some() || delta.can_hide_to_tray.is_some() {
            if let Some(visible) = delta.window_visible {
                self.window_visible = visible;
                self.window_visible_tx.send_if_modified(|current| {
                    if *current == visible {
                        false
                    } else {
                        *current = visible;
                        true
                    }
                });
            }
            if let Some(can_hide) = delta.can_hide_to_tray {
                self.can_hide_to_tray = can_hide;
            }
            let action = TrayPrimaryAction::from_state(self.window_visible, self.can_hide_to_tray);
            self.primary_item.set_text(action.label());
            self.primary_action_is_hide
                .store(action == TrayPrimaryAction::HideToTray, Ordering::Release);
        }
    }
}

impl Drop for WindowsForegroundTray {
    fn drop(&mut self) {
        // Stop forwarding clicks and release the handlers' `evt_tx` clones before the
        // `TrayIcon` field drops (which issues `NIM_DELETE`).
        self.active.store(false, Ordering::Release);
        TrayIconEvent::set_event_handler(None::<fn(TrayIconEvent)>);
        MenuEvent::set_event_handler(None::<fn(MenuEvent)>);
    }
}

fn build_tray_icon(has_unread: bool) -> Result<Icon, tray_icon::BadIcon> {
    Icon::from_rgba(
        generate_rgba32(has_unread),
        TRAY_ICON_SIZE as u32,
        TRAY_ICON_SIZE as u32,
    )
}

pub fn start_windows_host(
    bg_runtime: &tokio::runtime::Runtime,
    use_registered_aumid: bool,
    ringtone_settings: tokio::sync::watch::Receiver<(f32, bool)>,
) -> (
    DesktopBridge,
    Option<ForegroundTrayInit>,
    tokio::task::JoinHandle<()>,
) {
    let (bridge, endpoints) = create_desktop_bridge(true);
    let (window_visible_tx, window_visible_rx) = tokio::sync::watch::channel(true);
    let window_visible_tx_for_init = window_visible_tx.clone();
    let active_flag = Arc::new(AtomicBool::new(true));
    let active_for_init = Arc::clone(&active_flag);
    let evt_tx = endpoints.evt_tx.clone();

    let init_fn: ForegroundTrayInit = Box::new(move || {
        // Must match `TrayVisual::initial()`: the slot diffs every later update against it.
        let initial = TrayVisual::initial();
        let initial_action = initial.primary_action();
        let primary_action_is_hide = Arc::new(AtomicBool::new(
            initial_action == TrayPrimaryAction::HideToTray,
        ));

        let menu = Menu::new();
        let primary_item = MenuItem::new(initial_action.label(), true, None);
        let quit_item = MenuItem::new("Quit Ratrix", true, None);
        let primary_id = primary_item.id().clone();
        let quit_id = quit_item.id().clone();

        let _ = menu.append(&primary_item);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&quit_item);

        let icon = match build_tray_icon(initial.has_unread) {
            Ok(i) => i,
            Err(err) => {
                tracing::warn!(?err, "Failed to build Windows tray icon");
                return None;
            }
        };

        let tray_icon = match TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip(&initial.tooltip)
            .with_icon(icon)
            .build()
        {
            Ok(t) => t,
            Err(err) => {
                tracing::warn!(?err, "Failed to create Windows tray icon");
                return None;
            }
        };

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
                let _ = evt_tx_icon.try_send(DesktopEvent::ShowWindow {
                    activation_token: None,
                });
            }
        }));

        let evt_tx_menu = evt_tx.clone();
        let active_for_menu = Arc::clone(&active_for_init);
        let primary_action_for_menu = Arc::clone(&primary_action_is_hide);
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if !active_for_menu.load(Ordering::Acquire) {
                return;
            }
            if event.id == primary_id {
                let evt =
                    windows_primary_menu_event(primary_action_for_menu.load(Ordering::Acquire));
                let _ = evt_tx_menu.try_send(evt);
            } else if event.id == quit_id {
                let _ = evt_tx_menu.try_send(DesktopEvent::QuitRequested);
            }
        }));

        Some(Box::new(WindowsForegroundTray {
            tray_icon,
            primary_item,
            primary_action_is_hide,
            window_visible: initial.window_visible,
            can_hide_to_tray: initial.can_hide_to_tray,
            active: active_for_init,
            window_visible_tx: window_visible_tx_for_init,
        }) as Box<dyn ForegroundTray>)
    });

    let evt_tx_media = endpoints.evt_tx.clone();
    let theme_watcher_handle = super::theme_watcher::spawn_theme_watcher(
        bg_runtime,
        endpoints.evt_tx.clone(),
        window_visible_rx,
    );
    let cmd_handle = bg_runtime.spawn(async move {
        let mut media_host =
            DesktopMediaHost::with_ringtone_settings(evt_tx_media, ringtone_settings);
        while let Ok(cmd) = endpoints.cmd_rx.recv_async().await {
            match cmd {
                // Tooltip, unread-dot, and dynamic primary menu item updates are applied
                // synchronously on GPUI's foreground thread by `ForegroundTraySlot` (the
                // `TrayIcon` is `!Send`), which never forwards them here while a foreground tray
                // is installed. Still propagate `window_visible` on fallback paths.
                DesktopCommand::UpdateTray { window_visible, .. } => {
                    window_visible_tx.send_if_modified(|current| {
                        if *current == window_visible {
                            false
                        } else {
                            *current = window_visible;
                            true
                        }
                    });
                }
                DesktopCommand::SendNotification {
                    room_name,
                    sender,
                    summary,
                    ..
                } => {
                    tokio::task::spawn_blocking(move || {
                        let title = format_notification_title(&sender, &room_name);
                        let mut notification = notify_rust::Notification::new();
                        notification
                            .appname("Ratrix")
                            .summary(&title)
                            .body(&summary);
                        if let Some(app_id) = crate::desktop::resolve_windows_notification_app_id(
                            use_registered_aumid,
                        ) {
                            notification.app_id(app_id);
                        }
                        if let Err(err) = notification.show() {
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
                    break;
                }
            }
        }
        media_host.shutdown().await;
        theme_watcher_handle.abort();
        active_flag.store(false, Ordering::Release);
    });

    (bridge, Some(init_fn), cmd_handle)
}

fn windows_primary_menu_event(primary_action_is_hide: bool) -> DesktopEvent {
    if primary_action_is_hide {
        DesktopEvent::HideWindow
    } else {
        DesktopEvent::ShowWindow {
            activation_token: None,
        }
    }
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

#[cfg(test)]
mod tests {
    use ratrix_ui::{DesktopEvent, TrayPrimaryAction};

    use super::windows_primary_menu_event;

    #[test]
    fn windows_primary_menu_event_matches_dynamic_hide_flag() {
        assert_eq!(
            TrayPrimaryAction::from_state(true, true).label(),
            "Hide to Tray"
        );
        assert_eq!(windows_primary_menu_event(true), DesktopEvent::HideWindow);
        assert_eq!(
            TrayPrimaryAction::from_state(false, true).label(),
            "Show Ratrix"
        );
        assert_eq!(
            windows_primary_menu_event(false),
            DesktopEvent::ShowWindow {
                activation_token: None
            }
        );
    }
}
