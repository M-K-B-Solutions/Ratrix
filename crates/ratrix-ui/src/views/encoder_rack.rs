//! Screenshare Encoder Rack & Per-Participant Independent Audio Mixer Drawer (`SPEC.md` §4.4).

use gpui::{
    div, prelude::*, px, AnyElement, App, Context, Entity, FontWeight, MouseButton, SharedString,
};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    components::text_input::MonoTextInput,
    rtc_bridge::{
        parse_bitrate_input_bps, recommended_bitrate_bps, RtcViewCommand, UiAudioAppEntry,
        UiAudioStreamKind, UiCaptureTarget, UiDualShareFocusMode, UiDualShareLayout,
        UiDualShareSlot, UiDualShareSlotStatus, UiEncoderBackend, UiFrameRatePreset,
        UiHardwareCapabilities, UiPipCorner, UiPipScale, UiResolutionPreset,
        UiResolvedScreensharePlan, UiScreenshareAudioFilter, UiScreenshareAudioFilterMode,
        UiScreenshareConfig, UiVideoCodec,
    },
    shell::RatrixShell,
    style::{
        modal_scrim_bg, mono_cta_button, mono_ghost_button, mono_hairline_h, mono_rgb,
        mono_screenshare_audio_badge, mono_section_overline, mono_toggle_button,
    },
    views::{
        call_stage::should_show_remote_screenshare_audio_badge,
        participant_mixer::{
            build_reset_volumes_command, remote_participants_for_mixer,
            render_participant_stream_control_row, should_show_screenshare_audio_row,
        },
        soundboard_panel::render_soundboard_panel,
    },
};

/// Empty-state text shown when no active audio-producing apps are currently detected.
pub const AUDIO_APPS_EMPTY_STATE_TEXT: &str =
    "No active audio apps detected — apps will attach automatically when they play audio";

/// Clear pre-share status copy shown on Wayland where the compositor ScreenCast picker opens on Share.
pub const WAYLAND_DUAL_SHARE_STATUS_TEXT: &str =
    "System picker opens when you click Share — check 2 windows or screens in the dialog";

/// Platform-aware Dual-App source selection mode derived from discovered capture targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DualShareSourceSelectionMode {
    /// Wayland portal-only environment (compositor picker opens on Share with `multiple: true`).
    WaylandPortal,
    /// X11 / Windows environment with directly selectable monitors and windows.
    DirectTargets,
}

/// Returns directly selectable non-portal capture targets (monitors/windows on X11 / Windows).
pub fn direct_capture_targets(targets: &[UiCaptureTarget]) -> Vec<&UiCaptureTarget> {
    targets.iter().filter(|t| t.kind_tag != "PORTAL").collect()
}

/// Determines whether Dual-App pre-share UI should show the Wayland portal notice or X11/Windows
/// side-by-side Slot A / Slot B target selectors.
pub fn dual_share_source_selection_mode(
    targets: &[UiCaptureTarget],
) -> DualShareSourceSelectionMode {
    if direct_capture_targets(targets).is_empty() {
        DualShareSourceSelectionMode::WaylandPortal
    } else {
        DualShareSourceSelectionMode::DirectTargets
    }
}

/// Primary action button state and status hint for the Encoder Rack footer bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderRackPrimaryAction {
    pub label: &'static str,
    pub enabled: bool,
    pub status_hint: &'static str,
}

/// Pure readiness evaluation for the Encoder Rack primary CTA button across Single Source,
/// Wayland Dual-App, and X11/Windows Dual-App modes.
pub fn evaluate_encoder_rack_primary_action(
    is_connected: bool,
    is_sharing: bool,
    draft: &UiScreenshareConfig,
    targets: &[UiCaptureTarget],
) -> EncoderRackPrimaryAction {
    let label = if is_sharing {
        "Apply Changes"
    } else if draft.dual_share.enabled {
        "[SHARE 2 APPS]"
    } else {
        "Start Share"
    };

    if !is_connected {
        return EncoderRackPrimaryAction {
            label,
            enabled: false,
            status_hint: "Join a voice call to start screenshare",
        };
    }

    if draft.dual_share.enabled {
        match dual_share_source_selection_mode(targets) {
            DualShareSourceSelectionMode::WaylandPortal => {
                return EncoderRackPrimaryAction {
                    label,
                    enabled: true,
                    status_hint: if is_sharing {
                        "Res, FPS, layout & audio apply live"
                    } else {
                        "System picker opens on click — check 2 windows or screens"
                    },
                };
            }
            DualShareSourceSelectionMode::DirectTargets => {
                let slot_a = draft
                    .dual_share
                    .slot_a_target_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let slot_b = draft
                    .dual_share
                    .slot_b_target_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                return match (slot_a, slot_b) {
                    (None, _) | (_, None) => EncoderRackPrimaryAction {
                        label,
                        enabled: false,
                        status_hint: "Select both Slot A and Slot B targets to share 2 apps",
                    },
                    (Some(a), Some(b)) if a == b => EncoderRackPrimaryAction {
                        label,
                        enabled: false,
                        status_hint: "Slot A and Slot B must be two different targets",
                    },
                    (Some(_), Some(_)) => EncoderRackPrimaryAction {
                        label,
                        enabled: true,
                        status_hint: if is_sharing {
                            "Res, FPS, layout & audio apply live"
                        } else {
                            "Ready to share 2 apps with live layout switching"
                        },
                    },
                };
            }
        }
    }

    EncoderRackPrimaryAction {
        label,
        enabled: true,
        status_hint: if is_sharing {
            "Res, FPS & audio apply live; other changes restart"
        } else {
            "Ready to publish E2EE screenshare + isolated audio"
        },
    }
}

/// Pure state manager for the per-app screenshare audio selector (Encoder Rack & CallStage popover).
///
/// Remembers separate exclude/include lists when flipping `ExcludeApps <-> IncludeApps` so
/// switching modes never discards the user's other list.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AudioFilterPickerState {
    pub filter: UiScreenshareAudioFilter,
    pub remembered_exclude_ids: Vec<String>,
    pub remembered_include_ids: Vec<String>,
}

impl AudioFilterPickerState {
    pub fn from_filter(filter: &UiScreenshareAudioFilter) -> Self {
        let mut s = Self::default();
        s.sync_from_filter(filter);
        s
    }

    pub fn sync_from_filter(&mut self, filter: &UiScreenshareAudioFilter) {
        let clean = filter.sanitized();
        match clean.mode {
            UiScreenshareAudioFilterMode::ExcludeApps => {
                self.remembered_exclude_ids = clean.app_ids.clone();
            }
            UiScreenshareAudioFilterMode::IncludeApps => {
                self.remembered_include_ids = clean.app_ids.clone();
            }
        }
        self.filter = clean;
    }

    /// Switches between `ExcludeApps` and `IncludeApps`, preserving the previous mode's app list
    /// and restoring any remembered list for `next_mode`.
    pub fn set_mode(
        &mut self,
        next_mode: UiScreenshareAudioFilterMode,
    ) -> UiScreenshareAudioFilter {
        let current = self.filter.sanitized();
        match current.mode {
            UiScreenshareAudioFilterMode::ExcludeApps => {
                self.remembered_exclude_ids = current.app_ids;
            }
            UiScreenshareAudioFilterMode::IncludeApps => {
                self.remembered_include_ids = current.app_ids;
            }
        }
        let restored = match next_mode {
            UiScreenshareAudioFilterMode::ExcludeApps => self.remembered_exclude_ids.clone(),
            UiScreenshareAudioFilterMode::IncludeApps => self.remembered_include_ids.clone(),
        };
        self.filter = UiScreenshareAudioFilter {
            mode: next_mode,
            app_ids: restored,
        }
        .sanitized();
        self.filter.clone()
    }

    /// Toggles `app_id` in the active mode and returns the sanitized resulting filter.
    pub fn toggle_app(&mut self, app_id: &str) -> UiScreenshareAudioFilter {
        self.filter.toggle_app(app_id);
        let clean = self.filter.sanitized();
        match clean.mode {
            UiScreenshareAudioFilterMode::ExcludeApps => {
                self.remembered_exclude_ids = clean.app_ids.clone();
            }
            UiScreenshareAudioFilterMode::IncludeApps => {
                self.remembered_include_ids = clean.app_ids.clone();
            }
        }
        self.filter = clean.clone();
        clean
    }
}

/// Controls whether edits in [`render_audio_app_filter_selector`] stage into the Encoder Rack
/// draft (applied only when `[Apply Changes]` is clicked) or dispatch live immediately
/// (`CallStage` `[APPS: ...]` popover).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFilterEditTarget {
    /// Stage into `EncoderRackFormState` draft only — zero live RTC dispatch until `[Apply Changes]`.
    DraftOnly,
    /// Dispatch live `UpdateScreenshareAudioFilter` immediately (`CallStage` quick popover).
    LiveImmediate,
}

/// Stages a per-app audio filter mode switch (`ExcludeApps` / `IncludeApps`) into the Encoder Rack
/// draft without dispatching any live RTC command.
pub fn stage_draft_audio_filter_mode(
    draft: &mut UiScreenshareConfig,
    picker: &mut AudioFilterPickerState,
    mode: UiScreenshareAudioFilterMode,
) -> UiScreenshareAudioFilter {
    let next = picker.set_mode(mode);
    draft.audio_filter = next.clone();
    next
}

/// Stages toggling an application checkbox in the Encoder Rack audio filter draft without
/// dispatching any live RTC command.
pub fn stage_draft_audio_filter_app(
    draft: &mut UiScreenshareConfig,
    picker: &mut AudioFilterPickerState,
    app_id: &str,
) -> UiScreenshareAudioFilter {
    let next = picker.toggle_app(app_id);
    draft.audio_filter = next.clone();
    next
}

