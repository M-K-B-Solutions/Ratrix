//! Interactive E2EE Cross-Signing & SAS Emoji/Decimal Verification Modal (`SPEC.md` §4.1).

use gpui::{
    div, prelude::*, px, AnyElement, App, Context, Entity, Focusable, FontWeight, MouseButton,
    SharedString, Window,
};
use ratrix_core::{CoreCommand, SasEmoji, VerificationSession, VerificationStage};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    components::text_input::{InputEvent, MonoTextInput},
    shell::RatrixShell,
    style::{
        modal_scrim_bg, mono_cta_button, mono_e2ee_badge, mono_ghost_button, mono_hairline_h,
        mono_modal_header, mono_rgb, mono_section_overline,
    },
};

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
    let active_verification = state.verification.clone();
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
                .w(px(620.0))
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
                                render_active_verification_flow(ver, cx)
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
    session: &VerificationSession,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let flow_id = session.flow_id.clone();
    let peer_device = session.other_device_id.as_deref().unwrap_or("pending");

    let stage_body: AnyElement = match &session.stage {
        VerificationStage::Requested { initiated_by_us } => {
            let flow_accept = flow_id.clone();
            let flow_cancel = flow_id.clone();
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_3))
                .child(
                    div()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_SM))
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .child(if *initiated_by_us {
                            "Verification request sent. Waiting for peer device to accept SAS..."
                        } else {
                            "Incoming SAS verification request. Accept to derive 7 emojis & 3 decimals."
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .when(!*initiated_by_us, |row| {
                            row.child(
                                mono_cta_button("ver-accept-btn", "Accept SAS", true).on_click(
                                    cx.listener(move |this, _, _, _| {
                                        this.dispatch(CoreCommand::AcceptVerification {
                                            flow_id: flow_accept.clone(),
                                        });
                                    }),
                                ),
                            )
                        })
                        .child(
                            mono_ghost_button("ver-cancel-req-btn", "Cancel").on_click(
                                cx.listener(move |this, _, _, _| {
                                    this.dispatch(CoreCommand::CancelVerification {
                                        flow_id: flow_cancel.clone(),
                                    });
                                }),
                            ),
                        ),
                )
                .into_any_element()
        }
        VerificationStage::Ready => {
            let flow_cancel = flow_id.clone();
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_3))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_SM))
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .child("Ready · Exchanging ephemeral Curve25519 SAS keys..."),
                )
                .child(
                    mono_ghost_button("ver-cancel-ready-btn", "Cancel").on_click(cx.listener(
                        move |this, _, _, _| {
                            this.dispatch(CoreCommand::CancelVerification {
                                flow_id: flow_cancel.clone(),
                            });
                        },
                    )),
                )
                .into_any_element()
        }
        VerificationStage::KeysExchanged { emojis, decimals } => {
            let flow_confirm = flow_id.clone();
            let flow_mismatch = flow_id.clone();
            let flow_cancel = flow_id.clone();

            let emoji_grid: AnyElement = match emojis {
                Some(arr) => render_sas_emoji_grid(arr),
                None => div()
                    .py(px(spacing::SPACE_2))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                    .child("Emoji SAS not negotiated — verify the 3 decimal numbers below.")
                    .into_any_element(),
            };

            let decimal_line = format!(
                "{:04}   -   {:04}   -   {:04}",
                decimals.0, decimals.1, decimals.2
            );

            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_3))
                .child(
                    div()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_SM))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child("Compare all 7 SAS emojis and 3 decimal numbers on both devices before confirming:"),
                )
                .child(emoji_grid)
                .child(
                    div()
                        .p(px(spacing::SPACE_3))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_STRONG))
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .child(mono_section_overline("SAS Decimal Code"))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_LG))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child(SharedString::from(decimal_line)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            mono_ghost_button("ver-cancel-sas-btn", "Cancel").on_click(
                                cx.listener(move |this, _, _, _| {
                                    this.dispatch(CoreCommand::CancelVerification {
                                        flow_id: flow_cancel.clone(),
                                    });
                                }),
                            ),
                        )
                        .child(
                            mono_ghost_button("ver-mismatch-sas-btn", "Mismatch").on_click(
                                cx.listener(move |this, _, _, _| {
                                    this.dispatch(CoreCommand::MismatchSas {
                                        flow_id: flow_mismatch.clone(),
                                    });
                                }),
                            ),
                        )
                        .child(
                            mono_cta_button("ver-confirm-sas-btn", "Confirm Match", true).on_click(
                                cx.listener(move |this, _, _, _| {
                                    this.dispatch(CoreCommand::ConfirmSas {
                                        flow_id: flow_confirm.clone(),
                                    });
                                }),
                            ),
                        ),
                )
                .into_any_element()
        }
        VerificationStage::ConfirmedWaitingPeer => {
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
                        .child("Confirmed locally · Waiting for peer to confirm match..."),
                )
                .child(
                    mono_ghost_button("ver-cancel-wait-btn", "Cancel").on_click(cx.listener(
                        move |this, _, _, _| {
                            this.dispatch(CoreCommand::CancelVerification {
                                flow_id: flow_cancel.clone(),
                            });
                        },
                    )),
                )
                .into_any_element()
        }
        VerificationStage::Done => div()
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
                    .child("Verified · Cross-signing and device trust established."),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        mono_ghost_button("ver-done-new-btn", "Verify Another").on_click(
                            cx.listener(|this, _, _, cx| {
                                this.verification_form.force_new_flow = true;
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        mono_cta_button("ver-done-close-btn", "Close", true).on_click(cx.listener(
                            |this, _, window, cx| {
                                this.close_modal(window, cx);
                            },
                        )),
                    ),
            )
            .into_any_element(),
        VerificationStage::Cancelled { reason } => div()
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
                    .child(SharedString::from(format!("Cancelled: {reason}"))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        mono_ghost_button("ver-cancelled-new-btn", "Start New").on_click(
                            cx.listener(|this, _, _, cx| {
                                this.verification_form.force_new_flow = true;
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        mono_ghost_button("ver-cancelled-close-btn", "Close").on_click(
                            cx.listener(|this, _, window, cx| {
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
                .flex()
                .items_center()
                .justify_between()
                .child(mono_section_overline("Active SAS Verification"))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child(SharedString::from(format!(
                            "Peer: {} ({peer_device})",
                            session.other_user_id
                        ))),
                ),
        )
        .child(stage_body)
        .into_any_element()
}

fn render_sas_emoji_grid(emojis: &[SasEmoji; 7]) -> AnyElement {
    let tiles: Vec<AnyElement> = emojis
        .iter()
        .enumerate()
        .map(|(idx, em)| {
            div()
                .w(px(74.0))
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
                        .child(SharedString::from(em.description.clone())),
                )
                .into_any_element()
        })
        .collect();

    div()
        .flex()
        .flex_wrap()
        .gap(px(spacing::SPACE_1))
        .justify_between()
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
                                mono_ghost_button("ver-resume-flow-btn", "View Last Flow")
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
