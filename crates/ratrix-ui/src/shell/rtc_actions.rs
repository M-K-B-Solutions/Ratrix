//! RTC call actions, fullscreen chrome, resize drags, encoder rack, video viewports, and soundboard.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{App, Context, PathPromptOptions, Window};
use ratrix_core::{
    sniff_audio_mime, state::CallNotificationType, validate_soundboard_audio_mime, AppState,
    AuthState, CallDisconnectStrategy, CallPowerLevelModerationAction, CoreCommand, LayoutMode,
    MAX_SOUNDBOARD_UPLOAD_BYTES,
};

use crate::{
    desktop_bridge::{DesktopCommand, RingtoneKind},
    fullscreen_chrome::{
        FullscreenChromePinContext, FullscreenChromeRegion, FullscreenChromeTimerOutcome,
    },
    layouts::shared::{
        clamp_layout_b_drawer_width, clamp_stage_split_ratio,
        compute_dragged_layout_b_drawer_width, compute_dragged_stage_split_ratio,
    },
    modals::settings_modal::SettingsTab,
    repaint_gate::{mic_meter_needs_repaint, TelemetrySurface},
    rtc_bridge::{
        is_local_preview_stream_key, local_preview_stream_key, should_show_dual_gpu_modal,
        RtcViewCommand, UiMicMeter, UiRtcState, UiVideoFrameReceiver,
    },
    views::{
        call_stage::{
            build_toggle_screenshare_audio_command, can_local_join_call_in_room, CallStageOverride,
            RemoteStreamContextMenuState,
        },
        encoder_rack::{should_refresh_targets_on_encoder_rack_action, EncoderRackTab},
        participant_mixer::{
            can_open_participant_mixer, can_open_signaling_participant_moderation_popover,
            reconcile_participant_mixer_popover_with_state, ParticipantMixerPopoverState,
        },
        soundboard_panel::{sanitize_stem_to_shortcode, ActivePadFlash, StagedSoundboardAudio},
    },
};

use super::*;

/// Returns `true` only when a call summary message should be dispatched for `room_id`:
/// strictly 1:1 DMs (`room.is_direct == true`) where the local user was not force-disconnected
/// and still has room membership and message-send permission (S7).
pub(crate) fn should_dispatch_call_summary(
    state: &AppState,
    room_id: &str,
    force_disconnected: bool,
) -> bool {
    !force_disconnected && state.can_send_call_summary(room_id)
}

impl RatrixShell {
    pub fn join_call_in_room(&mut self, room_id: String) {
        if room_id.trim().is_empty() || self.rtc_state.connection.is_active() {
            return;
        }
        if !can_local_join_call_in_room(&self.state, &self.rtc_state, &room_id) {
            Arc::make_mut(&mut self.rtc_state).call_notice = Some(
                "Cannot join call: your room permissions do not allow joining voice calls."
                    .to_owned(),
            );
            return;
        }
        if self.state.room_members_for(&room_id).is_none() {
            self.dispatch(CoreCommand::FetchRoomMembers {
                room_id: room_id.clone(),
            });
        }
        if let Some(inc) = self
            .state
            .incoming_call
            .as_ref()
            .filter(|inc| inc.room_id == room_id)
            .cloned()
        {
            self.call_starter_mxid = Some(inc.caller_user_id);
            self.dispatch(CoreCommand::DismissIncomingCall {
                room_id: Some(room_id.clone()),
            });
            if self.active_ringtone.is_some() {
                self.active_ringtone = None;
                self.dispatch_desktop(DesktopCommand::StopRingtone);
            }
        } else if self.state.active_call_member_count(&room_id) == 0 {
            self.call_starter_mxid = self.state.auth.user_id().map(str::to_owned);
            let is_direct = self
                .state
                .rooms
                .iter()
                .find(|r| r.id == room_id)
                .is_some_and(|r| r.is_direct);
            let notification_type = if is_direct {
                CallNotificationType::Ring
            } else {
                CallNotificationType::Notify
            };
            self.dispatch(CoreCommand::SendCallNotification {
                room_id: room_id.clone(),
                notification_type,
            });
            if is_direct {
                self.outgoing_ringing_room_id = Some(room_id.clone());
                if self.active_ringtone != Some(RingtoneKind::OutgoingRingback) {
                    self.active_ringtone = Some(RingtoneKind::OutgoingRingback);
                    self.dispatch_desktop(DesktopCommand::StartRingtone {
                        kind: RingtoneKind::OutgoingRingback,
                    });
                }
            }
        } else {
            self.call_starter_mxid = self.state.auth.user_id().map(str::to_owned);
        }
        self.dispatch_rtc(RtcViewCommand::JoinCall { room_id });
    }

    pub fn confirm_takeover_call(&mut self, room_id: String, cx: &mut Context<Self>) {
        if room_id.trim().is_empty() || self.rtc_state.connection.is_active() {
            return;
        }
        self.dispatch_rtc(RtcViewCommand::ForceJoinCall { room_id });
        cx.notify();
    }

    pub fn cancel_takeover_call(&mut self, cx: &mut Context<Self>) {
        self.dispatch_rtc(RtcViewCommand::CancelTakeoverPrompt);
        cx.notify();
    }

    pub fn dismiss_call_notice(&mut self, cx: &mut Context<Self>) {
        self.dispatch_rtc(RtcViewCommand::DismissCallNotice);
        cx.notify();
    }

