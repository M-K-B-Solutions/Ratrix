//! Interactive E2EE Cross-Signing & SAS Emoji/Decimal Verification Modal (`SPEC.md` §4.1).

use gpui::{
    div, prelude::*, px, AnyElement, App, Context, Entity, Focusable, FontWeight, MouseButton,
    SharedString, Window,
};
use ratrix_core::{
    ActiveVerificationState, CoreCommand, SasEmoji, VerificationPhase, VerificationSession,
    VerificationStage,
};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    components::text_input::{InputEvent, MonoTextInput},
    shell::RatrixShell,
    style::{
        modal_scrim_bg, mono_cta_button, mono_e2ee_badge, mono_ghost_button, mono_hairline_h,
        mono_modal_header, mono_rgb, mono_section_overline,
    },
};

/// Formats 3 SAS decimal numbers into fixed 4-digit tabular monospace groups.
#[inline]
pub fn format_sas_decimals(decimals: [u16; 3]) -> String {
    format!("{:04}  {:04}  {:04}", decimals[0], decimals[1], decimals[2])
}

/// Returns the header title distinguishing self-verification from peer user verification.
#[inline]
pub const fn verification_flow_title(is_self_verification: bool) -> &'static str {
    if is_self_verification {
        "SELF-VERIFICATION"
    } else {
        "USER VERIFICATION"
    }
}

/// Derives `initiated_by_us` for `active` from the companion legacy `VerificationSession` snapshot.
pub fn verification_initiated_by_us(
    active: &ActiveVerificationState,
    legacy: Option<&VerificationSession>,
) -> bool {
    legacy.is_some_and(|session| {
        session.flow_id == active.flow_id
            && matches!(
                session.stage,
                VerificationStage::Requested {
                    initiated_by_us: true
                }
            )
    })
}

/// Action kinds surfaced by [`VerificationPhaseUiSpec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerificationAction {
    AcceptVerification,
    StartSas,
    ConfirmSasMatch,
    CancelVerification,
    Close,
}

/// Pure UI specification derived from [`VerificationPhase`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationPhaseUiSpec {
    pub status_badge: &'static str,
    pub status_message: String,
    pub primary_action: Option<VerificationAction>,
    pub secondary_action: Option<VerificationAction>,
    pub show_sas_payload: bool,
    pub is_terminal: bool,
}