/// Computes the exact ordered [`RtcViewCommand`]s to dispatch when clicking `[Apply Changes]`
/// while a screenshare is live.
///
/// - When only `include_system_audio`, `audio_filter`, `resolution`, `fps`, or Dual-App layout
///   changed: dispatches live non-restarting updates (filter -> video params -> audio on/off)
///   with ZERO capture or video-track restart.
/// - When codec, resolved encoder backend, bitrate, capture/audio source, or Dual-App mode/targets
///   changed: dispatches a single `UpdateScreenshare` restart applying all staged changes together.
pub fn plan_live_screenshare_apply_commands(
    active: &UiResolvedScreensharePlan,
    local_audio_active: bool,
    current_audio_filter: &UiScreenshareAudioFilter,
    hardware: &UiHardwareCapabilities,
    next: &UiScreenshareConfig,
) -> Vec<RtcViewCommand> {
    let cur = &active.config;
    let same_codec = cur.codec == next.codec;
    let next_resolved_backend = hardware
        .resolve_active_encoder(next.preferred_backend, next.codec)
        .map(|e| e.backend)
        .or(next.preferred_backend);
    let same_backend = match next_resolved_backend {
        Some(backend) => backend == active.selected_encoder_backend,
        None => cur.preferred_backend == next.preferred_backend,
    };
    let same_bitrate = cur.max_bitrate_bps == next.max_bitrate_bps;
    let same_capture_source = cur.selected_capture_target_id == next.selected_capture_target_id;
    let same_audio_source = cur.selected_audio_target_id == next.selected_audio_target_id;
    let same_simulcast = cur.simulcast == next.simulcast;
    let same_preserve_resolution = cur.preserve_resolution == next.preserve_resolution;
    let same_dual_mode = cur.dual_share.enabled == next.dual_share.enabled;
    let same_dual_targets = !cur.dual_share.enabled
        || (cur.dual_share.slot_a_target_id == next.dual_share.slot_a_target_id
            && cur.dual_share.slot_b_target_id == next.dual_share.slot_b_target_id);

    let requires_video_restart = !(same_codec
        && same_backend
        && same_bitrate
        && same_capture_source
        && same_audio_source
        && same_simulcast
        && same_preserve_resolution
        && same_dual_mode
        && same_dual_targets);

    if requires_video_restart {
        return vec![RtcViewCommand::UpdateScreenshare(next.clone())];
    }

    let mut cmds = Vec::new();
    let next_filter = next.audio_filter.sanitized();
    let cur_filter = current_audio_filter.sanitized();
    let active_filter = cur.audio_filter.sanitized();
    let filter_changed = next_filter != cur_filter || next_filter != active_filter;
    let video_params_changed = cur.resolution != next.resolution || cur.fps != next.fps;
    let dual_layout_changed = cur.dual_share.enabled
        && (cur.dual_share.layout != next.dual_share.layout
            || cur.dual_share.focus_mode != next.dual_share.focus_mode
            || cur.dual_share.swapped != next.dual_share.swapped);
    let audio_toggle_changed = next.include_system_audio != local_audio_active
        || next.include_system_audio != cur.include_system_audio;

    // 1. Update audio filter first so enabling system audio picks up the staged filter immediately.
    if filter_changed {
        cmds.push(RtcViewCommand::UpdateScreenshareAudioFilter(
            next_filter.clone(),
        ));
    }

    // 2. Apply live resolution/FPS/dual-layout without restarting video (keep include_system_audio
    //    aligned with the active plan so classify_screenshare_update stays on the live path).
    if video_params_changed || dual_layout_changed {
        let mut live_video_cfg = next.clone();
        live_video_cfg.include_system_audio = cur.include_system_audio;
        live_video_cfg.audio_filter = next_filter;
        cmds.push(RtcViewCommand::UpdateScreenshare(live_video_cfg));
    }

    // 3. Apply live system audio on/off toggle seamlessly without restarting video capture/publish.
    if audio_toggle_changed {
        cmds.push(RtcViewCommand::SetScreenshareAudioEnabled {
            enabled: next.include_system_audio,
        });
    }

    cmds
}

/// Builds the live non-restarting `UpdateScreenshareAudioFilter` command for an updated filter.
#[inline]
pub fn build_update_audio_filter_command(filter: &UiScreenshareAudioFilter) -> RtcViewCommand {
    RtcViewCommand::UpdateScreenshareAudioFilter(filter.sanitized())
}

/// Renders the sharp `0px` monochrome per-app screenshare audio selector (mode toggle, `[REFRESH]`,
/// and compact scrollable app checklist). Shared by the Encoder Rack (`DraftOnly`) and the
/// CallStage live popover (`LiveImmediate`).
pub fn render_audio_app_filter_selector(
    id_prefix: &'static str,
    filter: &UiScreenshareAudioFilter,
    audio_apps: &[UiAudioAppEntry],
    refresh_cmd: RtcViewCommand,
    edit_target: AudioFilterEditTarget,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let is_exclude = filter.mode == UiScreenshareAudioFilterMode::ExcludeApps;
    let is_include = filter.mode == UiScreenshareAudioFilterMode::IncludeApps;
    let mode_hint = if is_exclude {
        "All desktop audio except unchecked apps (Ratrix & EasyEffects always excluded)"
    } else {
        "Only checked apps — notifications & other apps silenced (Ratrix always excluded)"
    };

    // Build rows for all active apps, plus any saved offline app_ids so users can remove them.
    let mut rows: Vec<AnyElement> = Vec::with_capacity(audio_apps.len() + filter.app_ids.len());
    for (idx, app) in audio_apps.iter().enumerate() {
        let checked = filter.is_app_checked(&app.app_id);
        let app_id = app.app_id.clone();
        let stream_badge = (app.stream_count > 1).then(|| format!("{} STREAMS", app.stream_count));
        rows.push(
            div()
                .id(SharedString::from(format!("{id_prefix}-app-{idx}")))
                .cursor_pointer()
                .w_full()
                .px(px(spacing::SPACE_2))
                .py(px(spacing::SPACE_1))
                .bg(mono_rgb(if checked {
                    palette::BG_HOVER
                } else {
                    palette::BG_BASE
                }))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .on_click(cx.listener(move |this, _, _, cx| match edit_target {
                    AudioFilterEditTarget::DraftOnly => {
                        this.stage_encoder_rack_audio_app(app_id.clone(), cx);
                    }
                    AudioFilterEditTarget::LiveImmediate => {
                        this.toggle_screenshare_audio_app(app_id.clone(), cx);
                    }
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .min_w_0()
                        .child(
                            div()
                                .px(px(4.0))
                                .bg(mono_rgb(if checked {
                                    palette::PURE_WHITE
                                } else {
                                    palette::BG_VOID
                                }))
                                .border_1()
                                .border_color(mono_rgb(if checked {
                                    palette::PURE_WHITE
                                } else {
                                    palette::BORDER_STRONG
                                }))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(if checked {
                                    palette::INVERT_FG
                                } else {
                                    palette::TEXT_MUTED
                                }))
                                .child(if checked { "X" } else { " " }),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(if checked {
                                    FontWeight::BOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(mono_rgb(if checked {
                                    palette::PURE_WHITE
                                } else {
                                    palette::TEXT_SECONDARY
                                }))
                                .child(SharedString::from(app.display_name.clone())),
                        ),
                )
                .when_some(stream_badge, |row, badge| {
                    row.child(
                        div()
                            .px(px(4.0))
                            .bg(mono_rgb(palette::BG_VOID))
                            .border_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(SharedString::from(badge)),
                    )
                })
                .into_any_element(),
        );
    }

    // Show saved IDs that are not currently active so users can still inspect or clear them.
    for (idx, saved_id) in filter.app_ids.iter().enumerate() {
        let already_listed = audio_apps
            .iter()
            .any(|a| a.app_id.eq_ignore_ascii_case(saved_id));
        if already_listed {
            continue;
        }
        let checked = filter.is_app_checked(saved_id);
        let app_id = saved_id.clone();
        rows.push(
            div()
                .id(SharedString::from(format!("{id_prefix}-saved-{idx}")))
                .cursor_pointer()
                .w_full()
                .px(px(spacing::SPACE_2))
                .py(px(spacing::SPACE_1))
                .bg(mono_rgb(palette::BG_BASE))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .on_click(cx.listener(move |this, _, _, cx| match edit_target {
                    AudioFilterEditTarget::DraftOnly => {
                        this.stage_encoder_rack_audio_app(app_id.clone(), cx);
                    }
                    AudioFilterEditTarget::LiveImmediate => {
                        this.toggle_screenshare_audio_app(app_id.clone(), cx);
                    }
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .px(px(4.0))
                                .bg(mono_rgb(if checked {
                                    palette::PURE_WHITE
                                } else {
                                    palette::BG_VOID
                                }))
                                .border_1()
                                .border_color(mono_rgb(palette::BORDER_STRONG))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(if checked {
                                    palette::INVERT_FG
                                } else {
                                    palette::TEXT_MUTED
                                }))
                                .child(if checked { "X" } else { " " }),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(SharedString::from(saved_id.clone())),
                        ),
                )
                .child(
                    div()
                        .px(px(4.0))
                        .bg(mono_rgb(palette::BG_VOID))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child("WAITING"),
                )
                .into_any_element(),
        );
    }

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_2))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_1))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .child(
                            mono_toggle_button(
                                SharedString::from(format!("{id_prefix}-mode-exclude")),
                                UiScreenshareAudioFilterMode::ExcludeApps.label(),
                                is_exclude,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| match edit_target {
                                    AudioFilterEditTarget::DraftOnly => {
                                        this.stage_encoder_rack_audio_filter_mode(
                                            UiScreenshareAudioFilterMode::ExcludeApps,
                                            cx,
                                        );
                                    }
                                    AudioFilterEditTarget::LiveImmediate => {
                                        this.set_screenshare_audio_filter_mode(
                                            UiScreenshareAudioFilterMode::ExcludeApps,
                                            cx,
                                        );
                                    }
                                },
                            )),
                        )
                        .child(
                            mono_toggle_button(
                                SharedString::from(format!("{id_prefix}-mode-include")),
                                UiScreenshareAudioFilterMode::IncludeApps.label(),
                                is_include,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| match edit_target {
                                    AudioFilterEditTarget::DraftOnly => {
                                        this.stage_encoder_rack_audio_filter_mode(
                                            UiScreenshareAudioFilterMode::IncludeApps,
                                            cx,
                                        );
                                    }
                                    AudioFilterEditTarget::LiveImmediate => {
                                        this.set_screenshare_audio_filter_mode(
                                            UiScreenshareAudioFilterMode::IncludeApps,
                                            cx,
                                        );
                                    }
                                },
                            )),
                        ),
                )
                .child(
                    mono_ghost_button(
                        SharedString::from(format!("{id_prefix}-refresh")),
                        "[REFRESH]",
                    )
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.dispatch_rtc(refresh_cmd.clone());
                    })),
                ),
        )
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_2XS))
                .text_color(mono_rgb(palette::TEXT_MUTED))
                .child(mode_hint),
        )
        .child(
            div()
                .id(SharedString::from(format!("{id_prefix}-checklist")))
                .max_h(px(140.0))
                .overflow_y_scroll()
                .bg(mono_rgb(palette::BG_BASE))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                .when(rows.is_empty(), |box_el| {
                    box_el.child(
                        div()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_2))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(AUDIO_APPS_EMPTY_STATE_TEXT),
                    )
                })
                .children(rows),
        )
        .into_any_element()
}

const BITRATE_PRESETS_BPS: [(&str, u64); 6] = [
    ("2.5M", 2_500_000),
    ("4.5M", 4_500_000),
    ("6.5M", 6_500_000),
    ("10M", 10_000_000),
    ("15M", 15_000_000),
    ("25M", 25_000_000),
];

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum EncoderRackTab {
    #[default]
    Encoder,
    Mixer,
    Soundboard,
}

/// Pure trigger predicate for lazy capture & app-audio target discovery when interacting with
/// the Encoder Rack drawer (keeps Ratrix idle on startup and while only using the Audio Mixer).
#[inline]
pub const fn should_refresh_targets_on_encoder_rack_action(
    opening_drawer: bool,
    prev_tab: EncoderRackTab,
    next_tab: EncoderRackTab,
    targets_empty: bool,
) -> bool {
    matches!(next_tab, EncoderRackTab::Encoder)
        && (opening_drawer || !matches!(prev_tab, EncoderRackTab::Encoder) || targets_empty)
}

/// Label for the pre-share system audio toggle in the Encoder Rack.
#[inline]
pub const fn pre_share_system_audio_label(include_system_audio: bool) -> &'static str {
    if include_system_audio {
        "[SYSTEM AUDIO: ON]"
    } else {
        "[SYSTEM AUDIO: OFF]"
    }
}