    pub fn handle_audio_device_notice(
        &mut self,
        notice: crate::rtc_bridge::UiAudioDeviceNotice,
        cx: &mut Context<Self>,
    ) {
        let generation = self.toasts_and_updates.audio_device_toast.show(notice);
        cx.notify();
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            bg.timer(AUDIO_DEVICE_TOAST_TIMEOUT).await;
            let _ = this.update(cx, |shell, cx| {
                if shell
                    .toasts_and_updates
                    .audio_device_toast
                    .expire_if_generation(generation)
                {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn handle_audio_device_toast_action(
        &mut self,
        action: AudioDeviceToastAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(notice) = self.toasts_and_updates.audio_device_toast.notice.clone() else {
            return;
        };
        let effect = resolve_audio_device_toast_effect(&notice, action);
        self.toasts_and_updates.audio_device_toast.dismiss();
        match effect {
            AudioDeviceToastEffect::DismissOnly => {}
            AudioDeviceToastEffect::Dispatch(cmd) => {
                self.dispatch_rtc(cmd);
            }
            AudioDeviceToastEffect::OpenAudioSettings => {
                self.open_settings_tab(SettingsTab::Audio, window, cx);
                return;
            }
        }
        cx.notify();
    }

    pub fn answer_incoming_call(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.rtc_state.connection.is_active() {
            return;
        }
        let Some(inc) = self.state.incoming_call.clone() else {
            return;
        };
        if self.active_ringtone.is_some() {
            self.active_ringtone = None;
            self.dispatch_desktop(DesktopCommand::StopRingtone);
        }
        if cx.has_global::<ForegroundCoordinator>() {
            cx.global_mut::<ForegroundCoordinator>().active_ringtone = None;
        }
        self.call_starter_mxid = Some(inc.caller_user_id.clone());
        self.dispatch(CoreCommand::DismissIncomingCall {
            room_id: Some(inc.room_id.clone()),
        });
        if self.state.active_room_id != inc.room_id {
            self.dispatch(CoreCommand::SelectRoom(inc.room_id.clone()));
        }
        self.dispatch_rtc(RtcViewCommand::JoinCall {
            room_id: inc.room_id,
        });
        self.call_stage_override = CallStageOverride::Expanded;
        self.sync_video_viewport_visibility(window, cx);
        cx.notify();
    }

    pub fn decline_incoming_call(&mut self, cx: &mut Context<Self>) {
        let Some((room_id, notification_event_id)) = self
            .state
            .incoming_call
            .as_ref()
            .map(|i| (i.room_id.clone(), i.event_id.clone()))
        else {
            return;
        };
        if self.active_ringtone == Some(RingtoneKind::Incoming) {
            self.active_ringtone = None;
            self.dispatch_desktop(DesktopCommand::StopRingtone);
            if cx.has_global::<ForegroundCoordinator>() {
                cx.global_mut::<ForegroundCoordinator>().active_ringtone = None;
            }
        }
        self.dispatch(CoreCommand::DeclineIncomingCall {
            room_id,
            notification_event_id,
        });
        cx.notify();
    }

    pub fn handle_call_declined(
        &mut self,
        room_id: String,
        decliner_display_name: String,
        cx: &mut Context<Self>,
    ) {
        let was_outgoing = self.outgoing_ringing_room_id.as_deref() == Some(room_id.as_str());
        if was_outgoing {
            self.outgoing_ringing_room_id = None;
            let notice = if decliner_display_name.trim().is_empty() {
                "Call declined".to_owned()
            } else {
                format!("Call declined by {decliner_display_name}")
            };
            Arc::make_mut(&mut self.rtc_state).call_notice = Some(notice);
        }
        self.sync_ringtone_state(cx);
        cx.notify();
    }

    pub fn silence_incoming_call(&mut self, cx: &mut Context<Self>) {
        if self.state.incoming_call.is_none() {
            return;
        }
        if self.active_ringtone == Some(RingtoneKind::Incoming) {
            self.active_ringtone = None;
            self.dispatch_desktop(DesktopCommand::StopRingtone);
            if cx.has_global::<ForegroundCoordinator>() {
                cx.global_mut::<ForegroundCoordinator>().active_ringtone = None;
            }
        }
        self.dispatch(CoreCommand::SilenceIncomingCall);
        cx.notify();
    }

    pub(super) fn sync_ringtone_state(&mut self, cx: &mut Context<Self>) {
        let call_active = self.rtc_state.connection.is_active();
        let outgoing = self.outgoing_ringing_room_id.is_some()
            && self.outgoing_ringing_room_id.as_deref() == self.rtc_state.active_room_id.as_deref();
        let desired = resolve_desired_ringtone(
            self.state.incoming_call.as_ref(),
            call_active,
            outgoing,
            self.rtc_state.participants.len(),
            self.state.is_do_not_disturb(),
        );
        if desired != self.active_ringtone {
            self.active_ringtone = desired;
            match desired {
                Some(kind) => self.dispatch_desktop(DesktopCommand::StartRingtone { kind }),
                None => self.dispatch_desktop(DesktopCommand::StopRingtone),
            }
        }
        if cx.has_global::<ForegroundCoordinator>() {
            let coord = cx.global_mut::<ForegroundCoordinator>();
            coord.outgoing_ringing_room_id = self.outgoing_ringing_room_id.clone();
            coord.active_ringtone = self.active_ringtone;
        }
    }

    pub(super) fn schedule_incoming_call_expiry_timer(
        &mut self,
        event_id: String,
        room_id: String,
        expires_at_ms: u64,
        cx: &mut Context<Self>,
    ) {
        self.incoming_call_timer_gen = self.incoming_call_timer_gen.wrapping_add(1);
        let gen = self.incoming_call_timer_gen;
        let wait_ms = expires_at_ms
            .saturating_sub(current_unix_ms())
            .clamp(200, 65_000);
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            bg.timer(Duration::from_millis(wait_ms)).await;
            let _ = this.update(cx, |shell, cx| {
                if shell.incoming_call_timer_gen != gen {
                    return;
                }
                let still_same = shell
                    .state
                    .incoming_call
                    .as_ref()
                    .is_some_and(|inc| inc.event_id == event_id && inc.room_id == room_id);
                if still_same {
                    shell.dispatch(CoreCommand::ExpireIncomingCall {
                        room_id,
                        notification_event_id: event_id,
                    });
                    shell.sync_ringtone_state(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Returns `true` when the user is actively viewing the Call Stage in fullscreen mode.
    /// Reusable by future features (e.g. `v0.4.6` smart read receipts).
    #[inline]
    pub fn is_viewing_stage_fullscreen(&self) -> bool {
        matches!(self.state.auth, AuthState::LoggedIn(_))
            && self.stage_fullscreen
            && self.rtc_state.connection.is_active()
    }

    /// Returns the active connection health warning pill, if in a call and degraded.
    #[inline]
    pub fn active_connection_health_pill(&self) -> Option<crate::style::ConnectionHealthPillKind> {
        self.rtc_state
            .connection
            .is_active()
            .then(|| self.connection_health_pill.active())
            .flatten()
    }

    #[inline]
    pub(super) fn fullscreen_chrome_pin_context(&self) -> FullscreenChromePinContext {
        FullscreenChromePinContext {
            has_video: self.active_video_stream.is_some(),
            mixer_popover_open: self.participant_mixer_popover.is_some(),
            preview_context_menu_open: self.local_preview.context_menu_pos.is_some()
                || self.remote_stream_context_menu.is_some(),
            encoder_rack_open: self.encoder_rack_open,
            modal_open: self.active_modal.is_some(),
            telemetry_hud_expanded: self.telemetry_hud_expanded,
        }
    }

    #[inline]
    pub fn is_fullscreen_chrome_visible(&self) -> bool {
        !self.is_viewing_stage_fullscreen()
            || self
                .window_lifecycle
                .fullscreen_chrome
                .is_visible(self.fullscreen_chrome_pin_context())
    }

    pub(super) fn spawn_fullscreen_chrome_idle_timer(&mut self, cx: &mut Context<Self>) {
        let expected_gen = self.window_lifecycle.fullscreen_chrome.idle_timer_gen();
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| loop {
            let Ok(sleep_until) = this.update(cx, |shell, cx| {
                if !shell.is_viewing_stage_fullscreen() {
                    shell
                        .window_lifecycle
                        .fullscreen_chrome
                        .on_exit_fullscreen();
                    return None;
                }
                let pin = shell.fullscreen_chrome_pin_context();
                match shell.window_lifecycle.fullscreen_chrome.on_timer_tick(
                    expected_gen,
                    Instant::now(),
                    pin,
                ) {
                    FullscreenChromeTimerOutcome::Stale
                    | FullscreenChromeTimerOutcome::StopPinned => None,
                    FullscreenChromeTimerOutcome::SleepUntil(deadline) => Some(deadline),
                    FullscreenChromeTimerOutcome::Hide => {
                        cx.notify();
                        None
                    }
                }
            }) else {
                break;
            };
            let Some(deadline) = sleep_until else {
                break;
            };
            let wait = deadline.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                continue;
            }
            bg.timer(wait).await;
        })
        .detach();
    }

    pub fn handle_fullscreen_pointer_move(&mut self, cx: &mut Context<Self>) {
        if !self.is_viewing_stage_fullscreen() {
            return;
        }
        let pin = self.fullscreen_chrome_pin_context();
        let action = self
            .window_lifecycle
            .fullscreen_chrome
            .on_pointer_move(Instant::now(), pin);
        if action.start_timer {
            self.spawn_fullscreen_chrome_idle_timer(cx);
        }
        if action.needs_notify {
            cx.notify();
        }
    }

    pub fn set_fullscreen_chrome_hovered(
        &mut self,
        region: FullscreenChromeRegion,
        hovered: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_viewing_stage_fullscreen() {
            return;
        }
        let pin = self.fullscreen_chrome_pin_context();
        let window_hovered = window.is_window_hovered();
        let action = if !window_hovered {
            self.window_lifecycle
                .fullscreen_chrome
                .on_window_hover_changed(false, Instant::now(), pin)
        } else {
            self.window_lifecycle.fullscreen_chrome.on_hover_region(
                region,
                hovered,
                Instant::now(),
                pin,
            )
        };
        if action.start_timer {
            self.spawn_fullscreen_chrome_idle_timer(cx);
        }
        if action.needs_notify {
            cx.notify();
        }
    }

    pub(super) fn sync_fullscreen_window_hovered(
        &mut self,
        window_hovered: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.is_viewing_stage_fullscreen() || window_hovered {
            return;
        }
        let pin = self.fullscreen_chrome_pin_context();
        let action = self
            .window_lifecycle
            .fullscreen_chrome
            .on_window_hover_changed(false, Instant::now(), pin);
        if action.start_timer {
            self.spawn_fullscreen_chrome_idle_timer(cx);
        }
    }

    pub fn sync_fullscreen_chrome_timer(&mut self, cx: &mut Context<Self>) {
        if !self.is_viewing_stage_fullscreen() {
            return;
        }
        let pin = self.fullscreen_chrome_pin_context();
        let action = self
            .window_lifecycle
            .fullscreen_chrome
            .ensure_timer_armed(Instant::now(), pin);
        if action.start_timer {
            self.spawn_fullscreen_chrome_idle_timer(cx);
        }
    }

    pub fn close_encoder_rack(&mut self, cx: &mut Context<Self>) {
        if self.encoder_rack_open {
            self.encoder_rack_open = false;
            self.sync_fullscreen_chrome_timer(cx);
            cx.notify();
        }
    }

    pub fn toggle_telemetry_hud(&mut self, cx: &mut Context<Self>) {
        self.telemetry_hud_expanded = !self.telemetry_hud_expanded;
        self.sync_fullscreen_chrome_timer(cx);
        cx.notify();
    }

    pub fn open_remote_stream_context_menu(
        &mut self,
        participant_id: String,
        track_id: Option<String>,
        display_name: String,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) {
        self.local_preview.close_context_menu();
        self.remote_stream_context_menu = Some(RemoteStreamContextMenuState {
            participant_id,
            track_id,
            display_name,
            pos: (x, y),
        });
        cx.notify();
    }

    pub fn close_remote_stream_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.remote_stream_context_menu.take().is_some() {
            self.sync_fullscreen_chrome_timer(cx);
            cx.notify();
        }
    }

    pub fn set_main_window_hidden(
        &mut self,
        hidden: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.window_lifecycle.main_window_hidden == hidden {
            return;
        }
        self.window_lifecycle.main_window_hidden = hidden;
        if hidden {
            self.cancel_auto_mark_room_read();
        } else {
            self.schedule_auto_mark_room_read(cx);
        }
        self.sync_video_viewport_visibility(window, cx);
    }

    pub fn set_main_window_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.window_lifecycle.main_window_active == active {
            return;
        }
        self.window_lifecycle.main_window_active = active;
        if active {
            self.schedule_auto_mark_room_read(cx);
        } else {
            self.cancel_auto_mark_room_read();
        }
    }

    #[inline]
    pub fn is_layout_b_chat_drawer_collapsed(&self) -> bool {
        self.state.layout == LayoutMode::LayoutB
            && crate::layouts::layout_b::layout_b_shows_call_stage(&self.rtc_state.connection)
            && !self.state.right_chat_drawer_open
    }

    #[inline]
    pub fn can_auto_mark_active_room_read(&self) -> bool {
        can_auto_mark_room_read(AutoReadEligibility {
            logged_in: matches!(self.state.auth, AuthState::LoggedIn(_)),
            has_active_room: !self.state.active_room_id.trim().is_empty(),
            main_window_hidden: self.window_lifecycle.main_window_hidden,
            main_window_active: self.window_lifecycle.main_window_active,
            viewing_stage_fullscreen: self.is_viewing_stage_fullscreen(),
            layout_b_drawer_collapsed: self.is_layout_b_chat_drawer_collapsed(),
            main_timeline_scrolled_up: self.main_timeline_scrolled_up,
        })
    }

    #[inline]
    pub fn cancel_auto_mark_room_read(&mut self) {
        self.timeline_sync.auto_read_generation =
            self.timeline_sync.auto_read_generation.wrapping_add(1);
    }

    pub fn set_remote_video_watching(
        &mut self,
        participant_id: String,
        track_id: String,
        watching: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dispatch_rtc(RtcViewCommand::SetRemoteScreenshareWatching {
            participant_id: participant_id.clone(),
            video_track_id: track_id.clone(),
            subscribed: watching,
        });
        if !watching {
            if self
                .remote_stream_context_menu
                .as_ref()
                .is_some_and(|m| m.participant_id == participant_id)
            {
                self.remote_stream_context_menu = None;
                self.sync_fullscreen_chrome_timer(cx);
            }
            let key = (participant_id, track_id);
            if self.popped_out_stream_key.as_ref() == Some(&key) {
                self.popped_out_stream_key = None;
                let _ = close_popout_window_internally(cx);
            }
            let fallback = if cx.has_global::<ForegroundCoordinator>() {
                let coord = cx.global_mut::<ForegroundCoordinator>();
                coord.attached_video_streams.remove(&key);
                coord.maybe_emit_perf_state();
                coord
                    .attached_video_streams
                    .iter()
                    .find(|(k, _)| !is_local_preview_stream_key(k))
                    .or_else(|| coord.attached_video_streams.iter().next())
                    .map(|(k, v)| (k.clone(), v.clone()))
            } else {
                None
            };
            self.detach_remote_video_stream(&key, fallback, window, cx);
            if self.stage_fullscreen && self.active_video_stream.is_none() {
                self.set_stage_fullscreen(false, window, cx);
            }
        }
    }

    pub fn pop_out_remote_video(
        &mut self,
        key: (String, String),
        display_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if is_local_preview_stream_key(&key) {
            return;
        }
        let has_stream = cx
            .try_global::<ForegroundCoordinator>()
            .is_some_and(|c| c.attached_video_streams.contains_key(&key));
        if !has_stream {
            return;
        }
        if self.stage_fullscreen {
            self.set_stage_fullscreen(false, window, cx);
        }
        self.remote_stream_context_menu = None;
        if self.video_viewport.read(cx).active_stream_key() == Some(&key) {
            self.video_viewport.update(cx, |vp, cx| {
                vp.clear_stream(Some(window), cx);
            });
        }
        self.popped_out_stream_key = Some(key.clone());
        open_or_replace_stream_popout(key, display_name, cx);
        cx.notify();
    }

    pub fn dock_back_remote_video(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = close_popout_window_internally(cx);
        if let Some(key) = self.popped_out_stream_key.take() {
            if self.available_video_streams.contains(&key) {
                self.active_video_stream = Some(key);
            }
            self.sync_video_viewport_visibility(window, cx);
            cx.notify();
        }
    }

    pub fn set_stage_fullscreen(
        &mut self,
        fullscreen: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let logged_in = matches!(self.state.auth, AuthState::LoggedIn(_));
        let call_active = self.rtc_state.connection.is_active();
        if fullscreen {
            if !can_enter_stage_fullscreen(logged_in, call_active) {
                return;
            }
            self.stage_fullscreen = true;
            self.call_stage_override = CallStageOverride::Expanded;
            self.cancel_auto_mark_room_read();
            let action = self
                .window_lifecycle
                .fullscreen_chrome
                .on_enter_fullscreen(Instant::now(), self.fullscreen_chrome_pin_context());
            if action.start_timer {
                self.spawn_fullscreen_chrome_idle_timer(cx);
            }
            if !window.is_fullscreen() {
                window.toggle_fullscreen();
                self.window_lifecycle.stage_fullscreen_entered_os = true;
            } else {
                self.window_lifecycle.stage_fullscreen_entered_os = false;
            }
        } else if self.stage_fullscreen {
            self.stage_fullscreen = false;
            self.window_lifecycle.fullscreen_chrome.on_exit_fullscreen();
            if self.window_lifecycle.stage_fullscreen_entered_os && window.is_fullscreen() {
                window.toggle_fullscreen();
            }
            self.window_lifecycle.stage_fullscreen_entered_os = false;
            self.schedule_auto_mark_room_read(cx);
        } else {
            return;
        }
        self.remote_stream_context_menu = None;
        if cx.has_global::<ForegroundCoordinator>() {
            let coord = cx.global_mut::<ForegroundCoordinator>();
            coord.stage_fullscreen = self.stage_fullscreen;
            coord.maybe_emit_perf_state();
        }
        self.sync_video_viewport_visibility(window, cx);
        cx.notify();
    }

    pub fn toggle_stage_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_stage_fullscreen(!self.stage_fullscreen, window, cx);
    }

    #[inline]
    pub fn is_dragging_stage_vertical(&self) -> bool {
        matches!(
            self.window_lifecycle.active_resize_drag,
            Some(ActiveResizeDrag::StageVertical { .. })
        )
    }

    #[inline]
    pub fn is_dragging_layout_b_drawer(&self) -> bool {
        matches!(
            self.window_lifecycle.active_resize_drag,
            Some(ActiveResizeDrag::LayoutBDrawerHorizontal { .. })
        )
    }

    pub fn start_stage_vertical_resize(
        &mut self,
        start_y_px: f32,
        container_height_px: f32,
        cx: &mut Context<Self>,
    ) {
        self.window_lifecycle.active_resize_drag = Some(ActiveResizeDrag::StageVertical {
            start_y_px,
            start_ratio: clamp_stage_split_ratio(self.stage_split_ratio),
            container_height_px,
        });
        cx.notify();
    }

    pub fn start_layout_b_drawer_resize(&mut self, start_x_px: f32, cx: &mut Context<Self>) {
        self.window_lifecycle.active_resize_drag =
            Some(ActiveResizeDrag::LayoutBDrawerHorizontal {
                start_x_px,
                start_width_px: clamp_layout_b_drawer_width(self.layout_b_drawer_width_px),
            });
        cx.notify();
    }

    pub fn update_active_resize_drag(
        &mut self,
        mouse_x_px: f32,
        mouse_y_px: f32,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = self.window_lifecycle.active_resize_drag else {
            return;
        };
        let changed = match drag {
            ActiveResizeDrag::StageVertical {
                start_y_px,
                start_ratio,
                container_height_px,
            } => {
                let next = compute_dragged_stage_split_ratio(
                    start_ratio,
                    start_y_px,
                    mouse_y_px,
                    container_height_px,
                );
                let diff = (self.stage_split_ratio - next).abs() > 0.001;
                self.stage_split_ratio = next;
                diff
            }
            ActiveResizeDrag::LayoutBDrawerHorizontal {
                start_x_px,
                start_width_px,
            } => {
                let next =
                    compute_dragged_layout_b_drawer_width(start_width_px, start_x_px, mouse_x_px);
                let diff = (self.layout_b_drawer_width_px - next).abs() > 0.5;
                self.layout_b_drawer_width_px = next;
                diff
            }
        };
        if changed {
            cx.notify();
        }
    }

    pub fn finish_active_resize_drag(&mut self, cx: &mut Context<Self>) {
        if self.window_lifecycle.active_resize_drag.take().is_some() {
            cx.notify();
        }
    }

    pub fn maybe_join_voice_on_double_click(
        &mut self,
        room_id: &str,
        is_voice: bool,
        click_count: usize,
    ) {
        if should_join_voice_room_on_click(
            is_voice,
            click_count,
            self.rtc_state.connection.is_active(),
            self.rtc_state.active_room_id.as_deref(),
            room_id,
        ) {
            self.join_call_in_room(room_id.to_owned());
        }
    }

    pub fn has_active_call_video(&self) -> bool {
        crate::views::call_stage::has_active_call_video(
            &self.rtc_state,
            self.active_video_stream.as_ref(),
            &self.available_video_streams,
        )
    }

    pub fn disconnect_call(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((room_id, started)) = self.call_connected_at.take() {
            let caller_mxid = self
                .call_starter_mxid
                .take()
                .or_else(|| self.state.auth.user_id().map(str::to_owned))
                .unwrap_or_default();
            if should_dispatch_call_summary(&self.state, &room_id, false) {
                self.dispatch(CoreCommand::SendCallSummary {
                    room_id,
                    duration_secs: started.elapsed().as_secs(),
                    caller_mxid,
                });
            }
        } else {
            self.call_starter_mxid = None;
        }
        self.call_stage_override = CallStageOverride::Auto;
        self.outgoing_ringing_room_id = None;
        if self.stage_fullscreen {
            self.set_stage_fullscreen(false, window, cx);
        }
        self.remote_stream_context_menu = None;
        if self.popped_out_stream_key.take().is_some() {
            let _ = close_popout_window_internally(cx);
        }
        self.telemetry_hud_expanded = false;
        self.encoder_rack_open = false;
        self.screenshare_audio_popover_open = false;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        self.screenshare_audio_warning.dismiss();
        if cx.has_global::<ForegroundCoordinator>() {
            cx.global_mut::<ForegroundCoordinator>()
                .screenshare_audio_warning
                .dismiss();
        }
        self.dispatch_rtc(RtcViewCommand::LeaveCall);
        self.sync_ringtone_state(cx);
        self.sync_video_viewport_visibility(window, cx);
        cx.notify();
    }

    pub fn toggle_mic_mute_keybind(&mut self) {
        if !self.rtc_state.connection.is_active() {
            return;
        }
        self.dispatch_rtc(RtcViewCommand::TriggerKeybindAction(
            crate::keybindings::KeybindAction::ToggleMute,
        ));
    }

    pub fn toggle_deafen_keybind(&mut self) {
        if !self.rtc_state.connection.is_active() {
            return;
        }
        self.dispatch_rtc(RtcViewCommand::TriggerKeybindAction(
            crate::keybindings::KeybindAction::ToggleDeafen,
        ));
    }

    pub fn disconnect_call_keybind(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.rtc_state.connection.is_active() {
            return;
        }
        self.outgoing_ringing_room_id = None;
        if cx.has_global::<ForegroundCoordinator>() {
            cx.global_mut::<ForegroundCoordinator>()
                .outgoing_ringing_room_id = None;
        }
        let _ = close_popout_window_internally(cx);
        self.popped_out_stream_key = None;
        self.set_stage_fullscreen(false, window, cx);
        self.encoder_rack_open = false;
        self.screenshare_audio_popover_open = false;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        self.screenshare_audio_warning.dismiss();
        if cx.has_global::<ForegroundCoordinator>() {
            cx.global_mut::<ForegroundCoordinator>()
                .screenshare_audio_warning
                .dismiss();
        }
        self.dispatch_rtc(RtcViewCommand::TriggerKeybindAction(
            crate::keybindings::KeybindAction::DisconnectCall,
        ));
        self.sync_ringtone_state(cx);
        self.sync_video_viewport_visibility(window, cx);
        cx.notify();
    }

    pub fn toggle_screenshare_keybind(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.rtc_state.connection.is_active() {
            return;
        }
        if self.rtc_state.active_screenshare.is_some() {
            self.screenshare_audio_popover_open = false;
            self.screenshare_audio_warning.dismiss();
            if cx.has_global::<ForegroundCoordinator>() {
                cx.global_mut::<ForegroundCoordinator>()
                    .screenshare_audio_warning
                    .dismiss();
            }
            self.dispatch_rtc(RtcViewCommand::TriggerKeybindAction(
                crate::keybindings::KeybindAction::ToggleScreenshare,
            ));
            self.sync_video_viewport_visibility(window, cx);
            cx.notify();
        } else {
            // Direct entire-screen Quick-Share start via persisted QuickShareDefaults
            // (does NOT open Encoder Rack).
            self.encoder_rack_open = false;
            self.quick_share_modal_open = false;
            self.dispatch_rtc(RtcViewCommand::TriggerKeybindAction(
                crate::keybindings::KeybindAction::ToggleScreenshare,
            ));
            cx.notify();
        }
    }

    pub fn open_quick_share_config_modal(&mut self, cx: &mut Context<Self>) {
        self.keybind_recorder.cancel();
        self.quick_share_form
            .hydrate_from(&self.rtc_state.quick_share, cx);
        self.quick_share_modal_open = true;
        self.dispatch_rtc(RtcViewCommand::ProbeRuntimeEncoders);
        self.dispatch_rtc(RtcViewCommand::RefreshCaptureTargets);
        cx.notify();
    }

    pub fn close_quick_share_config_modal(&mut self, cx: &mut Context<Self>) {
        if self.quick_share_modal_open {
            self.quick_share_modal_open = false;
            self.quick_share_form.validation_error = None;
            cx.notify();
        }
    }

    pub fn save_quick_share_defaults(&mut self, cx: &mut Context<Self>) {
        match self
            .quick_share_form
            .build_validated(&self.rtc_state.hardware, cx)
        {
            Ok(saved) => {
                self.dispatch_rtc(RtcViewCommand::SaveQuickShareDefaults(saved));
                self.quick_share_modal_open = false;
            }
            Err(err) => {
                self.quick_share_form.validation_error = Some(err);
            }
        }
        cx.notify();
    }

    pub fn toggle_local_screenshare_audio(&mut self) {
        if let Some(cmd) = build_toggle_screenshare_audio_command(&self.rtc_state) {
            self.dispatch_rtc(cmd);
        }
    }

    pub fn toggle_screenshare_audio_popover(&mut self, cx: &mut Context<Self>) {
        if self.screenshare_audio_popover_open {
            self.screenshare_audio_popover_open = false;
            cx.notify();
            return;
        }
        if self.rtc_state.active_screenshare.is_none() {
            return;
        }
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        self.encoder_rack_form
            .audio_filter_picker
            .sync_from_filter(&self.rtc_state.screenshare_audio_filter);
        self.encoder_rack_form.draft.audio_filter =
            self.encoder_rack_form.audio_filter_picker.filter.clone();
        self.screenshare_audio_popover_open = true;
        self.dispatch_rtc(RtcViewCommand::RefreshAudioApps);
        cx.notify();
    }

    pub fn close_screenshare_audio_popover(&mut self, cx: &mut Context<Self>) {
        if self.screenshare_audio_popover_open {
            self.screenshare_audio_popover_open = false;
            cx.notify();
        }
    }

    pub fn set_screenshare_audio_filter_mode(
        &mut self,
        mode: crate::rtc_bridge::UiScreenshareAudioFilterMode,
        cx: &mut Context<Self>,
    ) {
        let next = self.encoder_rack_form.audio_filter_picker.set_mode(mode);
        self.encoder_rack_form.draft.audio_filter = next.clone();
        self.dispatch_rtc(crate::views::encoder_rack::build_update_audio_filter_command(&next));
        cx.notify();
    }

    pub fn toggle_screenshare_audio_app(&mut self, app_id: String, cx: &mut Context<Self>) {
        let next = self
            .encoder_rack_form
            .audio_filter_picker
            .toggle_app(&app_id);
        self.encoder_rack_form.draft.audio_filter = next.clone();
        self.dispatch_rtc(crate::views::encoder_rack::build_update_audio_filter_command(&next));
        cx.notify();
    }

    /// Stages audio filter mode changes inside the Encoder Rack draft without dispatching live
    /// RTC commands until the user clicks `[Apply Changes]`.
    pub fn stage_encoder_rack_audio_filter_mode(
        &mut self,
        mode: crate::rtc_bridge::UiScreenshareAudioFilterMode,
        cx: &mut Context<Self>,
    ) {
        crate::views::encoder_rack::stage_draft_audio_filter_mode(
            &mut self.encoder_rack_form.draft,
            &mut self.encoder_rack_form.audio_filter_picker,
            mode,
        );
        cx.notify();
    }

    /// Stages per-app checkbox toggles inside the Encoder Rack draft without dispatching live
    /// RTC commands until the user clicks `[Apply Changes]`.
    pub fn stage_encoder_rack_audio_app(&mut self, app_id: String, cx: &mut Context<Self>) {
        crate::views::encoder_rack::stage_draft_audio_filter_app(
            &mut self.encoder_rack_form.draft,
            &mut self.encoder_rack_form.audio_filter_picker,
            &app_id,
        );
        cx.notify();
    }

    pub fn set_dual_share_mode(&mut self, enabled: bool, cx: &mut Context<Self>) {
        crate::views::encoder_rack::set_draft_dual_share_mode(
            &mut self.encoder_rack_form.draft,
            enabled,
        );
        if !enabled {
            self.encoder_rack_form.active_dual_slot_picker = None;
        }
        cx.notify();
    }

    pub fn select_dual_share_layout(
        &mut self,
        layout: crate::rtc_bridge::UiDualShareLayout,
        cx: &mut Context<Self>,
    ) {
        crate::views::encoder_rack::set_draft_dual_share_layout(
            &mut self.encoder_rack_form.draft,
            layout,
        );
        if let Some(cmd) =
            crate::views::call_stage::build_dual_share_layout_command(&self.rtc_state, layout)
        {
            self.dispatch_rtc(cmd);
        }
        cx.notify();
    }

    pub fn swap_dual_share_slots(&mut self, cx: &mut Context<Self>) {
        if let Some(cmd) = crate::views::call_stage::build_dual_share_swap_command(&self.rtc_state)
        {
            self.encoder_rack_form.draft.dual_share.swapped =
                !self.encoder_rack_form.draft.dual_share.swapped;
            self.dispatch_rtc(cmd);
            cx.notify();
        }
    }

    pub fn toggle_dual_share_solo(
        &mut self,
        target: crate::rtc_bridge::UiDualShareFocusMode,
        cx: &mut Context<Self>,
    ) {
        if let Some(cmd) =
            crate::views::call_stage::build_dual_share_solo_toggle_command(&self.rtc_state, target)
        {
            if let RtcViewCommand::SetDualShareSolo(next_mode) = cmd {
                self.encoder_rack_form.draft.dual_share.focus_mode = next_mode;
            }
            self.dispatch_rtc(cmd);
            cx.notify();
        }
    }

    pub fn select_dual_share_slot_target(
        &mut self,
        slot: crate::rtc_bridge::UiDualShareSlot,
        target_id: Option<String>,
        label: Option<String>,
        cx: &mut Context<Self>,
    ) {
        crate::views::encoder_rack::select_draft_dual_share_slot_target(
            &mut self.encoder_rack_form.draft,
            slot,
            target_id.clone(),
            label.clone(),
        );
        self.encoder_rack_form.active_dual_slot_picker = None;
        if let Some(cmd) = crate::views::call_stage::build_dual_share_replace_slot_command(
            &self.rtc_state,
            slot,
            target_id,
            label,
        ) {
            self.dispatch_rtc(cmd);
        }
        cx.notify();
    }

    pub fn replace_dual_share_slot(
        &mut self,
        slot: crate::rtc_bridge::UiDualShareSlot,
        target_id: Option<String>,
        label: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(cmd) = crate::views::call_stage::build_dual_share_replace_slot_command(
            &self.rtc_state,
            slot,
            target_id,
            label,
        ) {
            self.dispatch_rtc(cmd);
            cx.notify();
        }
    }

    pub fn trigger_call_stage_replace_dual_slot(
        &mut self,
        slot: crate::rtc_bridge::UiDualShareSlot,
        cx: &mut Context<Self>,
    ) {
        // On Wayland portal sessions (<= 1 generic portal target), immediately trigger the
        // compositor portal picker for JUST this slot; on X11 / Windows with enumerated windows,
        // open the Encoder Rack focused on this slot's target list.
        if crate::views::encoder_rack::dual_share_source_selection_mode(
            &self.rtc_state.capture_targets,
        ) == crate::views::encoder_rack::DualShareSourceSelectionMode::WaylandPortal
        {
            self.replace_dual_share_slot(slot, None, None, cx);
        } else {
            self.encoder_rack_form.active_dual_slot_picker = Some(slot);
            self.open_encoder_rack(EncoderRackTab::Encoder, cx);
        }
    }

    pub fn handle_rtc_error(&mut self, scope: &str, message: &str, cx: &mut Context<Self>) {
        if self.screenshare_audio_warning.on_rtc_error(scope, message) {
            cx.notify();
        }
    }

    pub fn dismiss_screenshare_audio_warning(&mut self, cx: &mut Context<Self>) {
        let dismissed = self
            .screenshare_audio_warning
            .active_message()
            .map(str::to_owned);
        if self.screenshare_audio_warning.dismiss() {
            if cx.has_global::<ForegroundCoordinator>() {
                cx.global_mut::<ForegroundCoordinator>()
                    .screenshare_audio_warning
                    .dismiss();
            }
            if dismissed.is_some() && self.rtc_state.last_error == dismissed {
                self.dispatch_rtc(RtcViewCommand::DismissError);
            }
            cx.notify();
        }
    }

    pub fn open_encoder_rack(&mut self, tab: EncoderRackTab, cx: &mut Context<Self>) {
        let prev_tab = self.encoder_rack_form.tab;
        let opening_drawer = !self.encoder_rack_open;
        let targets_empty =
            self.rtc_state.capture_targets.is_empty() && self.rtc_state.audio_targets.is_empty();
        self.encoder_rack_form.tab = tab;
        if opening_drawer {
            if let Some(active) = self.rtc_state.active_screenshare.as_ref() {
                self.encoder_rack_form.hydrate_from_active_share(
                    active,
                    self.rtc_state.local_screenshare_audio_active,
                    &self.rtc_state.screenshare_audio_filter,
                    cx,
                );
            } else {
                self.encoder_rack_form
                    .audio_filter_picker
                    .sync_from_filter(&self.rtc_state.screenshare_audio_filter);
                self.encoder_rack_form.draft.audio_filter =
                    self.encoder_rack_form.audio_filter_picker.filter.clone();
            }
        }
        self.encoder_rack_open = true;
        self.screenshare_audio_popover_open = false;
        if should_refresh_targets_on_encoder_rack_action(
            opening_drawer,
            prev_tab,
            tab,
            targets_empty,
        ) {
            self.dispatch_rtc(RtcViewCommand::RefreshCaptureTargets);
        }
        cx.notify();
    }

    pub fn select_encoder_rack_tab(&mut self, tab: EncoderRackTab, cx: &mut Context<Self>) {
        let prev_tab = self.encoder_rack_form.tab;
        let targets_empty =
            self.rtc_state.capture_targets.is_empty() && self.rtc_state.audio_targets.is_empty();
        self.encoder_rack_form.tab = tab;
        if should_refresh_targets_on_encoder_rack_action(false, prev_tab, tab, targets_empty) {
            self.dispatch_rtc(RtcViewCommand::RefreshCaptureTargets);
        }
        cx.notify();
    }

    pub fn submit_screenshare_config(&mut self, is_update: bool, cx: &mut Context<Self>) {
        match self.encoder_rack_form.build_validated_config(
            &self.rtc_state.hardware,
            &self.rtc_state.capture_targets,
            cx,
        ) {
            Ok(cfg) => {
                if is_update {
                    if let Some(active) = self.rtc_state.active_screenshare.as_ref() {
                        let cmds = crate::views::encoder_rack::plan_live_screenshare_apply_commands(
                            active,
                            self.rtc_state.local_screenshare_audio_active,
                            &self.rtc_state.screenshare_audio_filter,
                            &self.rtc_state.hardware,
                            &cfg,
                        );
                        for cmd in cmds {
                            self.dispatch_rtc(cmd);
                        }
                    } else {
                        self.dispatch_rtc(RtcViewCommand::UpdateScreenshare(cfg));
                    }
                } else {
                    self.dispatch_rtc(RtcViewCommand::StartScreenshare(cfg));
                }
            }
            Err(err) => {
                self.encoder_rack_form.validation_error = Some(err);
            }
        }
        cx.notify();
    }

    pub fn confirm_dual_gpu_setup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let gpu_id = self.gpu_setup_form.selected_ui_gpu_id.clone();
        let gpu_device_id = gpu_id
            .as_deref()
            .and_then(|id| self.rtc_state.hardware.gpu_by_id(id))
            .map(|g| g.device_id);
        let default_encoder = self.gpu_setup_form.selected_encoder;
        self.encoder_rack_form.draft.preferred_backend = default_encoder;
        self.dispatch_rtc(RtcViewCommand::SaveGraphicsPreferences {
            ui_gpu_id: gpu_id,
            ui_gpu_device_id: gpu_device_id,
            default_encoder,
            mark_prompt_completed: true,
        });
        if self.active_modal == Some(ActiveModal::DualGpuSetup) {
            self.active_modal = None;
        }
        if matches!(self.state.auth, AuthState::LoggedIn(_)) {
            self.composer_input
                .update(cx, |input, cx| input.focus(window, cx));
        } else {
            self.login_form.focus_initial(window, cx);
        }
        cx.notify();
    }

    #[inline]
    pub fn is_watching_local_preview(&self) -> bool {
        self.local_preview.attached
            && self.local_preview.watching
            && self
                .active_video_stream
                .as_ref()
                .is_some_and(is_local_preview_stream_key)
    }

    pub fn sync_local_preview_backend_flag(&mut self) {
        let active_is_local = self
            .active_video_stream
            .as_ref()
            .is_some_and(is_local_preview_stream_key);
        let local_popped_out = crate::views::stream_popout::should_show_popout_placeholder(
            self.active_video_stream.as_ref(),
            self.popped_out_stream_key.as_ref(),
        );
        let eff = self.local_preview.effective_backend_enabled(
            active_is_local,
            self.is_call_stage_currently_visible() && !local_popped_out,
        );
        if self.local_preview.last_dispatched_enabled != Some(eff) {
            self.local_preview.last_dispatched_enabled = Some(eff);
            self.dispatch_rtc(RtcViewCommand::SetLocalScreensharePreviewEnabled(eff));
        }
    }

    pub fn open_local_preview_context_menu(&mut self, x: f32, y: f32, cx: &mut Context<Self>) {
        self.sidebar_room_context_menu = None;
        self.room_header_actions_menu = None;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        self.local_preview.open_context_menu(x, y);
        cx.notify();
    }

    pub fn close_local_preview_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.local_preview.close_context_menu() {
            self.sync_fullscreen_chrome_timer(cx);
            cx.notify();
        }
    }

    pub fn toggle_voice_details_popover(&mut self, x: f32, y: f32, cx: &mut Context<Self>) {
        if self.voice_details_popover.take().is_some() {
            cx.notify();
            return;
        }
        self.sidebar_room_context_menu = None;
        self.room_header_actions_menu = None;
        self.profile_popover = None;
        self.participant_mixer_popover = None;
        self.local_preview.close_context_menu();
        self.voice_details_popover = Some(VoiceDetailsPopoverState { anchor_pos: (x, y) });
        cx.notify();
    }

    pub fn close_voice_details_popover(&mut self, cx: &mut Context<Self>) {
        if self.voice_details_popover.take().is_some() {
            cx.notify();
        }
    }

    pub fn toggle_profile_popover(&mut self, x: f32, y: f32, cx: &mut Context<Self>) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        let opened = toggle_profile_popover_state(&mut self.profile_popover, (x, y));
        if opened {
            self.sidebar_room_context_menu = None;
            self.room_header_actions_menu = None;
            self.space_header_actions_menu = None;
            self.voice_details_popover = None;
            self.participant_mixer_popover = None;
            self.local_preview.close_context_menu();
        }
        cx.notify();
    }

    pub fn close_profile_popover(&mut self, cx: &mut Context<Self>) {
        if close_profile_popover_state(&mut self.profile_popover) {
            cx.notify();
        }
    }

    pub fn toggle_profile_status_submenu(&mut self, cx: &mut Context<Self>) {
        if self.profile_popover.is_some() {
            toggle_profile_status_submenu_state(&mut self.profile_popover);
            cx.notify();
        }
    }

    pub fn select_user_status(
        &mut self,
        status: ratrix_core::SelectableUserStatus,
        cx: &mut Context<Self>,
    ) {
        let cmd = select_profile_status_transition(
            &mut self.profile_popover,
            Arc::make_mut(&mut self.state),
            status,
        );
        self.sync_ringtone_state(cx);
        self.dispatch(cmd);
        cx.notify();
    }

    pub fn open_participant_volume_mixer(
        &mut self,
        participant_id: String,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) {
        let own_user_id = self.state.auth.user_id();
        let allowed = self
            .rtc_state
            .participants
            .get(&participant_id)
            .is_some_and(|p| can_open_participant_mixer(p, &self.rtc_state, own_user_id));
        if !allowed {
            return;
        }
        self.sidebar_room_context_menu = None;
        self.room_header_actions_menu = None;
        self.space_header_actions_menu = None;
        self.voice_details_popover = None;
        self.pinned_popover = None;
        self.member_action_popover = None;
        self.local_preview.close_context_menu();
        if let Some(active_room_id) = self.rtc_state.active_room_id.clone() {
            if self.state.room_members_for(&active_room_id).is_none() {
                self.dispatch(CoreCommand::FetchRoomMembers {
                    room_id: active_room_id,
                });
            }
        }
        self.participant_mixer_popover =
            Some(ParticipantMixerPopoverState::sfu(participant_id, (x, y)));
        cx.notify();
    }

    pub fn open_signaling_participant_moderation_popover(
        &mut self,
        key: String,
        room_id: String,
        user_id: String,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) {
        if !can_open_signaling_participant_moderation_popover(&self.state, &room_id, &user_id) {
            return;
        }
        self.sidebar_room_context_menu = None;
        self.room_header_actions_menu = None;
        self.space_header_actions_menu = None;
        self.voice_details_popover = None;
        self.pinned_popover = None;
        self.member_action_popover = None;
        self.local_preview.close_context_menu();
        if self.state.room_members_for(&room_id).is_none() {
            self.dispatch(CoreCommand::FetchRoomMembers {
                room_id: room_id.clone(),
            });
        }
        self.participant_mixer_popover = Some(ParticipantMixerPopoverState::signaling(
            key,
            room_id,
            user_id,
            (x, y),
        ));
        cx.notify();
    }

    pub fn toggle_signaling_participant_moderation_popover(
        &mut self,
        key: String,
        room_id: String,
        user_id: String,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) {
        if self
            .participant_mixer_popover
            .as_ref()
            .is_some_and(|p| p.participant_id == key)
        {
            self.participant_mixer_popover = None;
            cx.notify();
            return;
        }
        self.open_signaling_participant_moderation_popover(key, room_id, user_id, x, y, cx);
    }

    pub fn disconnect_call_participant(
        &mut self,
        room_id: String,
        target_user_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(snap) = self.state.room_members_for(&room_id) else {
            return;
        };
        let Some(target) = snap.members.iter().find(|m| m.user_id == target_user_id) else {
            return;
        };
        let is_direct = self
            .state
            .rooms
            .iter()
            .find(|r| r.id == room_id)
            .is_some_and(|r| r.is_direct);
        let Some(strategy) =
            snap.resolve_call_disconnect_strategy(self.state.auth.user_id(), target, is_direct)
        else {
            return;
        };
        match strategy {
            CallDisconnectStrategy::RedactCallMembership { reason } => {
                self.dispatch(CoreCommand::DisconnectCallParticipant {
                    room_id,
                    user_id: target_user_id,
                    reason,
                });
            }
        }
        self.close_participant_volume_mixer(cx);
    }

    pub fn mute_call_participant(
        &mut self,
        room_id: String,
        target_user_id: String,
        mute: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(snap) = self.state.room_members_for(&room_id) else {
            return;
        };
        let Some(target) = snap.members.iter().find(|m| m.user_id == target_user_id) else {
            return;
        };
        let is_direct = self
            .state
            .rooms
            .iter()
            .find(|r| r.id == room_id)
            .is_some_and(|r| r.is_direct);
        let local_uid = self.state.auth.user_id();
        let expected_action = if mute {
            CallPowerLevelModerationAction::MuteInCall
        } else {
            CallPowerLevelModerationAction::UnmuteInCall
        };
        if snap.resolve_call_mute_action(local_uid, target, is_direct) != Some(expected_action) {
            return;
        }
        self.dispatch(CoreCommand::ModerateCallPowerLevel {
            room_id,
            user_id: target_user_id,
            action: expected_action,
        });
        self.close_participant_volume_mixer(cx);
    }

    pub fn toggle_participant_volume_mixer(
        &mut self,
        participant_id: String,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) {
        if self
            .participant_mixer_popover
            .as_ref()
            .is_some_and(|p| p.participant_id == participant_id)
        {
            self.participant_mixer_popover = None;
            cx.notify();
            return;
        }
        self.open_participant_volume_mixer(participant_id, x, y, cx);
    }

    pub fn close_participant_volume_mixer(&mut self, cx: &mut Context<Self>) {
        if self.participant_mixer_popover.take().is_some() {
            self.sync_fullscreen_chrome_timer(cx);
            cx.notify();
        }
    }

    #[inline]
    pub fn is_participant_volume_mixer_open_for(&self, participant_id: &str) -> bool {
        self.participant_mixer_popover
            .as_ref()
            .is_some_and(|p| p.participant_id == participant_id)
    }

    pub fn toggle_local_screenshare_preview(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next = !self.is_watching_local_preview();
        self.set_local_preview_watching(next, window, cx);
    }

    pub fn set_local_preview_watching(
        &mut self,
        watching: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prev_watching = self.local_preview.watching;
        self.local_preview.set_watching(watching);
        if cx.has_global::<ForegroundCoordinator>() {
            cx.global_mut::<ForegroundCoordinator>()
                .local_preview_watching = watching;
        }
        if prev_watching != watching {
            tracing::info!(
                watching,
                attached = self.local_preview.attached,
                "UI local screenshare preview watching toggled"
            );
        }
        let local_key = local_preview_stream_key();

        if watching {
            if let Some(rx) = cx
                .try_global::<ForegroundCoordinator>()
                .and_then(|c| c.attached_video_streams.get(&local_key).cloned())
            {
                self.local_preview.attached = true;
                if !self.available_video_streams.contains(&local_key) {
                    self.available_video_streams.push(local_key.clone());
                }
                self.active_video_stream = Some(local_key.clone());
                self.call_stage_override = CallStageOverride::Expanded;
                if self.is_call_stage_currently_visible() {
                    self.video_viewport.update(cx, |vp, cx| {
                        vp.attach_stream(local_key, rx, Some(window), cx);
                    });
                }
            }
        } else if self
            .active_video_stream
            .as_ref()
            .is_some_and(is_local_preview_stream_key)
        {
            let remote_fb = cx.try_global::<ForegroundCoordinator>().and_then(|c| {
                c.attached_video_streams
                    .iter()
                    .find(|(k, _)| !is_local_preview_stream_key(k))
                    .map(|(k, v)| (k.clone(), v.clone()))
            });
            if let Some((fb_key, fb_rx)) = remote_fb {
                self.active_video_stream = Some(fb_key.clone());
                self.attach_or_clear_viewport_for_visibility(fb_key, fb_rx, window, cx);
            } else {
                self.active_video_stream = None;
                self.video_viewport.update(cx, |vp, cx| {
                    vp.clear_stream(Some(window), cx);
                });
            }
        }

        self.sync_local_preview_backend_flag();
        cx.notify();
    }

    pub fn stop_screenshare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        tracing::info!("UI Stop Share triggered");
        self.screenshare_audio_popover_open = false;
        self.encoder_rack_form.active_dual_slot_picker = None;
        crate::views::encoder_rack::reset_dual_share_runtime_statuses(
            &mut self.encoder_rack_form.draft,
        );
        self.screenshare_audio_warning.dismiss();
        if cx.has_global::<ForegroundCoordinator>() {
            cx.global_mut::<ForegroundCoordinator>()
                .screenshare_audio_warning
                .dismiss();
        }
        self.local_preview.on_detached();
        let local_key = local_preview_stream_key();
        self.available_video_streams.retain(|k| k != &local_key);

        if self
            .active_video_stream
            .as_ref()
            .is_some_and(is_local_preview_stream_key)
        {
            let remote_fb = cx.try_global::<ForegroundCoordinator>().and_then(|c| {
                c.attached_video_streams
                    .iter()
                    .find(|(k, _)| !is_local_preview_stream_key(k))
                    .map(|(k, v)| (k.clone(), v.clone()))
            });
            if let Some((fb_key, fb_rx)) = remote_fb {
                self.active_video_stream = Some(fb_key.clone());
                self.attach_or_clear_viewport_for_visibility(fb_key, fb_rx, window, cx);
            } else {
                self.active_video_stream = None;
                self.video_viewport.update(cx, |vp, cx| {
                    vp.clear_stream(Some(window), cx);
                });
            }
        }

        self.local_preview.last_dispatched_enabled = Some(false);
        self.dispatch_rtc(RtcViewCommand::SetLocalScreensharePreviewEnabled(false));
        self.dispatch_rtc(RtcViewCommand::StopScreenshare);
        cx.notify();
    }