/// Maps a [`VerificationPhase`] + direction flag to deterministic monochrome labels and actions.
pub fn map_verification_phase_ui(
    phase: &VerificationPhase,
    initiated_by_us: bool,
) -> VerificationPhaseUiSpec {
    match phase {
        VerificationPhase::Requested => {
            if initiated_by_us {
                VerificationPhaseUiSpec {
                    status_badge: "[REQUESTED]",
                    status_message: "WAITING FOR OTHER DEVICE TO ACCEPT...".to_owned(),
                    primary_action: None,
                    secondary_action: Some(VerificationAction::CancelVerification),
                    show_sas_payload: false,
                    is_terminal: false,
                }
            } else {
                VerificationPhaseUiSpec {
                    status_badge: "[INCOMING REQUEST]",
                    status_message:
                        "INCOMING VERIFICATION REQUEST — ACCEPT TO BEGIN SAS VERIFICATION."
                            .to_owned(),
                    primary_action: Some(VerificationAction::AcceptVerification),
                    secondary_action: Some(VerificationAction::CancelVerification),
                    show_sas_payload: false,
                    is_terminal: false,
                }
            }
        }
        VerificationPhase::Ready => VerificationPhaseUiSpec {
            status_badge: "[READY]",
            status_message: "STARTING SAS VERIFICATION...".to_owned(),
            primary_action: Some(VerificationAction::StartSas),
            secondary_action: Some(VerificationAction::CancelVerification),
            show_sas_payload: false,
            is_terminal: false,
        },
        VerificationPhase::Started => VerificationPhaseUiSpec {
            status_badge: "[COMPARE SAS]",
            status_message:
                "COMPARE ALL 7 EMOJIS AND 3 DECIMAL CODES ON BOTH DEVICES BEFORE CONFIRMING:"
                    .to_owned(),
            primary_action: Some(VerificationAction::ConfirmSasMatch),
            secondary_action: Some(VerificationAction::CancelVerification),
            show_sas_payload: true,
            is_terminal: false,
        },
        VerificationPhase::Confirmed => VerificationPhaseUiSpec {
            status_badge: "[CONFIRMED]",
            status_message: "CONFIRMED — WAITING FOR OTHER DEVICE...".to_owned(),
            primary_action: None,
            secondary_action: Some(VerificationAction::CancelVerification),
            show_sas_payload: false,
            is_terminal: false,
        },
        VerificationPhase::Done => VerificationPhaseUiSpec {
            status_badge: "[VERIFIED]",
            status_message: "VERIFIED — CROSS-SIGNING AND DEVICE TRUST ESTABLISHED.".to_owned(),
            primary_action: Some(VerificationAction::Close),
            secondary_action: None,
            show_sas_payload: false,
            is_terminal: true,
        },
        VerificationPhase::Cancelled { reason } => {
            let trimmed = reason.trim();
            let status_message = if trimmed.is_empty() {
                "CANCELLED".to_owned()
            } else {
                format!("CANCELLED — {trimmed}")
            };
            VerificationPhaseUiSpec {
                status_badge: "[CANCELLED]",
                status_message,
                primary_action: Some(VerificationAction::Close),
                secondary_action: None,
                show_sas_payload: false,
                is_terminal: true,
            }
        }
    }
}

/// Returns `true` when an active non-terminal verification should surface the top banner.
#[inline]
pub fn should_show_verification_banner(
    is_logged_in: bool,
    active: Option<&ActiveVerificationState>,
    modal_open: bool,
) -> bool {
    if !is_logged_in || modal_open {
        return false;
    }
    let Some(ver) = active else {
        return false;
    };
    !matches!(
        ver.phase,
        VerificationPhase::Done | VerificationPhase::Cancelled { .. }
    )
}

/// State for initiating cross-signing bootstrap or new SAS verification sessions.
pub struct VerificationFormState {
    pub bootstrap_password_input: Entity<MonoTextInput>,
    pub target_user_input: Entity<MonoTextInput>,
    pub target_device_input: Entity<MonoTextInput>,
    pub force_new_flow: bool,
}

impl VerificationFormState {
    pub fn new(cx: &mut Context<RatrixShell>) -> Self {
        Self {
            bootstrap_password_input: cx
                .new(|cx| MonoTextInput::new("Account password (if required)", true, true, cx)),
            target_user_input: cx.new(|cx| {
                MonoTextInput::new("@peer:matrix.org or @self:matrix.org", false, true, cx)
            }),
            target_device_input: cx
                .new(|cx| MonoTextInput::new("Specific device ID (optional)", false, true, cx)),
            force_new_flow: false,
        }
    }