/// Flips `draft.include_system_audio` and returns the new state.
#[inline]
pub fn toggle_draft_system_audio(draft: &mut UiScreenshareConfig) -> bool {
    draft.include_system_audio = !draft.include_system_audio;
    draft.include_system_audio
}

/// Toggles Single Source vs Dual App mode on a draft [`UiScreenshareConfig`].
pub fn set_draft_dual_share_mode(draft: &mut UiScreenshareConfig, enabled: bool) {
    draft.dual_share.enabled = enabled;
    if !enabled {
        draft.dual_share.focus_mode = UiDualShareFocusMode::Composite;
        draft.dual_share.swapped = false;
        draft.dual_share.slot_a_status = UiDualShareSlotStatus::Waiting;
        draft.dual_share.slot_b_status = UiDualShareSlotStatus::Waiting;
    }
}

/// Updates the Dual-App layout preset on a draft [`UiScreenshareConfig`] (exiting Solo override).
pub fn set_draft_dual_share_layout(draft: &mut UiScreenshareConfig, layout: UiDualShareLayout) {
    draft.dual_share.layout = layout;
    draft.dual_share.focus_mode = UiDualShareFocusMode::Composite;
}

/// Assigns a discovered target ID + label to Slot A or Slot B in the draft Dual-App config.
pub fn select_draft_dual_share_slot_target(
    draft: &mut UiScreenshareConfig,
    slot: UiDualShareSlot,
    target_id: Option<String>,
    label: Option<String>,
) {
    match slot {
        UiDualShareSlot::SlotA => {
            draft.dual_share.slot_a_target_id = target_id;
            draft.dual_share.slot_a_label = label;
        }
        UiDualShareSlot::SlotB => {
            draft.dual_share.slot_b_target_id = target_id;
            draft.dual_share.slot_b_label = label;
        }
    }
}

/// Resets transient live Dual-App statuses/overrides when a screenshare stops or call ends.
pub fn reset_dual_share_runtime_statuses(draft: &mut UiScreenshareConfig) {
    draft.dual_share.focus_mode = UiDualShareFocusMode::Composite;
    draft.dual_share.swapped = false;
    draft.dual_share.slot_a_status = UiDualShareSlotStatus::Waiting;
    draft.dual_share.slot_b_status = UiDualShareSlotStatus::Waiting;
}

/// Pure validation for a draft [`UiScreenshareConfig`] before dispatching `StartScreenshare` / `UpdateScreenshare`.
pub fn validate_screenshare_draft(
    draft: &UiScreenshareConfig,
    bitrate_raw: &str,
    hardware: &UiHardwareCapabilities,
) -> Result<UiScreenshareConfig, String> {
    validate_screenshare_draft_with_targets(draft, bitrate_raw, hardware, &[])
}

/// Validates a draft [`UiScreenshareConfig`] including X11/Windows Dual-App Slot A/B target checks.
pub fn validate_screenshare_draft_with_targets(
    draft: &UiScreenshareConfig,
    bitrate_raw: &str,
    hardware: &UiHardwareCapabilities,
    targets: &[UiCaptureTarget],
) -> Result<UiScreenshareConfig, String> {
    let bps = parse_bitrate_input_bps(bitrate_raw)?;
    if !hardware.is_codec_selectable(draft.codec) {
        return Err(format!(
            "{} is not supported by detected GPU / encoder runtime.",
            draft.codec.label()
        ));
    }
    if draft.dual_share.enabled
        && dual_share_source_selection_mode(targets) == DualShareSourceSelectionMode::DirectTargets
    {
        let slot_a = draft
            .dual_share
            .slot_a_target_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let slot_b = draft
            .dual_share
            .slot_b_target_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match (slot_a, slot_b) {
            (None, _) | (_, None) => {
                return Err("Select both Slot A and Slot B targets to share 2 apps.".to_owned());
            }
            (Some(a), Some(b)) if a == b => {
                return Err("Slot A and Slot B must be two different targets.".to_owned());
            }
            (Some(_), Some(_)) => {}
        }
    }
    let mut validated = draft.clone();
    validated.max_bitrate_bps = bps;
    validated.simulcast = false;
    Ok(validated)
}

/// Interactive state for the Screenshare Encoder Rack & Per-Participant Mixer drawer.
pub struct EncoderRackFormState {
    pub tab: EncoderRackTab,
    pub draft: UiScreenshareConfig,
    pub audio_filter_picker: AudioFilterPickerState,
    /// When set in Dual-App mode, shows the capture target picker list for Slot A or Slot B.
    pub active_dual_slot_picker: Option<UiDualShareSlot>,
    pub bitrate_input: Entity<MonoTextInput>,
    pub bitrate_custom: bool,
    pub validation_error: Option<String>,
}

/// Builds the default pre-share [`UiScreenshareConfig`] draft for the Encoder Rack.
///
/// Matches [`UiScreenshareConfig::default()`] by enabling system audio capture by default.
pub fn default_screenshare_draft(
    default_encoder: Option<UiEncoderBackend>,
    default_codec: Option<UiVideoCodec>,
) -> UiScreenshareConfig {
    UiScreenshareConfig {
        codec: default_codec.unwrap_or(UiVideoCodec::H264),
        preferred_backend: default_encoder,
        simulcast: false,
        include_system_audio: true,
        ..Default::default()
    }
}

impl EncoderRackFormState {
    pub fn new(
        default_encoder: Option<UiEncoderBackend>,
        default_codec: Option<UiVideoCodec>,
        hardware: &UiHardwareCapabilities,
        initial_audio_filter: &UiScreenshareAudioFilter,
        cx: &mut Context<RatrixShell>,
    ) -> Self {
        let mut draft = default_screenshare_draft(default_encoder, default_codec);
        let audio_filter_picker = AudioFilterPickerState::from_filter(initial_audio_filter);
        draft.audio_filter = audio_filter_picker.filter.clone();
        coerce_draft_for_hardware(&mut draft, hardware);

        let initial_kbps = (draft.max_bitrate_bps / 1_000).to_string();
        let bitrate_input = cx.new(|cx| {
            let mut input = MonoTextInput::new("kbps or Mbps (e.g. 6500 or 6.5M)", false, true, cx);
            input.set_text(initial_kbps, cx);
            input
        });

        Self {
            tab: EncoderRackTab::Encoder,
            draft,
            audio_filter_picker,
            active_dual_slot_picker: None,
            bitrate_input,
            bitrate_custom: false,
            validation_error: None,
        }
    }

    pub fn coerce_for_hardware(&mut self, hardware: &UiHardwareCapabilities) {
        coerce_draft_for_hardware(&mut self.draft, hardware);
    }

    pub fn select_resolution(
        &mut self,
        res: UiResolutionPreset,
        is_sharing: bool,
        cx: &mut Context<RatrixShell>,
    ) {
        self.draft.resolution = res;
        if !is_sharing && !self.bitrate_custom {
            let rec = recommended_bitrate_bps(res, self.draft.fps);
            self.draft.max_bitrate_bps = rec;
            self.bitrate_input
                .update(cx, |inp, cx| inp.set_text((rec / 1_000).to_string(), cx));
        }
        self.validation_error = None;
        cx.notify();
    }

    pub fn select_fps(
        &mut self,
        fps: UiFrameRatePreset,
        is_sharing: bool,
        cx: &mut Context<RatrixShell>,
    ) {
        self.draft.fps = fps;
        if !is_sharing && !self.bitrate_custom {
            let rec = recommended_bitrate_bps(self.draft.resolution, fps);
            self.draft.max_bitrate_bps = rec;
            self.bitrate_input
                .update(cx, |inp, cx| inp.set_text((rec / 1_000).to_string(), cx));
        }
        self.validation_error = None;
        cx.notify();
    }

    pub fn hydrate_from_active_share(
        &mut self,
        active: &UiResolvedScreensharePlan,
        local_audio_active: bool,
        audio_filter: &UiScreenshareAudioFilter,
        cx: &mut Context<RatrixShell>,
    ) {
        self.draft = active.config.clone();
        self.draft.include_system_audio = local_audio_active;
        self.audio_filter_picker.sync_from_filter(audio_filter);
        self.draft.audio_filter = self.audio_filter_picker.filter.clone();
        let kbps = (active.config.max_bitrate_bps / 1_000).to_string();
        self.bitrate_input
            .update(cx, |inp, cx| inp.set_text(kbps, cx));
        self.validation_error = None;
    }

    pub fn apply_bitrate_preset(&mut self, bps: u64, cx: &mut Context<RatrixShell>) {
        self.bitrate_custom = true;
        self.draft.max_bitrate_bps = bps;
        self.bitrate_input
            .update(cx, |inp, cx| inp.set_text((bps / 1_000).to_string(), cx));
        self.validation_error = None;
        cx.notify();
    }

    pub fn build_validated_config(
        &mut self,
        hardware: &UiHardwareCapabilities,
        targets: &[UiCaptureTarget],
        cx: &App,
    ) -> Result<UiScreenshareConfig, String> {
        let raw = self.bitrate_input.read(cx).text().to_owned();
        let validated =
            validate_screenshare_draft_with_targets(&self.draft, &raw, hardware, targets)?;
        self.draft = validated.clone();
        self.validation_error = None;
        Ok(validated)
    }
}

/// Pure coercion keeping a draft `UiScreenshareConfig` within verified GPU/runtime capabilities.
pub fn coerce_draft_for_hardware(
    draft: &mut UiScreenshareConfig,
    hardware: &UiHardwareCapabilities,
) {
    draft.simulcast = false;
    if !hardware.is_codec_selectable(draft.codec) {
        draft.codec = hardware
            .selectable_codecs()
            .into_iter()
            .next()
            .unwrap_or(UiVideoCodec::H264);
    }
    if let Some(pref) = draft.preferred_backend {
        let still_ok = hardware
            .available_encoders_for_codec(draft.codec)
            .iter()
            .any(|e| e.backend == pref);
        if !still_ok {
            draft.preferred_backend = None;
        }
    }
}

