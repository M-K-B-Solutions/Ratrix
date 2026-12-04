//! Sharp Neo-Brutalist Monochrome MSC4577 Call Soundboard Panel (`0px` corners).
//!
//! Renders inside Layout B's bottom Call Stage rack (`EncoderRackTab::Soundboard`) and as a
//! toggleable docked panel in Layouts A & C, keeping all media/RTC calls behind pure DTOs.

use std::{collections::BTreeMap, sync::Arc};

use gpui::{div, prelude::*, px, AnyElement, Context, Entity, FontWeight, SharedString};
use ratrix_core::{
    validate_shortcode, validate_soundboard_audio_mime, CoreCommand, PackScope,
    ResolvedSoundboardClip, MAX_SOUNDBOARD_UPLOAD_BYTES,
};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    components::{
        mono_slider::{render_mono_slider_bar, MonoSliderConfig},
        text_input::MonoTextInput,
    },
    rtc_bridge::{format_soundboard_volume_percent, RtcViewCommand, UiCallConnectionState},
    shell::RatrixShell,
    style::{
        mono_cta_button, mono_ghost_button, mono_rgb, mono_toggle_button, tactile_hard_shadow,
    },
    timeline_state::format_byte_size,
};

/// Staged local audio clip read & sniffed off-thread prior to MSC4577 upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedSoundboardAudio {
    pub filename: String,
    pub mime_type: String,
    pub bytes: Arc<[u8]>,
}

/// Active playback highlight state for an inverted soundboard pad.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivePadFlash {
    pub generation: u64,
    pub sender_user_id: String,
}

/// Pure testable upload form draft tracking staged audio, inline error, and pending submission.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SoundboardUploadDraft {
    pub upload_open: bool,
    pub staged_file: Option<StagedSoundboardAudio>,
    pub upload_error: Option<String>,
    pub upload_in_flight: bool,
    pub pending_shortcode: Option<String>,
}

impl SoundboardUploadDraft {
    /// Validates a staged file and shortcode and marks an upload in-flight without clearing inputs.
    pub fn validate_and_begin_submit(
        &mut self,
        room_id: &str,
        shortcode_raw: &str,
    ) -> Result<CoreCommand, String> {
        if room_id.trim().is_empty() {
            let err = "Select a room before uploading a soundboard clip.".to_owned();
            self.upload_error = Some(err.clone());
            return Err(err);
        }
        let Some(staged) = self.staged_file.as_ref() else {
            let err = "Choose a WAV, OGG/Opus, FLAC, or MP3 file (<= 2 MiB) first.".to_owned();
            self.upload_error = Some(err.clone());
            return Err(err);
        };
        let shortcode = shortcode_raw.trim().to_owned();
        if let Err(reason) = validate_shortcode(&shortcode) {
            let err = format!("Invalid shortcode: {reason}");
            self.upload_error = Some(err.clone());
            return Err(err);
        }
        if staged.bytes.len() > MAX_SOUNDBOARD_UPLOAD_BYTES {
            let err = format!(
                "Audio file exceeds {} limit ({}).",
                format_byte_size(MAX_SOUNDBOARD_UPLOAD_BYTES as u64),
                format_byte_size(staged.bytes.len() as u64)
            );
            self.upload_error = Some(err.clone());
            return Err(err);
        }
        if let Err(reason) = validate_soundboard_audio_mime(&staged.mime_type) {
            let err = format!("Unsupported audio MIME {}: {reason}", staged.mime_type);
            self.upload_error = Some(err.clone());
            return Err(err);
        }

        self.upload_error = None;
        self.upload_in_flight = true;
        self.pending_shortcode = Some(shortcode.clone());
        Ok(CoreCommand::UploadSoundboardClip {
            target_id: room_id.to_owned(),
            state_key: String::new(),
            pack_display_name: None,
            shortcode,
            body: Some(staged.filename.clone()),
            mime_type: staged.mime_type.clone(),
            duration_ms: None,
            bytes: Arc::clone(&staged.bytes),
        })
    }