    pub fn focus_initial(&self, window: &mut Window, cx: &mut App) {
        let handle = self.target_user_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    pub fn handle_field_event(
        &mut self,
        idx: usize,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<RatrixShell>,
    ) -> bool {
        match event {
            InputEvent::TabNext => {
                let next = (idx + 1) % 3;
                self.focus_by_index(next, window, cx);
                false
            }
            InputEvent::TabPrev => {
                let prev = (idx + 2) % 3;
                self.focus_by_index(prev, window, cx);
                false
            }
            InputEvent::Submit => true,
            _ => false,
        }
    }

    fn focus_by_index(&self, idx: usize, window: &mut Window, cx: &mut App) {
        let handle = match idx {
            0 => self.bootstrap_password_input.read(cx).focus_handle(cx),
            1 => self.target_user_input.read(cx).focus_handle(cx),
            _ => self.target_device_input.read(cx).focus_handle(cx),
        };
        window.focus(&handle, cx);
    }
}

pub fn render_verification_modal(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let state = shell.state();
    let session_meta = state.auth.session().cloned();
    let active_room_enc = state
        .active_room()
        .map(|r| (r.name.clone(), r.is_encrypted));
    let e2ee_state = state.e2ee;
    let active_verification = state.active_verification.clone();
    let legacy_verification = state.verification.clone();
    let show_active_flow = active_verification.is_some() && !shell.verification_form.force_new_flow;

    div()
        .id("verification-modal-backdrop")
        .occlude()
        .absolute()
        .inset_0()
        .bg(modal_scrim_bg())
        .flex()
        .items_center()
        .justify_center()
        .p(px(spacing::SPACE_6))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                this.close_modal(window, cx);
            }),
        )
        .child(
            div()
                .id("verification-modal-panel")
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .w(px(740.0))
                .max_w_full()
                .max_h_full()
                .overflow_y_scroll()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .flex_col()
                // Header
                .child(mono_modal_header(
                    "Device Verification & Security",
                    "ver-close-btn",
                    cx.listener(|this, _, window, cx| {
                        this.close_modal(window, cx);
                    }),
                ))
                // Body
                .child(
                    div()
                        .p(px(spacing::SPACE_4))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_4))
                        // Honest session & active room E2EE telemetry
                        .child(render_e2ee_telemetry_block(
                            session_meta.as_ref(),
                            active_room_enc,
                            e2ee_state,
                            state.session_verified,
                        ))
                        // Either active SAS flow OR initiation/bootstrap controls
                        .child(
                            if let Some(ver) =
                                active_verification.as_ref().filter(|_| show_active_flow)
                            {
                                let initiated_by_us =
                                    verification_initiated_by_us(ver, legacy_verification.as_ref());
                                render_active_verification_flow(ver, initiated_by_us, cx)
                            } else {
                                render_verification_controls(
                                    shell,
                                    session_meta.as_ref().is_some_and(|m| m.cross_signing_ready),
                                    active_verification.is_some(),
                                    cx,
                                )
                            },
                        ),
                ),
        )
        .into_any_element()
}

fn render_e2ee_telemetry_block(
    meta: Option<&ratrix_core::SessionMeta>,
    active_room: Option<(String, bool)>,
    e2ee: ratrix_core::E2eeBannerState,
    session_verified: bool,
) -> AnyElement {
    let (user_id, device_id, cross_signing_tag) = match meta {
        Some(m) => (
            m.user_id.as_str(),
            m.device_id.as_str(),
            if m.cross_signing_ready {
                "Cross-Signing Ready"
            } else {
                "Cross-Signing Missing"
            },
        ),
        None => ("@offline", "---", "Cross-Signing Offline"),
    };

    let room_enc_desc = match active_room {
        Some((name, true)) => format!("#{name} · Encrypted (Megolm)"),
        Some((name, false)) => format!("#{name} · Unencrypted Plaintext"),
        None => "No room selected".to_owned(),
    };

    let trust_desc = if session_verified {
        "Own Device Trusted"
    } else {
        "Own Device Unverified"
    };

    div()
        .pb(px(spacing::SPACE_3))
        .border_b_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_1))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(mono_section_overline("Session E2EE Telemetry"))
                .child(mono_e2ee_badge(e2ee)),
        )
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_XS))
                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                .child(SharedString::from(format!(
                    "Identity: {user_id} · Device: {device_id}"
                ))),
        )
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_XS))
                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                .child(SharedString::from(format!(
                    "{cross_signing_tag} · {trust_desc}"
                ))),
        )
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_XS))
                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                .child(SharedString::from(format!("Room: {room_enc_desc}"))),
        )
        .into_any_element()
}