/// Renders the Encoder Rack, Audio Mixer, and Soundboard as a clean floating `580px x 420px`
/// centered overlay so all controls stay spacious regardless of Layout A/B/C split heights.
pub fn render_encoder_rack_overlay(
    shell: &RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let rtc = shell.rtc_state();
    let form = &shell.encoder_rack_form;
    let participant_count = remote_participants_for_mixer(rtc, shell.state().auth.user_id()).len();
    let is_connected = matches!(
        rtc.connection,
        crate::rtc_bridge::UiCallConnectionState::Connected
    );
    let is_sharing = rtc.active_screenshare.is_some();

    let clip_count = shell
        .state()
        .resolved_soundboard_for_active_room()
        .clips
        .len();

    let tab_bar = div()
        .flex_shrink_0()
        .px(px(spacing::SPACE_4))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(palette::BG_BASE))
        .border_b_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spacing::SPACE_2))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .child(
                    mono_toggle_button(
                        "rack-tab-encoder",
                        "Encoder Rack",
                        form.tab == EncoderRackTab::Encoder,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.select_encoder_rack_tab(EncoderRackTab::Encoder, cx);
                    })),
                )
                .child(
                    mono_toggle_button(
                        "rack-tab-mixer",
                        SharedString::from(format!("Audio Mixer ({participant_count})")),
                        form.tab == EncoderRackTab::Mixer,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.select_encoder_rack_tab(EncoderRackTab::Mixer, cx);
                    })),
                )
                .child(
                    mono_toggle_button(
                        "rack-tab-soundboard",
                        SharedString::from(format!("Soundboard ({clip_count})")),
                        form.tab == EncoderRackTab::Soundboard,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.select_encoder_rack_tab(EncoderRackTab::Soundboard, cx);
                    })),
                ),
        )
        .child(
            mono_ghost_button("rack-close-btn", "Close (Esc)").on_click(cx.listener(
                |this, _, _, cx| {
                    this.close_encoder_rack(cx);
                },
            )),
        );

    let body = match form.tab {
        EncoderRackTab::Encoder => render_encoder_tab(shell, cx),
        EncoderRackTab::Mixer => render_mixer_tab(shell, cx),
        EncoderRackTab::Soundboard => render_soundboard_panel(shell, true, cx),
    };

    let primary_action = evaluate_encoder_rack_primary_action(
        is_connected,
        is_sharing,
        &form.draft,
        &rtc.capture_targets,
    );
    let footer = (form.tab == EncoderRackTab::Encoder)
        .then(|| render_encoder_action_bar(is_sharing, primary_action, cx));

    div()
        .id("encoder-rack-backdrop")
        .occlude()
        .absolute()
        .inset_0()
        .bg(modal_scrim_bg())
        .flex()
        .items_center()
        .justify_center()
        .p(px(spacing::SPACE_4))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.close_encoder_rack(cx);
            }),
        )
        .child(
            div()
                .id("encoder-rack-panel")
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .w(px(580.0))
                .h(px(420.0))
                .max_w_full()
                .max_h_full()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .flex_col()
                .child(tab_bar)
                .child(
                    div()
                        .id("encoder-rack-scroll")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .p(px(spacing::SPACE_4))
                        .child(body),
                )
                .children(footer),
        )
        .into_any_element()
}

fn render_encoder_tab(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let rtc = shell.rtc_state();
    let draft = &shell.encoder_rack_form.draft;
    let compatible_encoders = rtc.hardware.available_encoders_for_codec(draft.codec);
    let selectable_codecs = {
        let probed = rtc.hardware.selectable_codecs();
        if probed.is_empty() {
            vec![UiVideoCodec::H264, UiVideoCodec::Vp8, UiVideoCodec::Vp9]
        } else {
            probed
        }
    };
    let av1_unsupported = !rtc.hardware.has_hardware_codec(UiVideoCodec::Av1);
    let resolved_active_encoder = rtc
        .hardware
        .resolve_active_encoder(draft.preferred_backend, draft.codec);
    let active_encoder_banner = match resolved_active_encoder {
        Some(enc) => {
            let path_kind = if enc.is_hardware {
                "HW"
            } else {
                "CPU (Software)"
            };
            format!(
                "Active Path: {path_kind} · {} · {} {} @ {}",
                enc.display_name,
                draft.codec.label(),
                draft.resolution.label(),
                draft.fps.label()
            )
        }
        None => format!(
            "Active Path: CPU (Software) Fallback · {} {} @ {}",
            draft.codec.label(),
            draft.resolution.label(),
            draft.fps.label()
        ),
    };

    let codec_buttons: Vec<AnyElement> = selectable_codecs
        .into_iter()
        .map(|codec| {
            let active = draft.codec == codec;
            mono_toggle_button(
                SharedString::from(format!("rack-codec-{}", codec.label())),
                codec.label(),
                active,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.encoder_rack_form.draft.codec = codec;
                if let Some(pref) = this.encoder_rack_form.draft.preferred_backend {
                    let still_ok = this
                        .rtc_state()
                        .hardware
                        .available_encoders_for_codec(codec)
                        .iter()
                        .any(|e| e.backend == pref);
                    if !still_ok {
                        this.encoder_rack_form.draft.preferred_backend = None;
                    }
                }
                this.encoder_rack_form.validation_error = None;
                cx.notify();
            }))
            .into_any_element()
        })
        .collect();

    let res_buttons: Vec<AnyElement> = UiResolutionPreset::ALL
        .into_iter()
        .map(|res| {
            let active = draft.resolution == res;
            mono_toggle_button(
                SharedString::from(format!("rack-res-{}", res.label())),
                res.label(),
                active,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                let is_sharing = this.rtc_state().active_screenshare.is_some();
                this.encoder_rack_form
                    .select_resolution(res, is_sharing, cx);
            }))
            .into_any_element()
        })
        .collect();

    let fps_buttons: Vec<AnyElement> = UiFrameRatePreset::ALL
        .into_iter()
        .map(|fps| {
            let active = draft.fps == fps;
            mono_toggle_button(
                SharedString::from(format!("rack-fps-{}", fps.as_u32())),
                fps.label(),
                active,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                let is_sharing = this.rtc_state().active_screenshare.is_some();
                this.encoder_rack_form.select_fps(fps, is_sharing, cx);
            }))
            .into_any_element()
        })
        .collect();

    let bitrate_buttons: Vec<AnyElement> = BITRATE_PRESETS_BPS
        .into_iter()
        .map(|(label, bps)| {
            let active = draft.max_bitrate_bps == bps;
            mono_toggle_button(SharedString::from(format!("rack-br-{bps}")), label, active)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.encoder_rack_form.apply_bitrate_preset(bps, cx);
                }))
                .into_any_element()
        })
        .collect();

    let auto_enc_selected = draft.preferred_backend.is_none();
    let encoder_rows: Vec<AnyElement> = std::iter::once(render_encoder_choice_row(
        "rack-enc-auto".to_owned(),
        "Auto · Best Available Hardware",
        "Selects the highest-priority local hardware encoder supporting the chosen codec, falling back to CPU (Software) if unavailable.",
        auto_enc_selected,
        None,
        cx,
    ))
    .chain(compatible_encoders.into_iter().map(|enc| {
        let active = draft.preferred_backend == Some(enc.backend);
        let tag = if enc.is_hardware {
            "HW"
        } else {
            "CPU (Software)"
        };
        let title = format!("{tag} · {}", enc.display_name);
        render_encoder_choice_row(
            format!("rack-enc-{:?}", enc.backend),
            title,
            enc.vram_fps_tradeoff.clone(),
            active,
            Some(enc.backend),
            cx,
        )
    }))
    .collect();

    let app_audio_on = draft.include_system_audio;
    let dual_enabled = draft.dual_share.enabled;
    let active_dual_slot_picker = shell.encoder_rack_form.active_dual_slot_picker;
    let is_live_dual = rtc
        .active_screenshare
        .as_ref()
        .is_some_and(|s| s.config.dual_share.enabled);
    let fallback_notice = rtc
        .active_screenshare
        .as_ref()
        .and_then(|s| s.fallback_reason.clone());

    let audio_filter_selector = app_audio_on.then(|| {
        render_audio_app_filter_selector(
            "rack-aud-filter",
            &shell.encoder_rack_form.audio_filter_picker.filter,
            &rtc.audio_apps,
            RtcViewCommand::RefreshCaptureTargets,
            AudioFilterEditTarget::DraftOnly,
            cx,
        )
    });

    let capture_target_chips: Vec<AnyElement> = rtc
        .capture_targets
        .iter()
        .enumerate()
        .map(|(idx, tgt)| {
            let is_sel = match draft.selected_capture_target_id.as_deref() {
                Some(sel) => sel == tgt.id,
                None => idx == 0,
            };
            let id_owned = tgt.id.clone();
            let label = match tgt.resolution_label.as_deref() {
                Some(res) => format!("{} · {} ({res})", tgt.kind_tag, tgt.name),
                None => format!("{} · {}", tgt.kind_tag, tgt.name),
            };
            mono_toggle_button(
                SharedString::from(format!("rack-cap-src-{idx}")),
                label,
                is_sel,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.encoder_rack_form.draft.selected_capture_target_id = Some(id_owned.clone());
                cx.notify();
            }))
            .into_any_element()
        })
        .collect();

    let dual_source_mode = dual_share_source_selection_mode(&rtc.capture_targets);
    let direct_targets = direct_capture_targets(&rtc.capture_targets);

    let dual_section = dual_enabled.then(|| {
        let cur_layout = draft.dual_share.layout;
        let cur_pip_corner = cur_layout.pip_corner();

        let layout_cards = vec![
            render_dual_layout_card(
                "rack-dual-layout-side",
                "SIDE BY SIDE",
                UiDualShareLayout::SideBySide,
                cur_pip_corner,
                cur_layout == UiDualShareLayout::SideBySide,
                cx,
            ),
            render_dual_layout_card(
                "rack-dual-layout-stack",
                "TOP / BOTTOM",
                UiDualShareLayout::TopBottom,
                cur_pip_corner,
                cur_layout == UiDualShareLayout::TopBottom,
                cx,
            ),
            render_dual_layout_card(
                "rack-dual-layout-focus",
                "FOCUS 70/30",
                UiDualShareLayout::FocusSide,
                cur_pip_corner,
                cur_layout == UiDualShareLayout::FocusSide,
                cx,
            ),
            render_dual_layout_card(
                "rack-dual-layout-pip",
                "PICTURE-IN-PIC",
                UiDualShareLayout::PictureInPicture {
                    corner: cur_pip_corner,
                    scale: UiPipScale::Medium,
                },
                cur_pip_corner,
                cur_layout.is_pip(),
                cx,
            ),
        ];

        let pip_corner_buttons: Vec<AnyElement> = UiPipCorner::ALL
            .into_iter()
            .map(|corner| {
                mono_toggle_button(
                    SharedString::from(format!("rack-dual-pip-{}", corner.short_label())),
                    corner.short_label(),
                    cur_pip_corner == corner,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_dual_share_layout(
                        UiDualShareLayout::PictureInPicture {
                            corner,
                            scale: UiPipScale::Medium,
                        },
                        cx,
                    );
                }))
                .into_any_element()
            })
            .collect();

        let source_block: AnyElement = match dual_source_mode {
            DualShareSourceSelectionMode::WaylandPortal => div()
                .p(px(spacing::SPACE_2))
                .bg(mono_rgb(palette::BG_VOID))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .child(WAYLAND_DUAL_SHARE_STATUS_TEXT),
                )
                .when(is_live_dual, |box_el| {
                    box_el.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(spacing::SPACE_1))
                            .child(
                                mono_ghost_button("rack-dual-change-a", "[CHANGE A]").on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.replace_dual_share_slot(
                                            UiDualShareSlot::SlotA,
                                            None,
                                            None,
                                            cx,
                                        );
                                    }),
                                ),
                            )
                            .child(
                                mono_ghost_button("rack-dual-change-b", "[CHANGE B]").on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.replace_dual_share_slot(
                                            UiDualShareSlot::SlotB,
                                            None,
                                            None,
                                            cx,
                                        );
                                    }),
                                ),
                            ),
                    )
                })
                .into_any_element(),
            DualShareSourceSelectionMode::DirectTargets => {
                let slot_a_id = draft.dual_share.slot_a_target_id.as_deref();
                let slot_b_id = draft.dual_share.slot_b_target_id.as_deref();
                let slot_a_label = draft
                    .dual_share
                    .slot_a_label
                    .as_deref()
                    .unwrap_or("Select window or monitor...");
                let slot_b_label = draft
                    .dual_share
                    .slot_b_label
                    .as_deref()
                    .unwrap_or("Select window or monitor...");
                let same_target = slot_a_id.is_some() && slot_a_id == slot_b_id;

                let slot_picker_chips: Vec<AnyElement> = active_dual_slot_picker
                    .map(|slot| {
                        let (selected_id, sibling_id) = match slot {
                            UiDualShareSlot::SlotA => (slot_a_id, slot_b_id),
                            UiDualShareSlot::SlotB => (slot_b_id, slot_a_id),
                        };
                        direct_targets
                            .iter()
                            .enumerate()
                            .map(|(idx, tgt)| {
                                let is_sel = selected_id == Some(tgt.id.as_str());
                                let in_sibling = sibling_id == Some(tgt.id.as_str());
                                let id_owned = tgt.id.clone();
                                let name_owned = tgt.name.clone();
                                let base_label = match tgt.resolution_label.as_deref() {
                                    Some(res) => {
                                        format!("{} · {} ({res})", tgt.kind_tag, tgt.name)
                                    }
                                    None => format!("{} · {}", tgt.kind_tag, tgt.name),
                                };
                                let chip_label = if in_sibling {
                                    format!("{base_label} [OTHER SLOT]")
                                } else {
                                    base_label
                                };
                                mono_toggle_button(
                                    SharedString::from(format!("rack-dual-slot-tgt-{idx}")),
                                    chip_label,
                                    is_sel,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.select_dual_share_slot_target(
                                        slot,
                                        Some(id_owned.clone()),
                                        Some(name_owned.clone()),
                                        cx,
                                    );
                                }))
                                .into_any_element()
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                div()
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .flex()
                            .items_stretch()
                            .gap(px(spacing::SPACE_2))
                            .child(render_direct_slot_card(
                                "rack-dual-pick-a",
                                "SLOT A",
                                "Primary / Left",
                                slot_a_label,
                                slot_a_id.is_some(),
                                active_dual_slot_picker == Some(UiDualShareSlot::SlotA),
                                UiDualShareSlot::SlotA,
                                cx,
                            ))
                            .child(render_direct_slot_card(
                                "rack-dual-pick-b",
                                "SLOT B",
                                "Secondary / Right",
                                slot_b_label,
                                slot_b_id.is_some(),
                                active_dual_slot_picker == Some(UiDualShareSlot::SlotB),
                                UiDualShareSlot::SlotB,
                                cx,
                            )),
                    )
                    .when(same_target, |col| {
                        col.child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child("Slot A and Slot B must be two different targets"),
                        )
                    })
                    .when_some(active_dual_slot_picker, |col, slot| {
                        col.child(
                            div()
                                .p(px(spacing::SPACE_2))
                                .bg(mono_rgb(palette::BG_VOID))
                                .border_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_1))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child(SharedString::from(format!(
                                            "Choose target for {}:",
                                            slot.label()
                                        ))),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .gap(px(spacing::SPACE_1))
                                        .children(slot_picker_chips),
                                ),
                        )
                    })
                    .into_any_element()
            }
        };

        div()
            .p(px(spacing::SPACE_2))
            .bg(mono_rgb(palette::BG_BASE))
            .border_1()
            .border_color(mono_rgb(palette::BORDER_SUBTLE))
            .flex()
            .flex_col()
            .gap(px(spacing::SPACE_2))
            // Visual layout cards
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_1))
                    .child(mono_section_overline("Layout"))
                    .child(
                        div()
                            .flex()
                            .items_stretch()
                            .gap(px(spacing::SPACE_2))
                            .children(layout_cards),
                    )
                    .when(cur_layout.is_pip(), |col| {
                        col.child(
                            div()
                                .pt(px(spacing::SPACE_1))
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_1))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child("PiP Corner:"),
                                )
                                .children(pip_corner_buttons),
                        )
                    }),
            )
            // Platform-aware source selection (Wayland portal notice vs X11/Windows Slot A & B)
            .child(source_block)
    });

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_3))
        // Active path banner (HW vs CPU Software clarity)
        .child(
            div()
                .px(px(spacing::SPACE_2))
                .py(px(spacing::SPACE_1))
                .bg(mono_rgb(palette::BG_BASE))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(SharedString::from(active_encoder_banner)),
                )
                .when(av1_unsupported, |el| {
                    el.child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child("AV1 hidden — requires hardware AV1 GPU/runtime support"),
                    )
                }),
        )
        // Top Mode Switch: [1 SOURCE] | [2 APPS (DUAL)]
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .bg(mono_rgb(palette::BG_BASE))
                                .border_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .child(
                                    mono_toggle_button(
                                        "rack-mode-single",
                                        "[1 SOURCE]",
                                        !dual_enabled,
                                    )
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.set_dual_share_mode(false, cx);
                                        },
                                    )),
                                )
                                .child(
                                    mono_toggle_button(
                                        "rack-mode-dual",
                                        "[2 APPS (DUAL)]",
                                        dual_enabled,
                                    )
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.set_dual_share_mode(true, cx);
                                        },
                                    )),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_1))
                                .flex_shrink_0()
                                .child(
                                    mono_ghost_button("rack-quick-share-defaults", "[QUICK SHARE]")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.open_quick_share_config_modal(cx);
                                        })),
                                )
                                .child(
                                    mono_ghost_button("rack-refresh-sources", "Refresh").on_click(
                                        cx.listener(|this, _, _, _| {
                                            this.dispatch_rtc(
                                                RtcViewCommand::RefreshCaptureTargets,
                                            );
                                        }),
                                    ),
                                ),
                        ),
                )
                .when(!dual_enabled && !capture_target_chips.is_empty(), |col| {
                    col.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(spacing::SPACE_1))
                            .children(capture_target_chips),
                    )
                })
                .children(dual_section),
        )
        .child(mono_hairline_h())
        // Row 1: Codec + Resolution + FPS
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(spacing::SPACE_3))
                .child(render_labeled_group("Codec", codec_buttons))
                .child(render_labeled_group("Resolution", res_buttons))
                .child(render_labeled_group("FPS", fps_buttons)),
        )
        // Row 2: Bitrate presets + custom input + Single-Layer / App Audio options
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(spacing::SPACE_3))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_1))
                        .child(mono_section_overline("Max Bitrate (kbps / M)"))
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(spacing::SPACE_1))
                                .children(bitrate_buttons)
                                .child(
                                    div()
                                        .w(px(130.0))
                                        .child(shell.encoder_rack_form.bitrate_input.clone()),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_1))
                        .child(mono_section_overline("Stream Options"))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_1))
                                .child(
                                    div()
                                        .px(px(spacing::SPACE_2))
                                        .py(px(spacing::SPACE_1))
                                        .bg(mono_rgb(palette::BG_BASE))
                                        .border_1()
                                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                        .child("Single-Layer"),
                                )
                                .child(
                                    mono_toggle_button(
                                        "rack-app-audio-toggle",
                                        pre_share_system_audio_label(app_audio_on),
                                        app_audio_on,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            toggle_draft_system_audio(
                                                &mut this.encoder_rack_form.draft,
                                            );
                                            cx.notify();
                                        },
                                    )),
                                ),
                        ),
                ),
        )
        .child(mono_hairline_h())
        // Row 3: Per-App Screenshare Audio Source Filter (Separate from Mic)
        .when_some(audio_filter_selector, |col, selector| {
            col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_2))
                    .child(mono_section_overline(
                        "System Audio Filter (Separate from Mic)",
                    ))
                    .child(selector),
            )
            .child(mono_hairline_h())
        })
        // Row 4: Dynamically Filtered Encoder Backends with Trade-off Notices
        .child(
            div()
                .flex()
                .flex_col()
                .child(div().pb(px(spacing::SPACE_1)).child(mono_section_overline(
                    SharedString::from(format!(
                        "Encoder Backends · {} (VRAM/FPS vs Quality)",
                        draft.codec.label()
                    )),
                )))
                .children(encoder_rows),
        )
        .when_some(fallback_notice, |col, msg| {
            col.child(
                div()
                    .pl(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_1))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_l_2()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                    .child(SharedString::from(format!("Fallback: {msg}"))),
            )
        })
        .when_some(
            shell.encoder_rack_form.validation_error.clone(),
            |col, err| {
                col.child(
                    div()
                        .pl(px(spacing::SPACE_2))
                        .py(px(spacing::SPACE_1))
                        .bg(mono_rgb(palette::BG_VOID))
                        .border_l_2()
                        .border_color(mono_rgb(palette::BORDER_BRIGHT))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(SharedString::from(format!("Error: {err}"))),
                )
            },
        )
        .into_any_element()
}