    pub(super) fn report_main_viewport_state(&self, cx: &mut App) {
        let main_remote_key = self
            .video_viewport
            .read(cx)
            .active_stream_key()
            .filter(|k| !is_local_preview_stream_key(k))
            .cloned();
        let visible = !self.window_lifecycle.main_window_hidden && main_remote_key.is_some();
        report_main_viewport_visibility(main_remote_key, visible, cx);
    }

    pub(super) fn attach_or_clear_viewport_for_visibility(
        &mut self,
        key: (String, String),
        rx: UiVideoFrameReceiver,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.popped_out_stream_key.as_ref() == Some(&key) {
            self.video_viewport.update(cx, |vp, cx| {
                vp.clear_stream(Some(window), cx);
            });
            self.report_main_viewport_state(cx);
            return;
        }
        if self.is_call_stage_currently_visible() {
            self.video_viewport.update(cx, |vp, cx| {
                vp.attach_stream(key, rx, Some(window), cx);
            });
        } else {
            self.video_viewport.update(cx, |vp, cx| {
                vp.clear_stream(Some(window), cx);
            });
        }
        self.report_main_viewport_state(cx);
    }

    pub fn select_video_stream(
        &mut self,
        key: (String, String),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rx_opt = cx
            .try_global::<ForegroundCoordinator>()
            .and_then(|c| c.attached_video_streams.get(&key).cloned());
        if let Some(rx) = rx_opt {
            if is_local_preview_stream_key(&key) {
                let prev_watching = self.local_preview.watching;
                self.local_preview.set_watching(true);
                if cx.has_global::<ForegroundCoordinator>() {
                    cx.global_mut::<ForegroundCoordinator>()
                        .local_preview_watching = true;
                }
                if !prev_watching {
                    tracing::info!(
                        watching = true,
                        attached = self.local_preview.attached,
                        "UI local screenshare preview watching toggled"
                    );
                }
            } else {
                self.local_preview.close_context_menu();
            }
            self.active_video_stream = Some(key.clone());
            if self.popped_out_stream_key.as_ref() == Some(&key) {
                self.video_viewport.update(cx, |vp, cx| {
                    vp.clear_stream(Some(window), cx);
                });
            } else if self.is_call_stage_currently_visible() {
                self.video_viewport.update(cx, |vp, cx| {
                    vp.attach_stream(key, rx, Some(window), cx);
                });
            }
            self.sync_local_preview_backend_flag();
            cx.notify();
        }
    }