fn render_active_verification_flow(
    active: &ActiveVerificationState,
    initiated_by_us: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let flow_id = active.flow_id.clone();
    let flow_title = verification_flow_title(active.is_self_verification);
    let spec = map_verification_phase_ui(&active.phase, initiated_by_us);
    let peer_line = match active.other_device_id.as_deref().filter(|d| !d.is_empty()) {
        Some(device_id) => format!("{} · {}", active.other_user_id, device_id),
        None => active.other_user_id.clone(),
    };

    let stage_body: AnyElement = match &active.phase {
        VerificationPhase::Requested => {
            let flow_accept = flow_id.clone();
            let flow_cancel = flow_id.clone();
            let cancel_label = if initiated_by_us {
                "[CANCEL]"
            } else {
                "[DECLINE]"
            };
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_3))
                .child(
                    div()
                        .p(px(spacing::SPACE_3))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_SM))
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .child(SharedString::from(spec.status_message)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            mono_ghost_button("ver-cancel-req-btn", cancel_label).on_click(
                                cx.listener(move |this, _, _, _| {
                                    this.dispatch(CoreCommand::CancelVerification {
                                        flow_id: flow_cancel.clone(),
                                    });
                                }),
                            ),
                        )
                        .when(!initiated_by_us, |row| {
                            row.child(
                                mono_cta_button("ver-accept-btn", "[ACCEPT VERIFICATION]", true)
                                    .on_click(cx.listener(move |this, _, _, _| {
                                        this.dispatch(CoreCommand::AcceptVerification {
                                            flow_id: flow_accept.clone(),
                                        });
                                    })),
                            )
                        }),
                )
                .into_any_element()
        }
        VerificationPhase::Ready => {
            let flow_start = flow_id.clone();
            let flow_cancel = flow_id.clone();
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_3))
                .child(
                    div()
                        .p(px(spacing::SPACE_3))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_SM))
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .child(SharedString::from(spec.status_message)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            mono_ghost_button("ver-cancel-ready-btn", "[CANCEL]").on_click(
                                cx.listener(move |this, _, _, _| {
                                    this.dispatch(CoreCommand::CancelVerification {
                                        flow_id: flow_cancel.clone(),
                                    });
                                }),
                            ),
                        )
                        .child(
                            mono_cta_button("ver-start-sas-ready-btn", "[START SAS]", true)
                                .on_click(cx.listener(move |this, _, _, _| {
                                    this.dispatch(CoreCommand::AcceptVerification {
                                        flow_id: flow_start.clone(),
                                    });
                                })),
                        ),
                )
                .into_any_element()
        }
        VerificationPhase::Started => {
            let flow_confirm = flow_id.clone();
            let flow_cancel = flow_id.clone();

            let emoji_grid: AnyElement = if active.emojis.is_empty() {
                div()
                    .p(px(spacing::SPACE_3))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                    .child("EMOJI SAS NOT NEGOTIATED — VERIFY THE DECIMAL CODES.")
                    .into_any_element()
            } else {
                render_sas_emoji_grid(&active.emojis)
            };

            let decimal_text = active
                .decimals
                .map(format_sas_decimals)
                .unwrap_or_else(|| "UNAVAILABLE".to_owned());

            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_3))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child(SharedString::from(spec.status_message)),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_stretch()
                        .gap(px(spacing::SPACE_3))
                        .child(div().flex_1().min_w_0().child(emoji_grid))
                        .child(
                            div()
                                .w(px(220.0))
                                .flex_shrink_0()
                                .p(px(spacing::SPACE_3))
                                .bg(mono_rgb(palette::BG_BASE))
                                .border_1()
                                .border_color(mono_rgb(palette::BORDER_STRONG))
                                .flex()
                                .flex_col()
                                .items_center()
                                .justify_center()
                                .gap(px(spacing::SPACE_2))
                                .child(mono_section_overline("DECIMAL CODE"))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_LG))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .whitespace_nowrap()
                                        .child(SharedString::from(decimal_text)),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            mono_ghost_button("ver-cancel-sas-btn", "[MISMATCH / CANCEL]")
                                .on_click(cx.listener(move |this, _, _, _| {
                                    this.dispatch(CoreCommand::CancelVerification {
                                        flow_id: flow_cancel.clone(),
                                    });
                                })),
                        )
                        .child(
                            mono_cta_button("ver-confirm-sas-btn", "[THEY MATCH]", true).on_click(
                                cx.listener(move |this, _, _, _| {
                                    this.dispatch(CoreCommand::ConfirmSasMatch {
                                        flow_id: flow_confirm.clone(),
                                    });
                                }),
                            ),
                        ),
                )
                .into_any_element()
        }
        VerificationPhase::Confirmed => {
            let flow_cancel = flow_id.clone();
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_3))
                .child(
                    div()
                        .pl(px(spacing::SPACE_3))
                        .py(px(spacing::SPACE_2))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_l_2()
                        .border_color(mono_rgb(palette::BORDER_BRIGHT))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_SM))
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(SharedString::from(spec.status_message)),
                )
                .child(div().flex().justify_end().child(
                    mono_ghost_button("ver-cancel-wait-btn", "[CANCEL]").on_click(cx.listener(
                        move |this, _, _, _| {
                            this.dispatch(CoreCommand::CancelVerification {
                                flow_id: flow_cancel.clone(),
                            });
                        },
                    )),
                ))
                .into_any_element()
        }
        VerificationPhase::Done => div()
            .flex()
            .flex_col()
            .gap(px(spacing::SPACE_3))
            .child(
                div()
                    .p(px(spacing::SPACE_3))
                    .bg(mono_rgb(palette::PURE_WHITE))
                    .text_color(mono_rgb(palette::INVERT_FG))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_SM))
                    .font_weight(FontWeight::BOLD)
                    .child(SharedString::from(spec.status_message)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        mono_ghost_button("ver-done-new-btn", "[VERIFY ANOTHER]").on_click(
                            cx.listener(|this, _, _, cx| {
                                this.verification_form.force_new_flow = true;
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        mono_cta_button("ver-done-close-btn", "[CLOSE]", true).on_click(
                            cx.listener(|this, _, window, cx| {
                                this.dispatch(CoreCommand::ClearActiveVerification);
                                this.close_modal(window, cx);
                            }),
                        ),
                    ),
            )
            .into_any_element(),
        VerificationPhase::Cancelled { .. } => div()
            .flex()
            .flex_col()
            .gap(px(spacing::SPACE_3))
            .child(
                div()
                    .pl(px(spacing::SPACE_3))
                    .pr(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_2))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_l_2()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_SM))
                    .text_color(mono_rgb(palette::PURE_WHITE))
                    .child(SharedString::from(spec.status_message)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        mono_ghost_button("ver-cancelled-new-btn", "[START NEW]").on_click(
                            cx.listener(|this, _, _, cx| {
                                this.verification_form.force_new_flow = true;
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        mono_cta_button("ver-cancelled-close-btn", "[CLOSE]", true).on_click(
                            cx.listener(|this, _, window, cx| {
                                this.dispatch(CoreCommand::ClearActiveVerification);
                                this.close_modal(window, cx);
                            }),
                        ),
                    ),
            )
            .into_any_element(),
    };

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_3))
        .child(
            div()
                .p(px(spacing::SPACE_2))
                .bg(mono_rgb(palette::BG_BASE))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_MICRO))
                                .bg(mono_rgb(palette::PURE_WHITE))
                                .text_color(mono_rgb(palette::INVERT_FG))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .child(flow_title),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child(spec.status_badge),
                        ),
                )
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .child(SharedString::from(peer_line)),
                )
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child(SharedString::from(format!("FLOW: {flow_id}"))),
                ),
        )
        .child(stage_body)
        .into_any_element()
}