fn render_dual_layout_preview(
    layout: UiDualShareLayout,
    pip_corner: UiPipCorner,
    selected: bool,
) -> AnyElement {
    let border_col = mono_rgb(if selected {
        palette::INVERT_FG
    } else {
        palette::BORDER_STRONG
    });
    let fill_a = mono_rgb(if selected {
        palette::BG_ELEVATED
    } else {
        palette::BG_HOVER
    });
    let fill_b = mono_rgb(if selected {
        palette::BG_BASE
    } else {
        palette::BG_VOID
    });
    let text_col = mono_rgb(palette::PURE_WHITE);

    let box_label = |label: &'static str| {
        div()
            .font_family(typography::FONT_TABULAR_MONO)
            .text_size(px(9.0))
            .font_weight(FontWeight::BOLD)
            .text_color(text_col)
            .child(label)
    };

    let frame = div()
        .w(px(58.0))
        .h(px(34.0))
        .border_1()
        .border_color(border_col)
        .bg(mono_rgb(palette::BG_VOID));

    match layout {
        UiDualShareLayout::SideBySide => frame
            .flex()
            .flex_row()
            .child(
                div()
                    .w(px(28.0))
                    .h_full()
                    .bg(fill_a)
                    .border_r_1()
                    .border_color(border_col)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(box_label("A")),
            )
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .bg(fill_b)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(box_label("B")),
            )
            .into_any_element(),
        UiDualShareLayout::TopBottom => frame
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .h(px(16.0))
                    .bg(fill_a)
                    .border_b_1()
                    .border_color(border_col)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(box_label("A")),
            )
            .child(
                div()
                    .w_full()
                    .flex_1()
                    .bg(fill_b)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(box_label("B")),
            )
            .into_any_element(),
        UiDualShareLayout::FocusSide => frame
            .flex()
            .flex_row()
            .child(
                div()
                    .w(px(38.0))
                    .h_full()
                    .bg(fill_a)
                    .border_r_1()
                    .border_color(border_col)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(box_label("A")),
            )
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .bg(fill_b)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(box_label("b")),
            )
            .into_any_element(),
        UiDualShareLayout::PictureInPicture { .. } => {
            let mut inset = div()
                .absolute()
                .w(px(18.0))
                .h(px(12.0))
                .bg(fill_b)
                .border_1()
                .border_color(mono_rgb(palette::PURE_WHITE))
                .flex()
                .items_center()
                .justify_center()
                .child(box_label("b"));
            inset = match pip_corner {
                UiPipCorner::TopLeft => inset.top(px(2.0)).left(px(2.0)),
                UiPipCorner::TopRight => inset.top(px(2.0)).right(px(2.0)),
                UiPipCorner::BottomLeft => inset.bottom(px(2.0)).left(px(2.0)),
                UiPipCorner::BottomRight => inset.bottom(px(2.0)).right(px(2.0)),
            };
            frame
                .relative()
                .bg(fill_a)
                .flex()
                .items_center()
                .justify_center()
                .child(box_label("A"))
                .child(inset)
                .into_any_element()
        }
    }
}