    /// Guard #3: records inline error (e.g. `403 M_FORBIDDEN`) while preserving `upload_open` and `staged_file`.
    pub fn record_backend_error(&mut self, message: String) {
        self.upload_in_flight = false;
        self.pending_shortcode = None;
        self.upload_error = Some(message);
    }

    /// Closes & resets the upload form if `pending_shortcode` now exists in the room's resolved clips.
    pub fn reconcile_uploaded(&mut self, clips: &BTreeMap<String, ResolvedSoundboardClip>) -> bool {
        if !self.upload_in_flight {
            return false;
        }
        let Some(ref pending) = self.pending_shortcode else {
            return false;
        };
        if clips.contains_key(pending) {
            self.reset_and_close();
            return true;
        }
        false
    }

    pub fn reset_and_close(&mut self) {
        self.upload_open = false;
        self.staged_file = None;
        self.upload_error = None;
        self.upload_in_flight = false;
        self.pending_shortcode = None;
    }
}

/// Interactive UI state for the soundboard panel owned by `RatrixShell`.
pub struct SoundboardPanelState {
    pub upload: SoundboardUploadDraft,
    pub shortcode_input: Entity<MonoTextInput>,
    pub active_pads: BTreeMap<String, ActivePadFlash>,
    pub next_flash_generation: u64,
}

impl SoundboardPanelState {
    pub fn new(cx: &mut Context<RatrixShell>) -> Self {
        Self {
            upload: SoundboardUploadDraft::default(),
            shortcode_input: cx
                .new(|cx| MonoTextInput::new("shortcode (a-z, 0-9, -, _)", false, true, cx)),
            active_pads: BTreeMap::new(),
            next_flash_generation: 0,
        }
    }
}

/// Sanitizes an arbitrary file stem into a valid default MSC4577 shortcode (`[a-zA-Z0-9-_]`, max 64 chars).
pub fn sanitize_stem_to_shortcode(stem: &str) -> String {
    let mut out = String::with_capacity(stem.len().min(64));
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else if ch.is_whitespace() || ch == '.' {
            out.push('_');
        }
        if out.len() >= 64 {
            break;
        }
    }
    out.trim_matches('_').to_owned()
}

fn scope_badge(scope: &PackScope) -> &'static str {
    match scope {
        PackScope::Room { .. } => "Room",
        PackScope::Space { .. } => "Space",
        PackScope::AccountDirect | PackScope::AccountReferenced { .. } => "Saved",
    }
}

fn format_duration_tag(duration_ms: Option<u64>) -> String {
    match duration_ms {
        Some(ms) if ms >= 1000 => format!("{:.1}s", ms as f64 / 1000.0),
        Some(ms) if ms > 0 => format!("{ms}ms"),
        _ => String::new(),
    }
}