fn render_sas_emoji_grid(emojis: &[SasEmoji]) -> AnyElement {
    let tiles: Vec<AnyElement> = emojis
        .iter()
        .enumerate()
        .map(|(idx, em)| {
            div()
                .w(px(108.0))
                .py(px(spacing::SPACE_2))
                .px(px(spacing::SPACE_1))
                .bg(mono_rgb(palette::BG_BASE))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child(SharedString::from(format!("#{}", idx + 1))),
                )
                .child(
                    div()
                        .text_size(px(22.0))
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(SharedString::from(em.symbol.clone())),
                )
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .overflow_hidden()
                        .child(SharedString::from(em.description.to_uppercase())),
                )
                .into_any_element()
        })
        .collect();

    div()
        .flex()
        .flex_wrap()
        .gap(px(spacing::SPACE_1))
        .children(tiles)
        .into_any_element()
}

fn render_verification_controls(
    shell: &RatrixShell,
    cross_signing_ready: bool,
    has_previous_flow: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let form = &shell.verification_form;

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_3))
        .when(!cross_signing_ready, |col| {
            col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_2))
                    .child(mono_section_overline("Initialize Device Security"))
                    .child(form.bootstrap_password_input.clone())
                    .child(
                        div().flex().justify_end().child(
                            mono_ghost_button("ver-bootstrap-btn", "Initialize Device Security")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let raw = this
                                        .verification_form
                                        .bootstrap_password_input
                                        .read(cx)
                                        .text()
                                        .to_owned();
                                    let password = if raw.is_empty() {
                                        None
                                    } else {
                                        Some(ratrix_core::SecretString::new(raw))
                                    };
                                    this.dispatch(CoreCommand::BootstrapCrossSigning { password });
                                })),
                        ),
                    ),
            )
            .child(mono_hairline_h())
        })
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
                        .child(mono_section_overline("Start SAS Verification"))
                        .when(has_previous_flow, |hdr| {
                            hdr.child(
                                mono_ghost_button("ver-resume-flow-btn", "View Active Flow")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.verification_form.force_new_flow = false;
                                        cx.notify();
                                    })),
                            )
                        }),
                )
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child("Target Matrix User ID"),
                )
                .child(form.target_user_input.clone())
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child("Device ID (Optional)"),
                )
                .child(form.target_device_input.clone())
                .child(div().flex().justify_end().pt(px(spacing::SPACE_1)).child(
                    mono_cta_button("ver-start-sas-btn", "Start SAS Verification", true).on_click(
                        cx.listener(|this, _, _, cx| {
                            this.submit_start_verification(cx);
                        }),
                    ),
                )),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_active(phase: VerificationPhase, is_self: bool) -> ActiveVerificationState {
        ActiveVerificationState {
            flow_id: "flow-123".to_owned(),
            other_user_id: "@peer:example.org".to_owned(),
            other_device_id: Some("DEVABC".to_owned()),
            is_self_verification: is_self,
            phase,
            emojis: Vec::new(),
            decimals: None,
        }
    }

    #[test]
    fn format_sas_decimals_zero_pads_and_separates_with_double_spaces() {
        assert_eq!(format_sas_decimals([1234, 5678, 901]), "1234  5678  0901");
        assert_eq!(format_sas_decimals([0, 42, 9999]), "0000  0042  9999");
    }

    #[test]
    fn verification_flow_title_and_direction_helpers_match_contract() {
        assert_eq!(verification_flow_title(true), "SELF-VERIFICATION");
        assert_eq!(verification_flow_title(false), "USER VERIFICATION");

        let active = sample_active(VerificationPhase::Requested, false);
        let outgoing = active.to_verification_session(true);
        let incoming = active.to_verification_session(false);
        assert!(verification_initiated_by_us(&active, Some(&outgoing)));
        assert!(!verification_initiated_by_us(&active, Some(&incoming)));
        assert!(!verification_initiated_by_us(&active, None));
    }

    #[test]
    fn map_verification_phase_ui_covers_all_variants() {
        let req_in = map_verification_phase_ui(&VerificationPhase::Requested, false);
        assert_eq!(req_in.status_badge, "[INCOMING REQUEST]");
        assert_eq!(
            req_in.primary_action,
            Some(VerificationAction::AcceptVerification)
        );
        assert_eq!(
            req_in.secondary_action,
            Some(VerificationAction::CancelVerification)
        );
        assert!(!req_in.show_sas_payload);
        assert!(!req_in.is_terminal);

        let req_out = map_verification_phase_ui(&VerificationPhase::Requested, true);
        assert_eq!(req_out.status_badge, "[REQUESTED]");
        assert_eq!(
            req_out.status_message,
            "WAITING FOR OTHER DEVICE TO ACCEPT..."
        );
        assert_eq!(req_out.primary_action, None);
        assert_eq!(
            req_out.secondary_action,
            Some(VerificationAction::CancelVerification)
        );

        let ready = map_verification_phase_ui(&VerificationPhase::Ready, true);
        assert_eq!(ready.status_badge, "[READY]");
        assert_eq!(ready.status_message, "STARTING SAS VERIFICATION...");
        assert_eq!(ready.primary_action, Some(VerificationAction::StartSas));
        assert_eq!(
            ready.secondary_action,
            Some(VerificationAction::CancelVerification)
        );

        let started = map_verification_phase_ui(&VerificationPhase::Started, false);
        assert_eq!(started.status_badge, "[COMPARE SAS]");
        assert_eq!(
            started.primary_action,
            Some(VerificationAction::ConfirmSasMatch)
        );
        assert_eq!(
            started.secondary_action,
            Some(VerificationAction::CancelVerification)
        );
        assert!(started.show_sas_payload);
        assert!(!started.is_terminal);

        let confirmed = map_verification_phase_ui(&VerificationPhase::Confirmed, false);
        assert_eq!(confirmed.status_badge, "[CONFIRMED]");
        assert_eq!(
            confirmed.status_message,
            "CONFIRMED — WAITING FOR OTHER DEVICE..."
        );
        assert_eq!(confirmed.primary_action, None);
        assert_eq!(
            confirmed.secondary_action,
            Some(VerificationAction::CancelVerification)
        );

        let done = map_verification_phase_ui(&VerificationPhase::Done, true);
        assert_eq!(done.status_badge, "[VERIFIED]");
        assert_eq!(done.primary_action, Some(VerificationAction::Close));
        assert_eq!(done.secondary_action, None);
        assert!(done.is_terminal);

        let cancelled_reason = map_verification_phase_ui(
            &VerificationPhase::Cancelled {
                reason: "mismatched".to_owned(),
            },
            false,
        );
        assert_eq!(cancelled_reason.status_badge, "[CANCELLED]");
        assert_eq!(cancelled_reason.status_message, "CANCELLED — mismatched");
        assert_eq!(
            cancelled_reason.primary_action,
            Some(VerificationAction::Close)
        );
        assert!(cancelled_reason.is_terminal);

        let cancelled_empty = map_verification_phase_ui(
            &VerificationPhase::Cancelled {
                reason: "  ".to_owned(),
            },
            false,
        );
        assert_eq!(cancelled_empty.status_message, "CANCELLED");
    }

    #[test]
    fn should_show_verification_banner_only_when_logged_in_non_terminal_and_modal_closed() {
        let req = sample_active(VerificationPhase::Requested, false);
        let done = sample_active(VerificationPhase::Done, true);
        let cancelled = sample_active(
            VerificationPhase::Cancelled {
                reason: "timeout".to_owned(),
            },
            false,
        );

        assert!(!should_show_verification_banner(false, Some(&req), false));
        assert!(!should_show_verification_banner(true, None, false));
        assert!(!should_show_verification_banner(true, Some(&req), true));
        assert!(should_show_verification_banner(true, Some(&req), false));
        assert!(!should_show_verification_banner(true, Some(&done), false));
        assert!(!should_show_verification_banner(
            true,
            Some(&cancelled),
            false
        ));
    }
}