fn render_dual_layout_card(
    id: &'static str,
    label: &'static str,
    layout: UiDualShareLayout,
    pip_corner: UiPipCorner,
    selected: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    div()
        .id(id)
        .cursor_pointer()
        .flex_1()
        .min_w_0()
        .px(px(spacing::SPACE_1))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(if selected {
            palette::PURE_WHITE
        } else {
            palette::BG_ELEVATED
        }))
        .border_1()
        .border_color(mono_rgb(if selected {
            palette::PURE_WHITE
        } else {
            palette::BORDER_SUBTLE
        }))
        .when(!selected, |el| {
            el.hover(|s| {
                s.bg(mono_rgb(palette::BG_HOVER))
                    .border_color(mono_rgb(palette::BORDER_STRONG))
            })
        })
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(spacing::SPACE_1))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.select_dual_share_layout(layout, cx);
        }))
        .child(render_dual_layout_preview(layout, pip_corner, selected))
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_2XS))
                .font_weight(FontWeight::BOLD)
                .text_color(mono_rgb(if selected {
                    palette::INVERT_FG
                } else {
                    palette::TEXT_PRIMARY
                }))
                .child(label),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_direct_slot_card(
    id: &'static str,
    slot_title: &'static str,
    role_subtitle: &'static str,
    target_label: &str,
    has_target: bool,
    picker_open: bool,
    slot: UiDualShareSlot,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let target_text = SharedString::from(target_label.to_owned());
    div()
        .id(id)
        .cursor_pointer()
        .flex_1()
        .min_w_0()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(if picker_open {
            palette::BG_HOVER
        } else {
            palette::BG_VOID
        }))
        .border_1()
        .border_color(mono_rgb(if picker_open {
            palette::PURE_WHITE
        } else {
            palette::BORDER_SUBTLE
        }))
        .hover(|s| s.border_color(mono_rgb(palette::BORDER_STRONG)))
        .flex()
        .flex_col()
        .gap(px(2.0))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.encoder_rack_form.active_dual_slot_picker =
                if this.encoder_rack_form.active_dual_slot_picker == Some(slot) {
                    None
                } else {
                    Some(slot)
                };
            cx.notify();
        }))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(slot_title),
                )
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child(role_subtitle),
                ),
        )
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_XS))
                .text_color(mono_rgb(if has_target {
                    palette::TEXT_PRIMARY
                } else {
                    palette::TEXT_MUTED
                }))
                .child(target_text),
        )
        .into_any_element()
}

fn render_encoder_action_bar(
    is_sharing: bool,
    primary_action: EncoderRackPrimaryAction,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    div()
        .flex_shrink_0()
        .px(px(spacing::SPACE_4))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(palette::BG_BASE))
        .border_t_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spacing::SPACE_2))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .truncate()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_XS))
                .text_color(mono_rgb(palette::TEXT_MUTED))
                .child(primary_action.status_hint),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .flex_shrink_0()
                .when(is_sharing, |row| {
                    row.child(
                        mono_ghost_button("rack-stop-share-btn", "Stop Share")
                            .flex_shrink_0()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.stop_screenshare(window, cx);
                            })),
                    )
                })
                .child(
                    mono_cta_button(
                        "rack-apply-share-btn",
                        primary_action.label,
                        primary_action.enabled,
                    )
                    .flex_shrink_0()
                    .when(primary_action.enabled, |btn| {
                        btn.on_click(cx.listener(move |this, _, _, cx| {
                            this.submit_screenshare_config(is_sharing, cx);
                        }))
                    }),
                ),
        )
        .into_any_element()
}

fn render_labeled_group(label: &'static str, buttons: Vec<AnyElement>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_1))
        .child(mono_section_overline(label))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .children(buttons),
        )
        .into_any_element()
}

fn render_encoder_choice_row(
    id: String,
    title: impl Into<SharedString>,
    tradeoff: impl Into<SharedString>,
    selected: bool,
    backend: Option<UiEncoderBackend>,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let title_str: SharedString = title.into();
    let tradeoff_str: SharedString = tradeoff.into();

    div()
        .id(SharedString::from(id))
        .cursor_pointer()
        .py(px(spacing::SPACE_2))
        .pr(px(spacing::SPACE_2))
        .pl(px(if selected {
            spacing::SPACE_2 - 2.0
        } else {
            spacing::SPACE_2
        }))
        .bg(mono_rgb(if selected {
            palette::BG_HOVER
        } else {
            palette::BG_ELEVATED
        }))
        .border_b_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .when(selected, |el| {
            el.border_l_2()
                .border_color(mono_rgb(palette::BORDER_BRIGHT))
        })
        .when(!selected, |el| {
            el.hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
        })
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_MICRO))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.encoder_rack_form.draft.preferred_backend = backend;
            cx.notify();
        }))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .font_weight(if selected {
                            FontWeight::BOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(mono_rgb(if selected {
                            palette::PURE_WHITE
                        } else {
                            palette::TEXT_PRIMARY
                        }))
                        .child(title_str),
                )
                .child(
                    div()
                        .px(px(spacing::SPACE_1))
                        .bg(mono_rgb(if selected {
                            palette::PURE_WHITE
                        } else {
                            palette::BG_BASE
                        }))
                        .text_color(mono_rgb(if selected {
                            palette::INVERT_FG
                        } else {
                            palette::TEXT_MUTED
                        }))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .child(if selected { "Selected" } else { "Use" }),
                ),
        )
        .child(
            div()
                .font_family(typography::FONT_UI_SANS)
                .text_size(px(typography::TEXT_XS))
                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                .child(tradeoff_str),
        )
        .into_any_element()
}