    pub fn is_call_stage_currently_visible(&self) -> bool {
        if should_suspend_main_viewport(self.window_lifecycle.main_window_hidden) {
            return false;
        }
        if self.stage_fullscreen
            && self.rtc_state.connection.is_active()
            && matches!(self.state.auth, AuthState::LoggedIn(_))
        {
            return true;
        }
        let is_voice_room = self
            .state
            .active_room()
            .is_some_and(|r| r.kind == ratrix_core::RoomKind::Voice);
        crate::layouts::shared::CallUiVisibility::compute_with_media(
            self.state.layout,
            self.rtc_state.connection.is_active(),
            self.call_stage_override,
            self.has_active_call_video(),
            &self.state.active_room_id,
            self.rtc_state.active_room_id.as_deref(),
            is_voice_room,
        )
        .call_stage_visible
    }

    pub fn sync_video_viewport_visibility(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_call_stage_currently_visible() {
            let active_is_local = self
                .active_video_stream
                .as_ref()
                .is_some_and(is_local_preview_stream_key);
            if active_is_local {
                let needs_clear = {
                    let vp = self.video_viewport.read(cx);
                    vp.active_stream_key().is_some() || vp.has_retained_images()
                };
                if needs_clear {
                    self.video_viewport.update(cx, |vp, cx| {
                        vp.clear_stream(Some(window), cx);
                    });
                }
            } else {
                let needs_suspend = {
                    let vp = self.video_viewport.read(cx);
                    vp.active_stream_key().is_some() || vp.has_retained_images()
                };
                if needs_suspend {
                    self.video_viewport.update(cx, |vp, cx| {
                        vp.suspend_stream(Some(window), cx);
                    });
                }
            }
            self.sync_local_preview_backend_flag();
            self.report_main_viewport_state(cx);
            return;
        }

        if let Some(key) = self.active_video_stream.clone() {
            if self.popped_out_stream_key.as_ref() == Some(&key) {
                let needs_clear = {
                    let vp = self.video_viewport.read(cx);
                    vp.active_stream_key().is_some() || vp.has_retained_images()
                };
                if needs_clear {
                    self.video_viewport.update(cx, |vp, cx| {
                        vp.clear_stream(Some(window), cx);
                    });
                }
                self.sync_local_preview_backend_flag();
                self.report_main_viewport_state(cx);
                return;
            }
            if is_local_preview_stream_key(&key) && !self.local_preview.watching {
                self.sync_local_preview_backend_flag();
                self.report_main_viewport_state(cx);
                return;
            }
            let already_attached = self.video_viewport.read(cx).active_stream_key() == Some(&key);
            if !already_attached {
                let rx_opt = cx
                    .try_global::<ForegroundCoordinator>()
                    .and_then(|c| c.attached_video_streams.get(&key).cloned());
                if let Some(rx) = rx_opt {
                    self.video_viewport.update(cx, |vp, cx| {
                        vp.attach_stream(key, rx, Some(window), cx);
                    });
                }
            }
        }
        self.sync_local_preview_backend_flag();
        self.report_main_viewport_state(cx);
    }

