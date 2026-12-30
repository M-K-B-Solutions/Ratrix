//! Settings → Keybindings tab (`v0.5.0` M3 Slice 3A).
//!
//! 100% passive when closed (zero timers, zero runtime probes). Renders grouped
//! action rows (`Voice & Call`, `Video & Stream`, `Navigation`) with sharp `0px`
//! monochrome styling, live `[RECORD]` / `[PRESS KEYS...]` capture, inline
//! duplicate-chord conflict resolution, single-action `[CLEAR]`, and `[RESET DEFAULTS]`.

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, MouseButton, SharedString};
use ratrix_theme::{palette, semantic, spacing, typography};

use crate::{
    keybindings::{GlobalHotkeysStatusTone, KeybindAction, KeybindGroup},
    shell::RatrixShell,
    style::{
        mono_cta_button, mono_ghost_button, mono_hairline_h, mono_rgb, mono_section_overline,
        mono_toggle_button, semantic_rgb,
    },
};

pub(super) const fn row_stacks_controls_below(action: KeybindAction) -> bool {
    matches!(action, KeybindAction::ToggleScreenshare)
}

pub(super) fn render_keybindings_tab(
    shell: &RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let recording_action = shell.keybind_recorder.recording_action;
    let pending_conflict = shell.keybind_recorder.pending_conflict.clone();
    let status_notice = shell.keybind_recorder.status_notice.clone();
    let global_status = &shell.rtc_state().global_hotkeys_status;
    let global_status_view = global_status.project();

    let groups: Vec<AnyElement> = KeybindGroup::ALL
        .into_iter()
        .map(|group| {
            let rows: Vec<AnyElement> = KeybindAction::for_group(group)
                .into_iter()
                .map(|action| {
                    let is_recording = recording_action == Some(action);
                    let bound_chord = shell.keybindings.get(action);
                    let is_bound = bound_chord.is_some();
                    let is_global_eligible = action.is_global_eligible();
                    let is_global_enabled = shell.keybindings.is_global_enabled(action);
                    let is_global_conflicted = global_status.is_action_conflicted(action);
                    let portal_trigger =
                        global_status.portal_trigger_for(action).map(str::to_owned);
                    let stack_controls_below = row_stacks_controls_below(action);
                    let badge_text = if is_recording {
                        "[PRESS KEYS...]".to_owned()
                    } else {
                        shell.keybindings.badge_for(action)
                    };
                    let row_id = SharedString::from(format!("settings-kb-row-{action:?}"));
                    let global_id = SharedString::from(format!("settings-kb-global-{action:?}"));
                    let record_id = SharedString::from(format!("settings-kb-rec-{action:?}"));
                    let clear_id = SharedString::from(format!("settings-kb-clr-{action:?}"));

                    let info = div()
                        .when(stack_controls_below, |el| el.w_full())
                        .when(!stack_controls_below, |el| el.flex_1().min_w_0())
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .flex_wrap()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .child(action.label()),
                                )
                                .when_some(portal_trigger, |hdr, trig| {
                                    hdr.child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .text_color(semantic_rgb(semantic::OK_FG))
                                            .child(SharedString::from(format!("PORTAL: {trig}"))),
                                    )
                                })
                                .when(is_global_conflicted, |hdr| {
                                    hdr.child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(semantic_rgb(semantic::WARN_FG))
                                            .child("[CONFLICT]"),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .w_full()
                                .font_family(typography::FONT_UI_SANS)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(action.description()),
                        );

                    let controls = div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .when(stack_controls_below, |el| el.w_full().flex_wrap())
                        .when(!stack_controls_below, |el| el.flex_shrink_0())
                        .when(action == KeybindAction::ToggleScreenshare, |controls| {
                            controls.child(
                                mono_ghost_button(
                                    "settings-kb-configure-quick-share",
                                    "[CONFIGURE QUICK SHARE]",
                                )
                                .flex_shrink_0()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.open_quick_share_config_modal(cx);
                                    },
                                )),
                            )
                        })
                        .when(is_global_eligible, |controls| {
                            controls.child(
                                mono_toggle_button(
                                    global_id,
                                    if is_global_enabled {
                                        "[GLOBAL: ON]"
                                    } else {
                                        "[GLOBAL]"
                                    },
                                    is_global_enabled,
                                )
                                .flex_shrink_0()
                                .when(is_global_conflicted, |btn| {
                                    btn.bg(semantic_rgb(semantic::WARN_BG))
                                        .border_color(semantic_rgb(semantic::WARN_BORDER))
                                        .text_color(semantic_rgb(semantic::WARN_FG))
                                })
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.toggle_keybind_global_scope(action, cx);
                                    },
                                )),
                            )
                        })
                        .child(
                            div()
                                .flex_shrink_0()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_MICRO))
                                .border_1()
                                .bg(if is_recording {
                                    semantic_rgb(semantic::WARN_BG)
                                } else {
                                    mono_rgb(palette::BG_BASE)
                                })
                                .border_color(if is_recording {
                                    semantic_rgb(semantic::WARN_BORDER)
                                } else if is_bound {
                                    mono_rgb(palette::BORDER_STRONG)
                                } else {
                                    mono_rgb(palette::BORDER_SUBTLE)
                                })
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(if is_recording {
                                    semantic_rgb(semantic::WARN_FG)
                                } else if is_bound {
                                    mono_rgb(palette::PURE_WHITE)
                                } else {
                                    mono_rgb(palette::TEXT_MUTED)
                                })
                                .child(SharedString::from(badge_text)),
                        )
                        .child(
                            mono_toggle_button(
                                record_id,
                                if is_recording {
                                    "[PRESS KEYS...]"
                                } else {
                                    "[RECORD]"
                                },
                                is_recording,
                            )
                            .flex_shrink_0()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    if this.keybind_recorder.recording_action == Some(action) {
                                        this.cancel_keybind_recording(cx);
                                    } else {
                                        this.start_keybind_recording(action, window, cx);
                                    }
                                },
                            )),
                        )
                        .child(
                            mono_ghost_button(clear_id, "[CLEAR]")
                                .flex_shrink_0()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .when(!is_bound, |btn| {
                                    btn.text_color(mono_rgb(palette::TEXT_MUTED))
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.clear_keybind_action(action, cx);
                                })),
                        );

                    div()
                        .id(row_id)
                        .w_full()
                        .py(px(spacing::SPACE_2))
                        .border_b_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .when(stack_controls_below, |row| {
                            row.flex_col().gap(px(spacing::SPACE_2))
                        })
                        .when(!stack_controls_below, |row| {
                            row.items_center()
                                .justify_between()
                                .gap(px(spacing::SPACE_3))
                        })
                        .child(info)
                        .child(controls)
                        .into_any_element()
                })
                .collect();

            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(mono_section_overline(group.label()))
                .children(rows)
                .into_any_element()
        })
        .collect();

    div()
        .id("settings-keybindings-tab")
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_3))
        .child(
            div()
                .flex()
                .items_start()
                .justify_between()
                .gap(px(spacing::SPACE_3))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_1))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_SM))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child("Keybindings"),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_UI_SANS)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child("Click [RECORD] then press any chord (Esc cancels). Unmodified single keys never steal input while typing in text fields."),
                        ),
                )
                .child(
                    mono_ghost_button("settings-keybinds-reset-defaults", "[RESET DEFAULTS]")
                        .flex_shrink_0()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.reset_keybindings_to_defaults(cx);
                        })),
                ),
        )
        .child({
            let (row_bg, row_border, badge_fg) = match global_status_view.tone {
                GlobalHotkeysStatusTone::Neutral => (
                    mono_rgb(palette::BG_BASE),
                    mono_rgb(palette::BORDER_SUBTLE),
                    mono_rgb(palette::TEXT_SECONDARY),
                ),
                GlobalHotkeysStatusTone::Ok => (
                    semantic_rgb(semantic::OK_BG),
                    semantic_rgb(semantic::OK_BORDER),
                    semantic_rgb(semantic::OK_FG),
                ),
                GlobalHotkeysStatusTone::Warn => (
                    semantic_rgb(semantic::WARN_BG),
                    semantic_rgb(semantic::WARN_BORDER),
                    semantic_rgb(semantic::WARN_FG),
                ),
            };
            div()
                .id("settings-keybinds-global-status-row")
                .w_full()
                .p(px(spacing::SPACE_2))
                .bg(row_bg)
                .border_1()
                .border_color(row_border)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(badge_fg)
                                .child(SharedString::from(global_status_view.badge)),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_UI_SANS)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child(SharedString::from(global_status_view.summary)),
                        ),
                )
                .when(global_status_view.show_configure_portal_button, |row| {
                    row.child(
                        mono_cta_button(
                            "settings-keybinds-configure-portal",
                            "[CONFIGURE IN SYSTEM PORTAL]",
                            true,
                        )
                        .flex_shrink_0()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(cx.listener(|this, _, _, _| {
                            this.configure_global_hotkeys_in_portal();
                        })),
                    )
                })
        })
        .when_some(pending_conflict, |col, conflict| {
            let msg = format!(
                "Conflict: {} is already bound to {}. Reassign to {} (clears {})?",
                conflict.chord.badge_label(),
                conflict.existing.label(),
                conflict.target.label(),
                conflict.existing.label(),
            );
            col.child(
                div()
                    .id("settings-keybinds-conflict-banner")
                    .w_full()
                    .bg(semantic_rgb(semantic::WARN_BG))
                    .border_1()
                    .border_color(semantic_rgb(semantic::WARN_BORDER))
                    .border_l_2()
                    .p(px(spacing::SPACE_2))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(semantic_rgb(semantic::WARN_FG))
                            .child(SharedString::from(msg)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(spacing::SPACE_1))
                            .flex_shrink_0()
                            .child(
                                mono_cta_button("settings-keybinds-conflict-reassign", "[REASSIGN]", true)
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_keybind_conflict_reassign(cx);
                                    })),
                            )
                            .child(
                                mono_ghost_button("settings-keybinds-conflict-cancel", "[CANCEL]")
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cancel_keybind_recording(cx);
                                    })),
                            ),
                    ),
            )
        })
        .when_some(
            status_notice.filter(|_| shell.keybind_recorder.pending_conflict.is_none()),
            |col, notice| {
                col.child(
                    div()
                        .id("settings-keybinds-status-notice")
                        .px(px(spacing::SPACE_2))
                        .py(px(spacing::SPACE_1))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child(SharedString::from(notice)),
                )
            },
        )
        .child(mono_hairline_h())
        .children(groups)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_screenshare_row_stacks_controls_below_description() {
        assert!(row_stacks_controls_below(KeybindAction::ToggleScreenshare));
        for group in KeybindGroup::ALL {
            for action in KeybindAction::for_group(group) {
                if action != KeybindAction::ToggleScreenshare {
                    assert!(
                        !row_stacks_controls_below(action),
                        "expected {action:?} to use standard horizontal row layout"
                    );
                }
            }
        }
    }
}