/// Renders the sharp `0px` monochrome MSC4577 soundboard pad grid + master volume + upload panel.
pub fn render_soundboard_panel(
    shell: &RatrixShell,
    compact: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state();
    let rtc = shell.rtc_state();
    let active_room_id = state.active_room_id.clone();
    let resolved = state.resolved_soundboard_for_active_room();
    let is_connected = matches!(rtc.connection, UiCallConnectionState::Connected);
    let clip_count = resolved.clips.len();

    let panel = &shell.soundboard_panel;
    let upload_open = panel.upload.upload_open;
    let upload_in_flight = panel.upload.upload_in_flight;
    let upload_error = panel.upload.upload_error.clone();
    let staged_summary = panel.upload.staged_file.as_ref().map(|f| {
        format!(
            "{} [{} · {}]",
            f.filename,
            f.mime_type,
            format_byte_size(f.bytes.len() as u64)
        )
    });
    let sc_input = panel.shortcode_input.clone();
    let bridge_vol = shell.rtc_bridge();

    let header = div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(spacing::SPACE_2))
        .pb(px(spacing::SPACE_2))
        .border_b_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(SharedString::from(format!("Soundboard ({clip_count})"))),
                )
                .when(!is_connected, |row| {
                    row.child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child("Join call to trigger"),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .w(px(210.0))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child("SFX"),
                        )
                        .child(div().flex_1().child(render_mono_slider_bar(
                            MonoSliderConfig {
                                id: if compact {
                                    "sb-master-vol-compact"
                                } else {
                                    "sb-master-vol-dock"
                                },
                                value: rtc.soundboard_master_volume,
                                min: 0.0,
                                max: 1.0,
                                step: 0.05,
                                segments: 20,
                                unity_fraction: Some(0.8),
                                value_label: format_soundboard_volume_percent(
                                    rtc.soundboard_master_volume,
                                ),
                                unity_label: None,
                                disabled: rtc.deafened,
                            },
                            move |vol, _, _| {
                                bridge_vol.send(RtcViewCommand::SetSoundboardMasterVolume(vol));
                            },
                        ))),
                )
                .child(
                    mono_ghost_button(
                        if compact {
                            "sb-stop-all-compact"
                        } else {
                            "sb-stop-all-dock"
                        },
                        "Stop All",
                    )
                    .on_click(cx.listener(|this, _, _, _| {
                        this.dispatch_rtc(RtcViewCommand::StopAllSoundboard);
                    })),
                )
                .child(
                    mono_toggle_button(
                        if compact {
                            "sb-upload-toggle-compact"
                        } else {
                            "sb-upload-toggle-dock"
                        },
                        if upload_open {
                            "Close Upload"
                        } else {
                            "Upload"
                        },
                        upload_open,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.soundboard_panel.upload.upload_open =
                            !this.soundboard_panel.upload.upload_open;
                        if !this.soundboard_panel.upload.upload_open {
                            this.soundboard_panel.upload.upload_error = None;
                        }
                        cx.notify();
                    })),
                ),
        );

    let upload_box = if upload_open {
        let room_for_save = active_room_id.clone();
        Some(
            div()
                .py(px(spacing::SPACE_2))
                .px(px(spacing::SPACE_2))
                .bg(mono_rgb(palette::BG_BASE))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            mono_ghost_button("sb-choose-file-btn", "Choose File").on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.pick_soundboard_audio_file(cx);
                                }),
                            ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(140.0))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(if staged_summary.is_some() {
                                    palette::TEXT_PRIMARY
                                } else {
                                    palette::TEXT_MUTED
                                }))
                                .child(SharedString::from(staged_summary.unwrap_or_else(|| {
                                    "No file staged (WAV / OGG / Opus / FLAC / MP3, <= 2 MiB)"
                                        .to_owned()
                                }))),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .w(px(80.0))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child("Shortcode"),
                        )
                        .child(div().flex_1().min_w(px(160.0)).child(sc_input))
                        .child(
                            mono_cta_button(
                                "sb-save-clip-btn",
                                if upload_in_flight {
                                    "Uploading..."
                                } else {
                                    "Save Clip"
                                },
                                !upload_in_flight,
                            )
                            .when(!upload_in_flight, |btn| {
                                btn.on_click(cx.listener(move |this, _, _, cx| {
                                    this.submit_soundboard_upload(&room_for_save, cx);
                                }))
                            }),
                        )
                        .child(
                            mono_ghost_button("sb-cancel-upload-btn", "Cancel").on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.soundboard_panel.upload.reset_and_close();
                                    this.soundboard_panel
                                        .shortcode_input
                                        .update(cx, |inp, cx| inp.set_text(String::new(), cx));
                                    cx.notify();
                                }),
                            ),
                        ),
                )
                .when_some(upload_error, |box_el, err| {
                    box_el.child(
                        div()
                            .pl(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::BG_VOID))
                            .border_l_2()
                            .border_color(mono_rgb(palette::BORDER_BRIGHT))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .child(SharedString::from(format!("Error: {err}"))),
                    )
                }),
        )
    } else {
        None
    };

    let pads: Vec<AnyElement> = resolved
        .clips
        .values()
        .map(|clip| {
            let shortcode = clip.entry.shortcode.clone();
            let url = clip.entry.mxc_uri.clone();
            let is_playing = panel.active_pads.contains_key(&shortcode);
            let is_room_owned = matches!(clip.scope, PackScope::Room { .. });
            let dur_tag = format_duration_tag(clip.entry.duration_ms);
            let origin_tag = scope_badge(&clip.scope);
            let meta_line = if dur_tag.is_empty() {
                origin_tag.to_owned()
            } else {
                format!("{origin_tag} · {dur_tag}")
            };

            let sc_for_play = shortcode.clone();
            let url_for_play = url.clone();
            let sc_for_del = shortcode.clone();
            let state_key_for_del = clip.state_key.clone();
            let room_for_del = active_room_id.clone();

            let (bg, fg, border, shadow) = if is_playing {
                (
                    mono_rgb(palette::PURE_WHITE),
                    mono_rgb(palette::INVERT_FG),
                    mono_rgb(palette::PURE_WHITE),
                    Vec::new(),
                )
            } else if is_connected {
                (
                    mono_rgb(palette::BG_BASE),
                    mono_rgb(palette::PURE_WHITE),
                    mono_rgb(palette::BORDER_STRONG),
                    tactile_hard_shadow(palette::BORDER_STRONG),
                )
            } else {
                (
                    mono_rgb(palette::BG_VOID),
                    mono_rgb(palette::TEXT_MUTED),
                    mono_rgb(palette::BORDER_SUBTLE),
                    Vec::new(),
                )
            };

            div()
                .min_w(px(136.0))
                .bg(bg)
                .border_2()
                .border_color(border)
                .shadow(shadow)
                .flex()
                .items_start()
                .child(
                    div()
                        .id(SharedString::from(format!("sb-pad-{shortcode}")))
                        .flex_1()
                        .px(px(spacing::SPACE_2))
                        .py(px(spacing::SPACE_1))
                        .cursor_pointer()
                        .when(is_connected && !is_playing, |el| {
                            el.hover(|s| {
                                s.bg(mono_rgb(palette::BG_HOVER))
                                    .border_color(mono_rgb(palette::PURE_WHITE))
                            })
                        })
                        .when(is_connected, |el| {
                            el.on_click(cx.listener(move |this, _, _, _| {
                                this.dispatch_rtc(RtcViewCommand::PlaySoundboardClip {
                                    url: url_for_play.clone(),
                                    shortcode: sc_for_play.clone(),
                                });
                            }))
                        })
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(fg)
                                .child(SharedString::from(format!(":{}:", shortcode))),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(if is_playing {
                                    mono_rgb(palette::INVERT_FG)
                                } else {
                                    mono_rgb(palette::TEXT_MUTED)
                                })
                                .child(SharedString::from(if is_playing {
                                    "Playing".to_owned()
                                } else {
                                    meta_line
                                })),
                        ),
                )
                .when(is_room_owned && !room_for_del.is_empty(), |pad| {
                    pad.child(
                        div()
                            .id(SharedString::from(format!("sb-del-{sc_for_del}")))
                            .px(px(spacing::SPACE_1))
                            .border_l_1()
                            .border_color(if is_playing {
                                mono_rgb(palette::INVERT_FG)
                            } else {
                                mono_rgb(palette::BORDER_SUBTLE)
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .text_color(if is_playing {
                                mono_rgb(palette::INVERT_FG)
                            } else {
                                mono_rgb(palette::TEXT_MUTED)
                            })
                            .hover(|s| {
                                s.bg(mono_rgb(palette::PURE_WHITE))
                                    .text_color(mono_rgb(palette::INVERT_FG))
                            })
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .child("×"),
                            )
                            .on_click(cx.listener(move |this, _, _, _| {
                                this.dispatch(CoreCommand::RemoveSoundboardClip {
                                    target_id: room_for_del.clone(),
                                    state_key: state_key_for_del.clone(),
                                    shortcode: sc_for_del.clone(),
                                });
                            })),
                    )
                })
                .into_any_element()
        })
        .collect();

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_2))
        .child(header)
        .when_some(upload_box, |col, box_el| col.child(box_el))
        .child(if pads.is_empty() {
            div()
                .py(px(spacing::SPACE_3))
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_XS))
                .text_color(mono_rgb(palette::TEXT_MUTED))
                .child(
                    "No soundboard clips resolved for this room or space. Use Upload to add one.",
                )
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_wrap()
                .gap(px(spacing::SPACE_2))
                .children(pads)
                .into_any_element()
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use ratrix_core::{SoundboardClipEntry, ROOM_SOUNDBOARD_EVENT_TYPE};

    use super::*;

    #[test]
    fn sanitize_stem_normalizes_punctuation_and_truncates() {
        assert_eq!(
            sanitize_stem_to_shortcode("Air Horn.final!"),
            "Air_Horn_final"
        );
        let long = "a".repeat(80);
        assert_eq!(sanitize_stem_to_shortcode(&long).len(), 64);
    }

    #[test]
    fn backend_error_preserves_upload_form_and_staged_audio_guard() {
        let mut draft = SoundboardUploadDraft {
            upload_open: true,
            staged_file: Some(StagedSoundboardAudio {
                filename: "airhorn.wav".to_owned(),
                mime_type: "audio/wav".to_owned(),
                bytes: Arc::from(b"RIFF\x00\x00\x00\x00WAVE".as_slice()),
            }),
            upload_error: None,
            upload_in_flight: false,
            pending_shortcode: None,
        };

        let cmd = draft
            .validate_and_begin_submit("!room:example.org", "airhorn")
            .expect("valid soundboard upload command");
        assert!(draft.upload_in_flight);
        assert!(matches!(
            cmd,
            CoreCommand::UploadSoundboardClip {
                ref shortcode,
                ref mime_type,
                ..
            } if shortcode == "airhorn" && mime_type == "audio/wav"
        ));

        // Simulate 403 M_FORBIDDEN error coming back from homeserver:
        draft.record_backend_error(format!(
            "Failed updating {ROOM_SOUNDBOARD_EVENT_TYPE}: 403 M_FORBIDDEN"
        ));
        assert!(draft.upload_open);
        assert!(!draft.upload_in_flight);
        assert!(draft.staged_file.is_some());
        assert!(draft
            .upload_error
            .as_deref()
            .unwrap_or_default()
            .contains("403 M_FORBIDDEN"));
    }

    #[test]
    fn reconcile_uploaded_closes_only_after_shortcode_lands() {
        let mut draft = SoundboardUploadDraft {
            upload_open: true,
            staged_file: Some(StagedSoundboardAudio {
                filename: "boom.ogg".to_owned(),
                mime_type: "audio/ogg".to_owned(),
                bytes: Arc::from(b"OggS".as_slice()),
            }),
            upload_error: None,
            upload_in_flight: true,
            pending_shortcode: Some("boom".to_owned()),
        };

        let empty_clips = BTreeMap::new();
        assert!(!draft.reconcile_uploaded(&empty_clips));
        assert!(draft.upload_open);

        let mut clips = BTreeMap::new();
        clips.insert(
            "boom".to_owned(),
            ResolvedSoundboardClip {
                entry: SoundboardClipEntry {
                    shortcode: "boom".to_owned(),
                    mxc_uri: "mxc://example.org/boom".to_owned(),
                    body: Some("boom.ogg".to_owned()),
                    mime_type: Some("audio/ogg".to_owned()),
                    size_bytes: Some(4),
                    duration_ms: Some(900),
                },
                scope: PackScope::Room {
                    room_id: "!room:example.org".to_owned(),
                },
                state_key: String::new(),
                pack_name: "DEFAULT SOUNDBOARD".to_owned(),
                overridden: false,
            },
        );
        assert!(draft.reconcile_uploaded(&clips));
        assert!(!draft.upload_open);
        assert!(draft.staged_file.is_none());
        assert!(!draft.upload_in_flight);
    }
}