    pub fn handle_stream_zoom_scroll(
        &mut self,
        ev: &gpui::ScrollEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.remote_stream_context_menu.is_some()
            || self.local_preview.context_menu_pos.is_some()
        {
            return false;
        }
        let vp_size = window.viewport_size();
        let fallback = crate::views::video_viewport::RectF {
            x: 0.0,
            y: 0.0,
            w: f32::from(vp_size.width),
            h: f32::from(vp_size.height),
        };
        let changed = self.video_viewport.update(cx, |vp, cx| {
            vp.handle_scroll_wheel_with_fallback(ev, Some(fallback), cx)
        });
        if changed {
            cx.notify();
        }
        changed
    }

    #[inline]
    pub fn is_stream_zoom_dragging(&self, cx: &App) -> bool {
        self.video_viewport.read(cx).is_zoom_dragging()
    }

    pub fn start_stream_zoom_drag(
        &mut self,
        pointer_x: f32,
        pointer_y: f32,
        cx: &mut Context<Self>,
    ) {
        let started = self
            .video_viewport
            .update(cx, |vp, cx| vp.start_zoom_drag(pointer_x, pointer_y, cx));
        if started {
            cx.notify();
        }
    }

    pub fn update_stream_zoom_drag(
        &mut self,
        pointer_x: f32,
        pointer_y: f32,
        cx: &mut Context<Self>,
    ) {
        self.video_viewport.update(cx, |vp, cx| {
            vp.update_zoom_drag(pointer_x, pointer_y, cx);
        });
    }