fn render_mixer_tab(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let rtc = shell.rtc_state();
    let remote_participants = remote_participants_for_mixer(rtc, shell.state().auth.user_id());
    if remote_participants.is_empty() {
        return div()
            .py(px(spacing::SPACE_3))
            .font_family(typography::FONT_TABULAR_MONO)
            .text_size(px(typography::TEXT_XS))
            .text_color(mono_rgb(palette::TEXT_MUTED))
            .child("No remote participants in call — independent voice and stream sliders appear here when peers join.")
            .into_any_element();
    }

    let rows: Vec<AnyElement> = remote_participants
        .into_iter()
        .map(|p| {
            let sfx_muted =
                p.audio.soundboard_muted || rtc.soundboard_muted_users.contains(&p.user_id);
            let uid_sfx = p.user_id.clone();
            let glyph = if p.is_speaking { "●" } else { "○" };
            let has_override = p.has_custom_audio_override();
            let reset_cmd = build_reset_volumes_command(&p.participant_id);
            let bridge_reset = shell.rtc_bridge();
            let voice_row = render_participant_stream_control_row(
                &format!("rack-mix-{}", p.participant_id),
                p,
                UiAudioStreamKind::Voice,
                rtc.deafened,
                shell.rtc_bridge(),
            );
            let stream_row = should_show_screenshare_audio_row(p).then(|| {
                render_participant_stream_control_row(
                    &format!("rack-mix-{}", p.participant_id),
                    p,
                    UiAudioStreamKind::ScreenshareAudio,
                    false,
                    shell.rtc_bridge(),
                )
            });

            div()
                .py(px(spacing::SPACE_2))
                .pr(px(spacing::SPACE_2))
                .pl(px(if p.is_speaking {
                    spacing::SPACE_2 - 2.0
                } else {
                    0.0
                }))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .when(p.is_speaking, |row| {
                    row.border_l_2()
                        .border_color(mono_rgb(palette::BORDER_BRIGHT))
                })
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child(SharedString::from(format!(
                                    "{glyph} {} · {}",
                                    p.display_name, p.user_id
                                ))),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_2))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .when(p.mic_muted_remotely, |row| {
                                    row.child(
                                        div()
                                            .text_color(mono_rgb(palette::TEXT_MUTED))
                                            .child("Remote Muted"),
                                    )
                                })
                                .when(should_show_remote_screenshare_audio_badge(p), |row| {
                                    row.child(mono_screenshare_audio_badge())
                                })
                                .child(
                                    div()
                                        .text_color(mono_rgb(if p.e2ee_key_installed {
                                            palette::TEXT_PRIMARY
                                        } else {
                                            palette::TEXT_MUTED
                                        }))
                                        .child(if p.e2ee_key_installed {
                                            "E2EE"
                                        } else {
                                            "Syncing"
                                        }),
                                )
                                .when(has_override, |row| {
                                    row.child(
                                        mono_ghost_button(
                                            SharedString::from(format!(
                                                "mix-reset-{}",
                                                p.participant_id
                                            )),
                                            "[RESET]",
                                        )
                                        .px(px(6.0))
                                        .py(px(1.0))
                                        .on_click(
                                            move |_, _, cx| {
                                                cx.stop_propagation();
                                                bridge_reset.send(reset_cmd.clone());
                                            },
                                        ),
                                    )
                                })
                                .child(
                                    mono_toggle_button(
                                        SharedString::from(format!(
                                            "mix-sfx-mute-{}",
                                            p.participant_id
                                        )),
                                        if sfx_muted { "SFX Muted" } else { "SFX On" },
                                        sfx_muted,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, _| {
                                            this.dispatch_rtc(
                                                RtcViewCommand::SetParticipantSoundboardMuted {
                                                    user_id: uid_sfx.clone(),
                                                    muted: !sfx_muted,
                                                },
                                            );
                                        },
                                    )),
                                ),
                        ),
                )
                .child(voice_row)
                .children(stream_row)
                .into_any_element()
        })
        .collect();

    div()
        .flex()
        .flex_col()
        .when(rtc.deafened, |col| {
            col.child(
                div()
                    .pb(px(spacing::SPACE_2))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .text_color(mono_rgb(palette::PURE_WHITE))
                    .child("Local deafen active — all participant playback silenced"),
            )
        })
        .children(rows)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lazy_target_refresh_triggers_for_encoder_rack_only() {
        // Opening directly on Encoder tab always refreshes sources.
        assert!(should_refresh_targets_on_encoder_rack_action(
            true,
            EncoderRackTab::Encoder,
            EncoderRackTab::Encoder,
            true,
        ));
        assert!(should_refresh_targets_on_encoder_rack_action(
            true,
            EncoderRackTab::Mixer,
            EncoderRackTab::Encoder,
            false,
        ));

        // Opening or switching to Mixer never triggers PipeWire/WGC capture enumeration.
        assert!(!should_refresh_targets_on_encoder_rack_action(
            true,
            EncoderRackTab::Encoder,
            EncoderRackTab::Mixer,
            true,
        ));
        assert!(!should_refresh_targets_on_encoder_rack_action(
            false,
            EncoderRackTab::Encoder,
            EncoderRackTab::Mixer,
            true,
        ));

        // Switching from Mixer -> Encoder triggers refresh; clicking already-active Encoder tab
        // only refreshes if targets are still empty.
        assert!(should_refresh_targets_on_encoder_rack_action(
            false,
            EncoderRackTab::Mixer,
            EncoderRackTab::Encoder,
            false,
        ));
        assert!(!should_refresh_targets_on_encoder_rack_action(
            false,
            EncoderRackTab::Encoder,
            EncoderRackTab::Encoder,
            false,
        ));
        assert!(should_refresh_targets_on_encoder_rack_action(
            false,
            EncoderRackTab::Encoder,
            EncoderRackTab::Encoder,
            true,
        ));
    }

    #[test]
    fn gtx_1650_super_selectable_codecs_exclude_av1_and_detect_active_path() {
        use crate::rtc_bridge::{UiEncoderCapability, UiGpuClass};

        let gtx_1650_caps = UiHardwareCapabilities {
            encoders: vec![
                UiEncoderCapability {
                    backend: UiEncoderBackend::Nvenc,
                    display_name: "NVIDIA NVENC (GTX 1650 SUPER)".to_owned(),
                    gpu_id: Some("dgpu".to_owned()),
                    gpu_class: Some(UiGpuClass::Discrete),
                    supported_codecs: vec![UiVideoCodec::H264],
                    vram_fps_tradeoff: "NVENC".to_owned(),
                    is_hardware: true,
                    available: false,
                },
                UiEncoderCapability {
                    backend: UiEncoderBackend::Software,
                    display_name: "CPU Software Fallback (OpenH264 / libvpx / SVT)".to_owned(),
                    gpu_id: None,
                    gpu_class: None,
                    supported_codecs: vec![
                        UiVideoCodec::H264,
                        UiVideoCodec::Vp8,
                        UiVideoCodec::Vp9,
                    ],
                    vram_fps_tradeoff: "CPU".to_owned(),
                    is_hardware: false,
                    available: true,
                },
            ],
            ..Default::default()
        };

        assert!(!gtx_1650_caps.has_hardware_codec(UiVideoCodec::Av1));
        assert!(!gtx_1650_caps.is_codec_selectable(UiVideoCodec::Av1));
        assert_eq!(
            gtx_1650_caps.selectable_codecs(),
            vec![UiVideoCodec::H264, UiVideoCodec::Vp8, UiVideoCodec::Vp9]
        );

        let active = gtx_1650_caps
            .resolve_active_encoder(None, UiVideoCodec::H264)
            .expect("software fallback present");
        assert!(!active.is_hardware);
        assert_eq!(active.backend, UiEncoderBackend::Software);

        let mut draft = UiScreenshareConfig {
            codec: UiVideoCodec::Av1,
            preferred_backend: Some(UiEncoderBackend::Nvenc),
            simulcast: true,
            ..Default::default()
        };
        coerce_draft_for_hardware(&mut draft, &gtx_1650_caps);
        assert_eq!(draft.codec, UiVideoCodec::H264);
        assert_eq!(draft.preferred_backend, None);
        assert!(!draft.simulcast);
    }

    #[test]
    fn av1_capable_gpu_allows_av1_codec_selection() {
        use crate::rtc_bridge::{UiEncoderCapability, UiGpuClass};

        let rtx_40_caps = UiHardwareCapabilities {
            encoders: vec![
                UiEncoderCapability {
                    backend: UiEncoderBackend::Nvenc,
                    display_name: "NVIDIA NVENC (RTX 4070)".to_owned(),
                    gpu_id: Some("dgpu".to_owned()),
                    gpu_class: Some(UiGpuClass::Discrete),
                    supported_codecs: vec![UiVideoCodec::H264, UiVideoCodec::Av1],
                    vram_fps_tradeoff: "NVENC".to_owned(),
                    is_hardware: true,
                    available: true,
                },
                UiEncoderCapability {
                    backend: UiEncoderBackend::Software,
                    display_name: "CPU Software Fallback (OpenH264 / libvpx / SVT)".to_owned(),
                    gpu_id: None,
                    gpu_class: None,
                    supported_codecs: vec![
                        UiVideoCodec::H264,
                        UiVideoCodec::Vp8,
                        UiVideoCodec::Vp9,
                    ],
                    vram_fps_tradeoff: "CPU".to_owned(),
                    is_hardware: false,
                    available: true,
                },
            ],
            ..Default::default()
        };

        assert!(rtx_40_caps.has_hardware_codec(UiVideoCodec::Av1));
        assert!(rtx_40_caps.is_codec_selectable(UiVideoCodec::Av1));
        assert_eq!(
            rtx_40_caps.selectable_codecs(),
            vec![
                UiVideoCodec::H264,
                UiVideoCodec::Vp8,
                UiVideoCodec::Vp9,
                UiVideoCodec::Av1,
            ]
        );
        let active = rtx_40_caps
            .resolve_active_encoder(None, UiVideoCodec::Av1)
            .expect("hw av1 encoder present");
        assert!(active.is_hardware);
        assert_eq!(active.backend, UiEncoderBackend::Nvenc);
    }

    #[test]
    fn default_screenshare_draft_enables_system_audio() {
        let draft = default_screenshare_draft(None, None);
        assert!(draft.include_system_audio);
        assert!(!draft.simulcast);
        assert_eq!(draft.codec, UiVideoCodec::H264);
        assert_eq!(
            pre_share_system_audio_label(draft.include_system_audio),
            "[SYSTEM AUDIO: ON]"
        );

        let custom =
            default_screenshare_draft(Some(UiEncoderBackend::Software), Some(UiVideoCodec::Vp8));
        assert!(custom.include_system_audio);
        assert_eq!(custom.preferred_backend, Some(UiEncoderBackend::Software));
        assert_eq!(custom.codec, UiVideoCodec::Vp8);
    }

    #[test]
    fn pre_share_system_audio_toggle_wires_into_validated_start_screenshare_config() {
        use crate::rtc_bridge::UiEncoderCapability;

        let caps = UiHardwareCapabilities {
            encoders: vec![UiEncoderCapability {
                backend: UiEncoderBackend::Software,
                display_name: "CPU Software Fallback".to_owned(),
                gpu_id: None,
                gpu_class: None,
                supported_codecs: vec![UiVideoCodec::H264],
                vram_fps_tradeoff: "CPU".to_owned(),
                is_hardware: false,
                available: true,
            }],
            ..Default::default()
        };

        let mut draft = UiScreenshareConfig {
            include_system_audio: false,
            ..Default::default()
        };
        assert_eq!(
            pre_share_system_audio_label(draft.include_system_audio),
            "[SYSTEM AUDIO: OFF]"
        );

        let cfg_off = validate_screenshare_draft(&draft, "4500", &caps).unwrap();
        assert!(!cfg_off.include_system_audio);
        assert_eq!(
            RtcViewCommand::StartScreenshare(cfg_off.clone()),
            RtcViewCommand::StartScreenshare(UiScreenshareConfig {
                include_system_audio: false,
                ..cfg_off
            })
        );

        assert!(toggle_draft_system_audio(&mut draft));
        assert_eq!(
            pre_share_system_audio_label(draft.include_system_audio),
            "[SYSTEM AUDIO: ON]"
        );

        let cfg_on = validate_screenshare_draft(&draft, "6000", &caps).unwrap();
        assert!(cfg_on.include_system_audio);
        assert_eq!(cfg_on.max_bitrate_bps, 6_000_000);
        match RtcViewCommand::StartScreenshare(cfg_on) {
            RtcViewCommand::StartScreenshare(started) => assert!(started.include_system_audio),
            _ => unreachable!("expected StartScreenshare"),
        }
    }

    #[test]
    fn encoder_rack_audio_filter_picker_transitions_preserve_mode_lists_and_emit_live_command() {
        let mut picker = AudioFilterPickerState::default();
        assert_eq!(
            picker.filter.mode,
            UiScreenshareAudioFilterMode::ExcludeApps
        );
        assert!(picker.filter.is_app_checked("firefox"));
        assert!(picker.filter.is_app_checked("discord"));

        // Unchecking Discord in ExcludeApps adds it to exclude list & emits live filter command.
        let after_exclude = picker.toggle_app("Discord");
        assert_eq!(
            after_exclude.mode,
            UiScreenshareAudioFilterMode::ExcludeApps
        );
        assert_eq!(after_exclude.app_ids, vec!["discord"]);
        assert!(!after_exclude.is_app_checked("discord"));
        assert!(after_exclude.is_app_checked("firefox"));
        assert_eq!(
            build_update_audio_filter_command(&after_exclude),
            RtcViewCommand::UpdateScreenshareAudioFilter(after_exclude.clone())
        );

        // Switching to IncludeApps starts with empty include list (without leaking excluded Discord).
        let switched_include = picker.set_mode(UiScreenshareAudioFilterMode::IncludeApps);
        assert_eq!(
            switched_include.mode,
            UiScreenshareAudioFilterMode::IncludeApps
        );
        assert!(switched_include.app_ids.is_empty());
        assert!(!switched_include.is_app_checked("firefox"));

        // Checking Firefox & Spotify in IncludeApps captures only those two (never Ratrix).
        picker.toggle_app("firefox");
        picker.toggle_app("ratrix");
        let after_include = picker.toggle_app("spotify");
        assert_eq!(after_include.app_ids, vec!["firefox", "spotify"]);
        assert!(after_include.is_app_checked("firefox"));
        assert!(after_include.is_app_checked("spotify"));
        assert!(!after_include.is_app_checked("discord"));
        assert!(!after_include.is_app_checked("ratrix"));

        // Flipping back to ExcludeApps restores the remembered Discord exclusion.
        let restored_exclude = picker.set_mode(UiScreenshareAudioFilterMode::ExcludeApps);
        assert_eq!(
            restored_exclude.mode,
            UiScreenshareAudioFilterMode::ExcludeApps
        );
        assert_eq!(restored_exclude.app_ids, vec!["discord"]);
    }

    #[test]
    fn encoder_rack_dual_share_mode_slot_pickers_and_layout_transitions() {
        let mut draft = default_screenshare_draft(None, None);
        assert!(!draft.dual_share.enabled);

        // Enable Dual-App mode & pick Slot A / Slot B targets.
        set_draft_dual_share_mode(&mut draft, true);
        assert!(draft.dual_share.enabled);
        select_draft_dual_share_slot_target(
            &mut draft,
            UiDualShareSlot::SlotA,
            Some("window:100:YouTube - Firefox".to_owned()),
            Some("YouTube - Firefox".to_owned()),
        );
        select_draft_dual_share_slot_target(
            &mut draft,
            UiDualShareSlot::SlotB,
            Some("window:200:Spotify".to_owned()),
            Some("Spotify".to_owned()),
        );
        set_draft_dual_share_layout(
            &mut draft,
            UiDualShareLayout::PictureInPicture {
                corner: UiPipCorner::TopLeft,
                scale: UiPipScale::Medium,
            },
        );
        assert_eq!(
            draft.dual_share.layout,
            UiDualShareLayout::PictureInPicture {
                corner: UiPipCorner::TopLeft,
                scale: UiPipScale::Medium,
            }
        );

        // Reset on StopScreenshare clears transient focus/swap/slot statuses while keeping user's mode.
        draft.dual_share.swapped = true;
        draft.dual_share.focus_mode = UiDualShareFocusMode::SoloB;
        draft.dual_share.slot_a_status = UiDualShareSlotStatus::PausedMinimized;
        reset_dual_share_runtime_statuses(&mut draft);
        assert!(!draft.dual_share.swapped);
        assert_eq!(draft.dual_share.focus_mode, UiDualShareFocusMode::Composite);
        assert_eq!(
            draft.dual_share.slot_a_status,
            UiDualShareSlotStatus::Waiting
        );
        assert_eq!(
            draft.dual_share.slot_b_status,
            UiDualShareSlotStatus::Waiting
        );
    }

    #[test]
    fn encoder_rack_live_audio_and_filter_edits_stage_in_draft_and_apply_seamlessly_without_restart(
    ) {
        use crate::rtc_bridge::UiEncoderCapability;

        let caps = UiHardwareCapabilities {
            encoders: vec![UiEncoderCapability {
                backend: UiEncoderBackend::Nvenc,
                display_name: "NVIDIA NVENC".to_owned(),
                gpu_id: None,
                gpu_class: None,
                supported_codecs: vec![UiVideoCodec::H264, UiVideoCodec::Vp9],
                vram_fps_tradeoff: "NVENC".to_owned(),
                is_hardware: true,
                available: true,
            }],
            ..Default::default()
        };

        let active_cfg = UiScreenshareConfig {
            codec: UiVideoCodec::H264,
            resolution: UiResolutionPreset::P1080,
            fps: UiFrameRatePreset::Fps30,
            max_bitrate_bps: 6_000_000,
            preferred_backend: None,
            include_system_audio: true,
            audio_filter: UiScreenshareAudioFilter::default(),
            ..Default::default()
        };
        let active_plan = UiResolvedScreensharePlan {
            config: active_cfg.clone(),
            selected_encoder_backend: UiEncoderBackend::Nvenc,
            selected_encoder_name: "NVIDIA NVENC".to_owned(),
            fallback_reason: None,
        };

        // 1. Stage audio toggle + filter mode + app checkbox in Encoder Rack draft ONLY (zero commands emitted).
        let mut draft = active_cfg.clone();
        let mut picker = AudioFilterPickerState::from_filter(&active_cfg.audio_filter);
        assert!(!toggle_draft_system_audio(&mut draft));
        let staged_mode = stage_draft_audio_filter_mode(
            &mut draft,
            &mut picker,
            UiScreenshareAudioFilterMode::IncludeApps,
        );
        assert_eq!(staged_mode.mode, UiScreenshareAudioFilterMode::IncludeApps);
        let staged_app = stage_draft_audio_filter_app(&mut draft, &mut picker, "firefox");
        assert_eq!(staged_app.app_ids, vec!["firefox"]);
        assert_eq!(draft.audio_filter, staged_app);
        // Active live state is still untouched until [Apply Changes] is clicked.
        assert!(active_plan.config.include_system_audio);
        assert_eq!(
            active_plan.config.audio_filter.mode,
            UiScreenshareAudioFilterMode::ExcludeApps
        );

        // 2. Clicking [Apply Changes] with audio off + filter + resolution + FPS emits live commands
        //    ONLY (filter -> live video params -> SetScreenshareAudioEnabled), ZERO video restart.
        draft.resolution = UiResolutionPreset::P720;
        draft.fps = UiFrameRatePreset::Fps60;
        let live_cmds = plan_live_screenshare_apply_commands(
            &active_plan,
            true,
            &active_cfg.audio_filter,
            &caps,
            &draft,
        );
        assert_eq!(live_cmds.len(), 3);
        assert_eq!(
            live_cmds[0],
            RtcViewCommand::UpdateScreenshareAudioFilter(UiScreenshareAudioFilter {
                mode: UiScreenshareAudioFilterMode::IncludeApps,
                app_ids: vec!["firefox".to_owned()],
            })
        );
        match &live_cmds[1] {
            RtcViewCommand::UpdateScreenshare(video_cfg) => {
                assert_eq!(video_cfg.resolution, UiResolutionPreset::P720);
                assert_eq!(video_cfg.fps, UiFrameRatePreset::Fps60);
                // Keeps include_system_audio equal to active plan so rtc actor does not restart video!
                assert_eq!(
                    video_cfg.include_system_audio,
                    active_plan.config.include_system_audio
                );
            }
            other => panic!("expected live UpdateScreenshare for res/FPS, got {other:?}"),
        }
        assert_eq!(
            live_cmds[2],
            RtcViewCommand::SetScreenshareAudioEnabled { enabled: false }
        );

        // 3. Changing ONLY audio on/off + audio filter emits NO UpdateScreenshare at all.
        let mut audio_only_draft = active_cfg.clone();
        audio_only_draft.include_system_audio = false;
        audio_only_draft.audio_filter = UiScreenshareAudioFilter {
            mode: UiScreenshareAudioFilterMode::IncludeApps,
            app_ids: vec!["spotify".to_owned()],
        };
        let audio_only_cmds = plan_live_screenshare_apply_commands(
            &active_plan,
            true,
            &active_cfg.audio_filter,
            &caps,
            &audio_only_draft,
        );
        assert_eq!(
            audio_only_cmds,
            vec![
                RtcViewCommand::UpdateScreenshareAudioFilter(audio_only_draft.audio_filter.clone()),
                RtcViewCommand::SetScreenshareAudioEnabled { enabled: false },
            ]
        );

        // 4. Changing codec requires a single full UpdateScreenshare restart carrying all staged fields.
        let mut codec_draft = draft.clone();
        codec_draft.codec = UiVideoCodec::Vp9;
        let restart_cmds = plan_live_screenshare_apply_commands(
            &active_plan,
            true,
            &active_cfg.audio_filter,
            &caps,
            &codec_draft,
        );
        assert_eq!(
            restart_cmds,
            vec![RtcViewCommand::UpdateScreenshare(codec_draft)]
        );

        // 5. Verify live footer status copy is concise (fits alongside [Stop Share] + [Apply Changes]).
        let live_action = evaluate_encoder_rack_primary_action(true, true, &active_cfg, &[]);
        assert_eq!(live_action.label, "Apply Changes");
        assert!(live_action.enabled);
        assert_eq!(
            live_action.status_hint,
            "Res, FPS & audio apply live; other changes restart"
        );
    }

    #[test]
    fn dual_app_encoder_rack_wayland_vs_x11_windows_readiness_and_layout_states() {
        use crate::rtc_bridge::UiEncoderCapability;

        let caps = UiHardwareCapabilities {
            encoders: vec![UiEncoderCapability {
                backend: UiEncoderBackend::Software,
                display_name: "CPU Software Fallback".to_owned(),
                gpu_id: None,
                gpu_class: None,
                supported_codecs: vec![UiVideoCodec::H264],
                vram_fps_tradeoff: "CPU".to_owned(),
                is_hardware: false,
                available: true,
            }],
            ..Default::default()
        };

        let wayland_targets = vec![UiCaptureTarget {
            id: "xdg-portal-picker".to_owned(),
            name: "Wayland Portal Picker (Monitor / Window)".to_owned(),
            kind_tag: "PORTAL".to_owned(),
            resolution_label: None,
        }];
        let direct_targets = vec![
            UiCaptureTarget {
                id: "window:100:Firefox".to_owned(),
                name: "Firefox".to_owned(),
                kind_tag: "WINDOW".to_owned(),
                resolution_label: Some("1920x1080".to_owned()),
            },
            UiCaptureTarget {
                id: "window:200:Spotify".to_owned(),
                name: "Spotify".to_owned(),
                kind_tag: "WINDOW".to_owned(),
                resolution_label: Some("1280x720".to_owned()),
            },
            UiCaptureTarget {
                id: "xdg-portal-picker".to_owned(),
                name: "Wayland Portal Picker (Monitor / Window)".to_owned(),
                kind_tag: "PORTAL".to_owned(),
                resolution_label: None,
            },
        ];

        assert_eq!(
            dual_share_source_selection_mode(&[]),
            DualShareSourceSelectionMode::WaylandPortal
        );
        assert_eq!(
            dual_share_source_selection_mode(&wayland_targets),
            DualShareSourceSelectionMode::WaylandPortal
        );
        assert_eq!(
            dual_share_source_selection_mode(&direct_targets),
            DualShareSourceSelectionMode::DirectTargets
        );
        assert_eq!(direct_capture_targets(&direct_targets).len(), 2);

        let mut draft = default_screenshare_draft(None, None);
        set_draft_dual_share_mode(&mut draft, true);

        // Disconnected call disables primary CTA on both platforms.
        let disconnected =
            evaluate_encoder_rack_primary_action(false, false, &draft, &wayland_targets);
        assert!(!disconnected.enabled);
        assert_eq!(disconnected.label, "[SHARE 2 APPS]");

        // Wayland: ready immediately with zero pre-share slot selection required.
        let wayland_ready =
            evaluate_encoder_rack_primary_action(true, false, &draft, &wayland_targets);
        assert!(wayland_ready.enabled);
        assert_eq!(wayland_ready.label, "[SHARE 2 APPS]");
        assert!(
            validate_screenshare_draft_with_targets(&draft, "6500", &caps, &wayland_targets)
                .is_ok()
        );

        // X11 / Windows: disabled when Slot A or Slot B is unselected.
        let direct_missing =
            evaluate_encoder_rack_primary_action(true, false, &draft, &direct_targets);
        assert!(!direct_missing.enabled);
        assert_eq!(direct_missing.label, "[SHARE 2 APPS]");
        assert!(
            validate_screenshare_draft_with_targets(&draft, "6500", &caps, &direct_targets)
                .is_err()
        );

        // X11 / Windows: disabled when Slot A and Slot B point to the same target.
        select_draft_dual_share_slot_target(
            &mut draft,
            UiDualShareSlot::SlotA,
            Some("window:100:Firefox".to_owned()),
            Some("Firefox".to_owned()),
        );
        select_draft_dual_share_slot_target(
            &mut draft,
            UiDualShareSlot::SlotB,
            Some("window:100:Firefox".to_owned()),
            Some("Firefox".to_owned()),
        );
        let direct_same =
            evaluate_encoder_rack_primary_action(true, false, &draft, &direct_targets);
        assert!(!direct_same.enabled);
        assert!(
            validate_screenshare_draft_with_targets(&draft, "6500", &caps, &direct_targets)
                .is_err()
        );

        // X11 / Windows: enabled once two distinct targets are chosen.
        select_draft_dual_share_slot_target(
            &mut draft,
            UiDualShareSlot::SlotB,
            Some("window:200:Spotify".to_owned()),
            Some("Spotify".to_owned()),
        );
        let direct_ok = evaluate_encoder_rack_primary_action(true, false, &draft, &direct_targets);
        assert!(direct_ok.enabled);
        assert_eq!(direct_ok.label, "[SHARE 2 APPS]");
        assert!(
            validate_screenshare_draft_with_targets(&draft, "6500", &caps, &direct_targets).is_ok()
        );

        // Layout state transitions (SideBySide -> TopBottom -> FocusSide -> PiP + corner).
        for layout in [
            UiDualShareLayout::SideBySide,
            UiDualShareLayout::TopBottom,
            UiDualShareLayout::FocusSide,
            UiDualShareLayout::PictureInPicture {
                corner: UiPipCorner::TopRight,
                scale: UiPipScale::Medium,
            },
        ] {
            set_draft_dual_share_layout(&mut draft, layout);
            assert_eq!(draft.dual_share.layout, layout);
            assert_eq!(draft.dual_share.focus_mode, UiDualShareFocusMode::Composite);
        }
        assert!(draft.dual_share.layout.is_pip());
        assert_eq!(draft.dual_share.layout.pip_corner(), UiPipCorner::TopRight);
    }
}