    pub fn finish_stream_zoom_drag(&mut self, cx: &mut Context<Self>) {
        if self.video_viewport.read(cx).is_zoom_dragging() {
            let finished = self
                .video_viewport
                .update(cx, |vp, cx| vp.finish_zoom_drag(cx));
            if finished {
                cx.notify();
            }
        }
    }

    /// Resets the active Call Stage stream zoom to `100%` and pan to `(0, 0)`.
    /// Exposed directly for mouse controls, HUD `[RESET]`, and M3 keybindings.
    pub fn reset_zoom(&mut self, cx: &mut Context<Self>) -> bool {
        let changed = self.video_viewport.update(cx, |vp, cx| vp.reset_zoom(cx));
        if changed {
            cx.notify();
        }
        changed
    }

    pub fn set_call_stage_expanded(
        &mut self,
        expanded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.call_stage_override = if expanded {
            CallStageOverride::Expanded
        } else {
            CallStageOverride::Collapsed
        };
        if !expanded && self.stage_fullscreen {
            self.set_stage_fullscreen(false, window, cx);
            return;
        }
        self.sync_video_viewport_visibility(window, cx);
        cx.notify();
    }

    pub fn focus_active_call_stage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(call_room_id) = self.rtc_state.active_room_id.clone() {
            if self.state.active_room_id != call_room_id {
                self.dispatch(CoreCommand::SelectRoom(call_room_id));
            }
        }
        self.call_stage_override = CallStageOverride::Expanded;
        self.sync_video_viewport_visibility(window, cx);
        cx.notify();
    }

    pub fn apply_rtc_state_snapshot(
        &mut self,
        next_rtc: Arc<UiRtcState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_active = self.rtc_state.connection.is_active();
        let is_active = next_rtc.connection.is_active();
        let was_sharing = self.rtc_state.active_screenshare.is_some();
        let is_sharing = next_rtc.active_screenshare.is_some();

        self.encoder_rack_form
            .coerce_for_hardware(&next_rtc.hardware);
        if self.rtc_state.quick_share.wayland_quick_share_restore_token
            != next_rtc.quick_share.wayland_quick_share_restore_token
        {
            self.quick_share_form.sync_wayland_token(
                next_rtc
                    .quick_share
                    .wayland_quick_share_restore_token
                    .clone(),
            );
        }
        if !self.encoder_rack_open
            && self.rtc_state.screenshare_audio_filter != next_rtc.screenshare_audio_filter
        {
            self.encoder_rack_form
                .audio_filter_picker
                .sync_from_filter(&next_rtc.screenshare_audio_filter);
            self.encoder_rack_form.draft.audio_filter =
                self.encoder_rack_form.audio_filter_picker.filter.clone();
        }

        if should_auto_close_encoder_rack_on_screenshare_start(
            was_sharing,
            is_sharing,
            self.encoder_rack_open,
        ) {
            self.encoder_rack_open = false;
        }

        if !is_sharing {
            self.screenshare_audio_popover_open = false;
            self.encoder_rack_form.active_dual_slot_picker = None;
            crate::views::encoder_rack::reset_dual_share_runtime_statuses(
                &mut self.encoder_rack_form.draft,
            );
            if was_sharing {
                tracing::info!("UI screenshare state reset after Stop Share");
            }
            let local_key = local_preview_stream_key();
            let active_stream_is_local = self
                .active_video_stream
                .as_ref()
                .is_some_and(is_local_preview_stream_key);
            let (viewport_stream_is_local, viewport_has_retained_images) = {
                let vp = self.video_viewport.read(cx);
                (
                    vp.active_stream_key()
                        .is_some_and(is_local_preview_stream_key),
                    vp.has_retained_images(),
                )
            };
            let has_available_local_stream = self.available_video_streams.contains(&local_key);

            if should_clear_local_preview_on_rtc_state(
                is_sharing,
                active_stream_is_local,
                viewport_stream_is_local,
                has_available_local_stream,
                self.local_preview.attached,
            ) {
                self.local_preview.on_detached();
                self.available_video_streams.retain(|k| k != &local_key);
                if active_stream_is_local {
                    self.active_video_stream = None;
                }
            } else if was_sharing {
                self.local_preview.close_context_menu();
            }

            if active_stream_is_local
                || viewport_stream_is_local
                || (self.active_video_stream.is_none() && viewport_has_retained_images)
            {
                self.video_viewport.update(cx, |vp, cx| {
                    vp.clear_stream(Some(window), cx);
                });
            }
        }

        if !is_active {
            if let Some((room_id, started)) = self.call_connected_at.take() {
                let caller_mxid = self
                    .call_starter_mxid
                    .take()
                    .or_else(|| self.state.auth.user_id().map(str::to_owned))
                    .unwrap_or_default();
                let force_disconnected = next_rtc.call_notice.is_some();
                if should_dispatch_call_summary(&self.state, &room_id, force_disconnected) {
                    self.dispatch(CoreCommand::SendCallSummary {
                        room_id,
                        duration_secs: started.elapsed().as_secs(),
                        caller_mxid,
                    });
                }
            } else {
                self.call_starter_mxid = None;
            }
            self.call_stage_override = CallStageOverride::Auto;
            self.outgoing_ringing_room_id = None;
            if self.stage_fullscreen {
                self.set_stage_fullscreen(false, window, cx);
            }
            if self.popped_out_stream_key.take().is_some() {
                let _ = close_popout_window_internally(cx);
            }
            self.voice_details_popover = None;
            self.participant_mixer_popover = None;
            self.local_preview.on_detached();
            let has_stale_media = was_active
                || self.active_video_stream.is_some()
                || !self.available_video_streams.is_empty()
                || !self.soundboard_panel.active_pads.is_empty()
                || self.telemetry_hud_expanded
                || {
                    let vp = self.video_viewport.read(cx);
                    vp.has_retained_images() || vp.active_stream_key().is_some()
                };
            if has_stale_media {
                self.telemetry_hud_expanded = false;
                self.soundboard_panel.active_pads.clear();
                self.available_video_streams.clear();
                self.active_video_stream = None;
                self.video_viewport.update(cx, |vp, cx| {
                    vp.clear_stream(Some(window), cx);
                });
            }
        }
        if !should_show_dual_gpu_modal(&next_rtc.hardware, &next_rtc.graphics_prefs)
            && self.active_modal == Some(ActiveModal::DualGpuSetup)
        {
            self.active_modal = None;
        }
        self.screenshare_audio_warning
            .sync_with_rtc_state(&next_rtc);
        if !self.encoder_rack_open
            && is_sharing
            && self.rtc_state.local_screenshare_audio_active
                != next_rtc.local_screenshare_audio_active
        {
            self.encoder_rack_form.draft.include_system_audio =
                next_rtc.local_screenshare_audio_active;
        }
        if is_active && !next_rtc.participants.is_empty() {
            self.outgoing_ringing_room_id = None;
            if self.call_connected_at.is_none() {
                if let Some(ref rid) = next_rtc.active_room_id {
                    self.call_connected_at = Some((rid.clone(), Instant::now()));
                }
            }
        }
        let was_drawer_collapsed = self.is_layout_b_chat_drawer_collapsed();
        self.rtc_state = next_rtc;
        self.telemetry_slot.clear();
        if !is_active {
            self.connection_health_pill.reset();
        }
        let now_drawer_collapsed = self.is_layout_b_chat_drawer_collapsed();
        if !was_drawer_collapsed && now_drawer_collapsed {
            self.cancel_auto_mark_room_read();
        } else if (was_drawer_collapsed && !now_drawer_collapsed) || (was_active && !is_active) {
            self.schedule_auto_mark_room_read(cx);
        }
        reconcile_participant_mixer_popover_with_state(
            &mut self.participant_mixer_popover,
            &self.state,
            &self.rtc_state,
            self.state.auth.user_id(),
            ratrix_core::state::current_unix_ms(),
        );
        self.sync_ringtone_state(cx);
        if is_active {
            self.sync_video_viewport_visibility(window, cx);
        } else {
            self.sync_local_preview_backend_flag();
        }
        cx.notify();
    }

    pub fn pick_soundboard_audio_file(&mut self, cx: &mut Context<Self>) {
        let paths_rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select WAV, OGG/Opus, FLAC, or MP3 sound clip (<= 2 MiB)".into()),
        });
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths_rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let res = bg
                .spawn(async move {
                    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                    if bytes.len() > MAX_SOUNDBOARD_UPLOAD_BYTES {
                        return Err(format!(
                            "Audio file exceeds 2 MiB limit ({} bytes).",
                            bytes.len()
                        ));
                    }
                    let mime_type = sniff_audio_mime(&bytes)
                        .ok_or_else(|| {
                            "Unsupported audio file (expected WAV, OGG/Opus, FLAC, or MP3)."
                                .to_owned()
                        })?
                        .to_owned();
                    validate_soundboard_audio_mime(&mime_type)?;
                    let filename = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("clip.wav")
                        .to_owned();
                    let stem = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .map(sanitize_stem_to_shortcode)
                        .unwrap_or_default();
                    Ok::<_, String>((
                        StagedSoundboardAudio {
                            filename,
                            mime_type,
                            bytes: Arc::from(bytes),
                        },
                        stem,
                    ))
                })
                .await;

            let _ = this.update(cx, |shell, cx| {
                match res {
                    Ok((staged, stem)) => {
                        shell.soundboard_panel.upload.staged_file = Some(staged);
                        shell.soundboard_panel.upload.upload_error = None;
                        if shell
                            .soundboard_panel
                            .shortcode_input
                            .read(cx)
                            .text()
                            .trim()
                            .is_empty()
                            && !stem.is_empty()
                        {
                            shell
                                .soundboard_panel
                                .shortcode_input
                                .update(cx, |inp, cx| inp.set_text(stem, cx));
                        }
                    }
                    Err(err) => {
                        shell.soundboard_panel.upload.upload_error = Some(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn submit_soundboard_upload(&mut self, room_id: &str, cx: &mut Context<Self>) {
        let shortcode_raw = self
            .soundboard_panel
            .shortcode_input
            .read(cx)
            .text()
            .to_owned();
        if let Ok(cmd) = self
            .soundboard_panel
            .upload
            .validate_and_begin_submit(room_id, &shortcode_raw)
        {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn handle_soundboard_playback_started(
        &mut self,
        shortcode: String,
        sender_user_id: String,
        duration_ms: u64,
        cx: &mut Context<Self>,
    ) {
        self.soundboard_panel.next_flash_generation =
            self.soundboard_panel.next_flash_generation.wrapping_add(1);
        let generation = self.soundboard_panel.next_flash_generation;
        self.soundboard_panel.active_pads.insert(
            shortcode.clone(),
            ActivePadFlash {
                generation,
                sender_user_id,
            },
        );
        cx.notify();

        let timer_ms = duration_ms.clamp(250, 15_000);
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            bg.timer(Duration::from_millis(timer_ms)).await;
            let _ = this.update(cx, |shell, cx| {
                let matches_gen = shell
                    .soundboard_panel
                    .active_pads
                    .get(&shortcode)
                    .is_some_and(|flash| flash.generation == generation);
                if matches_gen {
                    shell.soundboard_panel.active_pads.remove(&shortcode);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn handle_soundboard_error(&mut self, message: String, cx: &mut Context<Self>) {
        // Guard #3: record inline error without clearing `upload_open`, `staged_file`, or `shortcode_input`.
        self.soundboard_panel.upload.record_backend_error(message);
        cx.notify();
    }

    pub fn apply_rtc_telemetry(
        &mut self,
        telemetry: crate::rtc_bridge::UiCallTelemetry,
        cx: &mut Context<Self>,
    ) {
        let pill_changed = self.rtc_state.connection.is_active()
            && self.connection_health_pill.update(
                telemetry.rtt_ms,
                telemetry.packet_loss_pct,
                telemetry.freeze_count_delta,
                telemetry.bandwidth_limited,
            );
        let surface = TelemetrySurface::resolve(
            self.rtc_state.connection.is_active()
                || self.call_stage_override == CallStageOverride::Expanded
                || self.stage_fullscreen,
            self.telemetry_hud_expanded || self.voice_details_popover.is_some(),
        );
        if self
            .telemetry_slot
            .offer(&mut self.rtc_state, telemetry, surface)
            || pill_changed
        {
            cx.notify();
        }
    }

    pub fn apply_mic_meter(&mut self, meter: UiMicMeter, cx: &mut Context<Self>) {
        let prev = std::mem::replace(&mut self.mic_meter, meter);
        self.sync_mic_meter_streaming();
        let audio_tab_open = self.active_modal == Some(ActiveModal::Settings)
            && self.settings_tab == SettingsTab::Audio;
        if mic_meter_needs_repaint(
            &prev,
            &meter,
            self.rtc_state.connection.is_active(),
            audio_tab_open,
            self.window_lifecycle.main_window_hidden,
        ) {
            cx.notify();
        }
    }

    pub fn attach_remote_video_stream(
        &mut self,
        key: (String, String),
        frames: UiVideoFrameReceiver,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.available_video_streams.contains(&key) {
            self.available_video_streams.push(key.clone());
        }
        let call_stage_visible = self.is_call_stage_currently_visible();
        let active_room_matches_call =
            self.rtc_state.active_room_id.as_deref() == Some(self.state.active_room_id.as_str());
        let action = decide_remote_video_attach(
            &key,
            self.active_video_stream.as_ref(),
            &self.available_video_streams,
            self.popped_out_stream_key.as_ref(),
            self.window_lifecycle.main_window_hidden,
            call_stage_visible,
        );
        match action {
            RemoteVideoAttachAction::AttachNow => {
                self.active_video_stream = Some(key.clone());
                self.video_viewport.update(cx, |vp, cx| {
                    vp.attach_stream(key.clone(), frames, Some(window), cx);
                });
                self.sync_local_preview_backend_flag();
                self.report_main_viewport_state(cx);
            }
            RemoteVideoAttachAction::DeferPoppedOut
            | RemoteVideoAttachAction::DeferWindowHidden
            | RemoteVideoAttachAction::DeferStageHidden => {
                self.active_video_stream = Some(key.clone());
                self.sync_video_viewport_visibility(window, cx);
            }
            RemoteVideoAttachAction::KeepExistingActiveStream => {}
        }
        tracing::info!(
            participant_id = %key.0,
            track_id = %key.1,
            active_video_stream = ?self.active_video_stream,
            attached = action.attached(),
            reason = action.reason(),
            main_window_hidden = self.window_lifecycle.main_window_hidden,
            call_stage_visible,
            call_stage_override = ?self.call_stage_override,
            layout = ?self.state.layout,
            active_room_matches_call,
            "UI remote video track attach decision"
        );
        cx.notify();
    }

    pub fn attach_local_screenshare_preview(
        &mut self,
        frames: UiVideoFrameReceiver,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = local_preview_stream_key();
        self.local_preview.on_attached();
        if !self.available_video_streams.contains(&key) {
            self.available_video_streams.push(key.clone());
        }
        if self.active_video_stream.is_none() || self.active_video_stream.as_ref() == Some(&key) {
            self.active_video_stream = Some(key.clone());
            if self.popped_out_stream_key.as_ref() != Some(&key)
                && self.is_call_stage_currently_visible()
            {
                self.video_viewport.update(cx, |vp, cx| {
                    vp.attach_stream(key, frames, Some(window), cx);
                });
            } else {
                self.sync_video_viewport_visibility(window, cx);
            }
        }
        self.sync_local_preview_backend_flag();
        cx.notify();
    }

    pub fn detach_local_screenshare_preview(
        &mut self,
        fallback: Option<((String, String), UiVideoFrameReceiver)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let local_key = local_preview_stream_key();
        self.local_preview.on_detached();
        self.available_video_streams.retain(|k| k != &local_key);
        if self.active_video_stream.as_ref() == Some(&local_key) {
            if let Some((fb_key, fb_rx)) = fallback {
                self.active_video_stream = Some(fb_key.clone());
                self.attach_or_clear_viewport_for_visibility(fb_key, fb_rx, window, cx);
            } else {
                self.active_video_stream = None;
                self.video_viewport.update(cx, |vp, cx| {
                    vp.clear_stream(Some(window), cx);
                });
            }
        }
        self.sync_local_preview_backend_flag();
        cx.notify();
    }

    pub fn detach_remote_video_stream(
        &mut self,
        key: &(String, String),
        fallback: Option<((String, String), UiVideoFrameReceiver)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.available_video_streams.retain(|k| k != key);
        let prev_active = self.active_video_stream.clone();
        let (attached, reason) = if self.active_video_stream.as_ref() == Some(key) {
            if self
                .remote_stream_context_menu
                .as_ref()
                .is_some_and(|m| m.participant_id == key.0)
            {
                self.remote_stream_context_menu = None;
                self.sync_fullscreen_chrome_timer(cx);
            }
            let usable_fallback = fallback.filter(|(fb_key, _)| {
                !is_local_preview_stream_key(fb_key) || self.local_preview.watching
            });
            if let Some((fb_key, fb_rx)) = usable_fallback {
                self.active_video_stream = Some(fb_key.clone());
                self.attach_or_clear_viewport_for_visibility(fb_key, fb_rx, window, cx);
                (
                    self.video_viewport.read(cx).active_stream_key().is_some(),
                    "detached_fallback",
                )
            } else {
                self.active_video_stream = None;
                self.video_viewport.update(cx, |vp, cx| {
                    vp.clear_stream(Some(window), cx);
                });
                (false, "detached_active")
            }
        } else {
            (
                self.video_viewport.read(cx).active_stream_key().is_some(),
                "detached_inactive",
            )
        };
        tracing::info!(
            participant_id = %key.0,
            track_id = %key.1,
            prev_active_video_stream = ?prev_active,
            active_video_stream = ?self.active_video_stream,
            attached,
            reason,
            "UI remote video track detach decision"
        );
        self.sync_local_preview_backend_flag();
        self.report_main_viewport_state(cx);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ratrix_core::{
        AppState, BackendEvent, RoomItem, RoomKind, RoomMemberItem, RoomMemberMembership,
        RoomMemberRole, RoomMembersSnapshot, SessionMeta, SpaceItem, SYNTHETIC_DM_SPACE_ID,
    };

    use super::should_dispatch_call_summary;

    fn seeded_state() -> AppState {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://hs".to_owned(),
            user_id: "@alice:hs".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: false,
        }));
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![SpaceItem {
                id: "!space:hs".to_owned(),
                code: "TM".to_owned(),
                name: "Team".to_owned(),
                child_room_ids: vec!["!voice:hs".to_owned(), "!general:hs".to_owned()],
                is_synthetic_dm_bucket: false,
            }],
            rooms: vec![
                RoomItem {
                    id: "!dm:hs".to_owned(),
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
                },
                RoomItem {
                    id: "!voice:hs".to_owned(),
                    space_id: "!space:hs".to_owned(),
                    name: "Voice".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Voice,
                    is_direct: false,
                    dm_peer_mxid: None,
                    is_encrypted: false,
                    is_invited: false,
                    unread_count: 0,
                    active_participants: 0,
                    last_activity_ts: None,
                },
                RoomItem {
                    id: "!general:hs".to_owned(),
                    space_id: "!space:hs".to_owned(),
                    name: "general".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    is_direct: false,
                    dm_peer_mxid: None,
                    is_encrypted: false,
                    is_invited: false,
                    unread_count: 0,
                    active_participants: 0,
                    last_activity_ts: None,
                },
            ],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        state
    }

    #[test]
    fn send_call_summary_only_fires_for_joined_dm_normal_disconnect() {
        let mut state = seeded_state();

        // 1. Normal disconnect in a joined 1:1 DM -> allowed.
        assert!(should_dispatch_call_summary(&state, "!dm:hs", false));

        // 2. Non-DM Space voice channel and group text room -> skipped (S7).
        assert!(!should_dispatch_call_summary(&state, "!voice:hs", false));
        assert!(!should_dispatch_call_summary(&state, "!general:hs", false));

        // 3. Force-disconnected (kick/ban/call-redaction) -> skipped even in DM (S7).
        assert!(!should_dispatch_call_summary(&state, "!dm:hs", true));

        // 4. Local user lacks send permission (`local_power_level < events_default`) -> skipped.
        state.reduce_backend_event(BackendEvent::RoomMembersUpdated {
            room_id: "!dm:hs".to_owned(),
            snapshot: RoomMembersSnapshot {
                members: vec![RoomMemberItem {
                    user_id: "@alice:hs".to_owned(),
                    display_name: "Alice".to_owned(),
                    avatar_url: None,
                    membership: RoomMemberMembership::Joined,
                    power_level: -1,
                    role: RoomMemberRole::Member,
                }],
                local_power_level: -1,
                events_default: 0,
                ..Default::default()
            },
        });
        assert!(!should_dispatch_call_summary(&state, "!dm:hs", false));

        // 5. Restored send permission -> allowed again; revoking membership -> skipped.
        state.reduce_backend_event(BackendEvent::RoomMembersUpdated {
            room_id: "!dm:hs".to_owned(),
            snapshot: RoomMembersSnapshot {
                members: vec![RoomMemberItem {
                    user_id: "@alice:hs".to_owned(),
                    display_name: "Alice".to_owned(),
                    avatar_url: None,
                    membership: RoomMemberMembership::Joined,
                    power_level: 0,
                    role: RoomMemberRole::Member,
                }],
                local_power_level: 0,
                events_default: 0,
                ..Default::default()
            },
        });
        assert!(should_dispatch_call_summary(&state, "!dm:hs", false));

        state.reduce_backend_event(BackendEvent::LocalRoomMembershipRevoked {
            room_id: "!dm:hs".to_owned(),
            banned: false,
            reason: None,
        });
        assert!(!should_dispatch_call_summary(&state, "!dm:hs", false));
    }
}
