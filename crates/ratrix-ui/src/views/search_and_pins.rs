//! In-Room Search right-hand drawer, floating Pinned Messages popover, and pure jump/pin helpers.

use gpui::{
    div, prelude::*, px, AnyElement, Context, FontWeight, MouseButton, SharedString, Window,
};
use ratrix_core::{CoreCommand, RoomPinnedSnapshot, RoomSearchSource, TimelineEventItem};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    shell::RatrixShell,
    style::{mono_cta_button, mono_ghost_button, mono_rgb},
    timeline_state::civil_from_days,
    views::call_stage::clamp_context_menu_position,
};

pub const SEARCH_PANEL_WIDTH: f32 = 272.0;
pub const PINNED_POPOVER_WIDTH: f32 = 360.0;
pub const PINNED_POPOVER_MAX_HEIGHT: f32 = 420.0;
pub const JUMP_HIGHLIGHT_DURATION: std::time::Duration = std::time::Duration::from_millis(2500);

/// Transient state for the floating Pinned Messages popover anchored near the header button.
#[derive(Debug, Clone, PartialEq)]
pub struct PinnedPopoverState {
    pub room_id: String,
    pub anchor_pos: (f32, f32),
    pub jump_notice: Option<String>,
}

impl PinnedPopoverState {
    pub fn open(room_id: String, x: f32, y: f32) -> Option<Self> {
        let trimmed = room_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(Self {
            room_id: trimmed.to_owned(),
            anchor_pos: (x, y),
            jump_notice: None,
        })
    }
}

/// Finds the row index of `event_id` in the loaded timeline slice.
pub fn find_timeline_event_index(items: &[&TimelineEventItem], event_id: &str) -> Option<usize> {
    crate::timeline_state::resolve_timeline_jump_target_index(items, event_id)
}

/// Determines whether a timeline message row can show `[Pin]` or `[Unpin]`.
///
/// - Returns `None` if `is_redacted`, `!event_id.starts_with('$')` (optimistic/local ID),
///   or `snapshot.map(|s| s.can_pin) != Some(true)`.
/// - Returns `Some(true)` if the event is currently pinned (render `[Unpin]`).
/// - Returns `Some(false)` if the event is not currently pinned (render `[Pin]`).
pub fn can_toggle_pin_for_message(
    snapshot: Option<&RoomPinnedSnapshot>,
    event_id: &str,
    is_redacted: bool,
) -> Option<bool> {
    if is_redacted || !event_id.starts_with('$') {
        return None;
    }
    let snap = snapshot?;
    if !snap.can_pin {
        return None;
    }
    Some(snap.is_pinned(event_id))
}

/// Formats a millisecond Unix timestamp into a compact UTC `"YYYY-MM-DD HH:MM"` label.
pub fn format_compact_timestamp_ms(timestamp_ms: i64) -> String {
    if timestamp_ms <= 0 {
        return "--:--".to_owned();
    }
    let secs = timestamp_ms / 1_000;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

/// Collapses newlines and truncates a preview snippet to `max_chars` characters.
pub fn truncate_preview_text(text: &str, max_chars: usize) -> String {
    let normalized = text.replace(['\r', '\n'], " ");
    let trimmed = normalized.trim();
    if max_chars == 0 {
        return String::new();
    }
    let mut chars = trimmed.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

/// Renders the right-hand In-Room Search drawer (or full-width drawer in Layout B).
pub fn render_search_panel(
    shell: &RatrixShell,
    full_width: bool,
    _window: &Window,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state();
    let active_room_id = state.active_room_id.clone();
    let query_non_empty = !shell.search_input.read(cx).text().trim().is_empty();
    let active_search = state
        .room_search
        .as_ref()
        .filter(|s| s.room_id == active_room_id)
        .cloned();

    let container = if full_width {
        div()
            .id("search-panel-pane")
            .relative()
            .flex_1()
            .w_full()
            .h_full()
    } else {
        div()
            .id("search-panel-pane")
            .relative()
            .w(px(SEARCH_PANEL_WIDTH))
            .flex_shrink_0()
            .h_full()
            .border_l_1()
            .border_color(mono_rgb(palette::BORDER_SUBTLE))
    };

    let status_line = match &active_search {
        Some(search) if search.is_loading => "Searching...".to_owned(),
        Some(search) if search.results.is_empty() => "No messages found".to_owned(),
        Some(search) => format!("{} matches", search.results.len()),
        None => "Type to search this room.".to_owned(),
    };
    let scope_note = active_search.as_ref().map(|search| {
        if search.server_search_used {
            "Local + server"
        } else {
            "Local loaded history"
        }
    });

    container
        .flex()
        .flex_col()
        .min_h_0()
        .bg(mono_rgb(palette::BG_ELEVATED))
        // Drawer Header
        .child(
            div()
                .h(px(spacing::ROOM_HEADER_HEIGHT))
                .flex_shrink_0()
                .px(px(spacing::SPACE_3))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child("SEARCH ROOM"),
                )
                .child(
                    mono_ghost_button("search-close-btn", "X").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.close_search_panel(cx);
                        },
                    )),
                ),
        )
        // Search Input + Action Buttons
        .child(
            div()
                .flex_shrink_0()
                .p(px(spacing::SPACE_2))
                .bg(mono_rgb(palette::BG_BASE))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(shell.search_input.clone())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing::SPACE_1))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child("Enter Search · Esc Close"),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_1))
                                .when(query_non_empty, |bar| {
                                    bar.child(
                                        mono_ghost_button("search-clear-btn", "CLEAR").on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.clear_room_search(cx);
                                            }),
                                        ),
                                    )
                                })
                                .child(
                                    mono_cta_button("search-submit-btn", "SEARCH", true).on_click(
                                        cx.listener(|this, _, _, cx| {
                                            this.submit_room_search(cx);
                                        }),
                                    ),
                                ),
                        ),
                ),
        )
        // Status & Scope Line
        .child(
            div()
                .flex_shrink_0()
                .px(px(spacing::SPACE_3))
                .py(px(spacing::SPACE_2))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child(SharedString::from(status_line)),
                )
                .when_some(scope_note, |row, note| {
                    row.child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(note),
                    )
                }),
        )
        // Older-history jump notice
        .when_some(shell.search_jump_notice.clone(), |panel, notice| {
            let paginate_room_id = active_room_id.clone();
            panel.child(
                div()
                    .flex_shrink_0()
                    .p(px(spacing::SPACE_2))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_b_1()
                    .border_color(mono_rgb(palette::BORDER_STRONG))
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child(SharedString::from(notice)),
                    )
                    .child(div().flex().justify_end().child(
                        mono_cta_button("search-load-older-btn", "LOAD OLDER", true).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.dispatch(CoreCommand::PaginateBack {
                                    room_id: paginate_room_id.clone(),
                                    limit: 50,
                                });
                                this.search_jump_notice = None;
                                cx.notify();
                            }),
                        ),
                    )),
            )
        })
        // Scrollable Results List
        .child({
            let mut list_col = div()
                .id("search-results-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .flex()
                .flex_col();

            if let Some(search) = active_search {
                for (ix, result) in search.results.iter().enumerate() {
                    let source_tag = match result.source {
                        RoomSearchSource::Local => "LOCAL",
                        RoomSearchSource::Server => "SERVER",
                    };
                    let time_label = format_compact_timestamp_ms(result.timestamp_ms);
                    let preview = truncate_preview_text(&result.body, 140);
                    let click_room = result.room_id.clone();
                    let click_event = result.event_id.clone();
                    let row_id =
                        SharedString::from(format!("search-result-{ix}-{}", result.event_id));

                    list_col = list_col.child(
                        div()
                            .id(row_id)
                            .cursor_pointer()
                            .px(px(spacing::SPACE_3))
                            .py(px(spacing::SPACE_2))
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .border_b_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                            .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                            .flex()
                            .flex_col()
                            .gap(px(spacing::SPACE_1))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.jump_to_timeline_event(&click_room, &click_event, false, cx);
                            }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .truncate()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(mono_rgb(palette::PURE_WHITE))
                                            .child(SharedString::from(
                                                result.sender_display_name.clone(),
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .px(px(spacing::SPACE_1))
                                            .border_1()
                                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_2XS))
                                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                            .child(source_tag),
                                    ),
                            )
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child(SharedString::from(time_label)),
                            )
                            .child(
                                div()
                                    .font_family(typography::FONT_UI_SANS)
                                    .text_size(px(typography::TEXT_XS))
                                    .line_height(px(typography::LINE_HEIGHT_COMPACT))
                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                    .child(SharedString::from(preview)),
                            ),
                    );
                }
            }

            list_col
        })
        .into_any_element()
}

/// Renders the floating Pinned Messages popover anchored near the header `Pinned` button.
pub fn render_pinned_messages_popover(
    shell: &RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    let popover = shell.pinned_popover.as_ref()?;
    let room_id = popover.room_id.clone();
    let state = shell.state();
    let snapshot = state.room_pinned_for(&room_id).cloned();
    let is_loading = state.loading_pinned_room_id.as_deref() == Some(room_id.as_str());
    let pin_count = snapshot.as_ref().map_or(0, |s| s.pinned_event_ids.len());
    let can_pin = snapshot.as_ref().is_some_and(|s| s.can_pin);
    let pin_error = state.pin_error_for(&room_id).map(str::to_owned);

    let (raw_x, raw_y) = popover.anchor_pos;
    let viewport = window.viewport_size();
    let (x, y) = clamp_context_menu_position(
        raw_x - PINNED_POPOVER_WIDTH + 40.0,
        raw_y + 12.0,
        PINNED_POPOVER_WIDTH,
        PINNED_POPOVER_MAX_HEIGHT,
        f32::from(viewport.width),
        f32::from(viewport.height),
    );

    let refresh_room_id = room_id.clone();
    let paginate_room_id = room_id.clone();

    Some(
        div()
            .id("pinned-popover-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.close_pinned_popover(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.close_pinned_popover(cx);
                }),
            )
            .child(
                div()
                    .id("pinned-popover-card")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(PINNED_POPOVER_WIDTH))
                    .max_h(px(PINNED_POPOVER_MAX_HEIGHT))
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down(MouseButton::Right, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    // Popover Header
                    .child(
                        div()
                            .flex_shrink_0()
                            .px(px(spacing::SPACE_3))
                            .py(px(spacing::SPACE_2))
                            .border_b_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                    .child(SharedString::from(format!(
                                        "PINNED MESSAGES ({pin_count})"
                                    ))),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(spacing::SPACE_1))
                                    .flex_shrink_0()
                                    .child(mono_ghost_button("pinned-refresh-btn", "↻").on_click(
                                        cx.listener(move |this, _, _, cx| {
                                            this.dispatch(CoreCommand::FetchPinnedMessages {
                                                room_id: refresh_room_id.clone(),
                                            });
                                            cx.notify();
                                        }),
                                    ))
                                    .child(mono_ghost_button("pinned-close-btn", "X").on_click(
                                        cx.listener(|this, _, _, cx| {
                                            this.close_pinned_popover(cx);
                                        }),
                                    )),
                            ),
                    )
                    // Inline error notice when pinning/unpinning fails (e.g. restrictive power levels)
                    .when_some(pin_error, |card, err| {
                        card.child(
                            div()
                                .flex_shrink_0()
                                .p(px(spacing::SPACE_2))
                                .bg(mono_rgb(palette::BG_BASE))
                                .border_b_1()
                                .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                .border_l_2()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child(SharedString::from(err)),
                        )
                    })
                    // Inline jump notice when pinned item is older than loaded timeline
                    .when_some(popover.jump_notice.clone(), |card, notice| {
                        card.child(
                            div()
                                .flex_shrink_0()
                                .p(px(spacing::SPACE_2))
                                .bg(mono_rgb(palette::BG_BASE))
                                .border_b_1()
                                .border_color(mono_rgb(palette::BORDER_STRONG))
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                        .child(SharedString::from(notice)),
                                )
                                .child(
                                    mono_cta_button("pinned-load-older-btn", "LOAD OLDER", true)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.dispatch(CoreCommand::PaginateBack {
                                                room_id: paginate_room_id.clone(),
                                                limit: 50,
                                            });
                                            if let Some(pop) = this.pinned_popover.as_mut() {
                                                pop.jump_notice = None;
                                            }
                                            cx.notify();
                                        })),
                                ),
                        )
                    })
                    // Body List
                    .child({
                        let mut body_col = div()
                            .id("pinned-popover-scroll")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .flex()
                            .flex_col();

                        if is_loading && snapshot.is_none() {
                            body_col = body_col.child(
                                div()
                                    .p(px(spacing::SPACE_3))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child("Loading pinned messages..."),
                            );
                        } else if snapshot.as_ref().is_none_or(|s| s.items.is_empty()) {
                            body_col = body_col.child(
                                div()
                                    .p(px(spacing::SPACE_3))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child("No pinned messages in this room."),
                            );
                        } else if let Some(snap) = snapshot {
                            for (ix, item) in snap.items.iter().enumerate() {
                                let header_label = if item.is_loaded {
                                    item.sender_display_name.clone()
                                } else {
                                    "Unavailable message".to_owned()
                                };
                                let sub_label = if item.is_loaded {
                                    format_compact_timestamp_ms(item.timestamp_ms)
                                } else {
                                    item.event_id.clone()
                                };
                                let preview = if item.is_loaded {
                                    truncate_preview_text(&item.body, 160)
                                } else {
                                    String::new()
                                };
                                let jump_room = room_id.clone();
                                let jump_ev = item.event_id.clone();
                                let unpin_room = room_id.clone();
                                let unpin_ev = item.event_id.clone();

                                body_col = body_col.child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "pinned-item-{ix}-{}",
                                            item.event_id
                                        )))
                                        .p(px(spacing::SPACE_3))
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
                                                .gap(px(spacing::SPACE_2))
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .flex_1()
                                                        .truncate()
                                                        .font_family(typography::FONT_TABULAR_MONO)
                                                        .text_size(px(typography::TEXT_XS))
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                                        .child(SharedString::from(header_label)),
                                                )
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .font_family(typography::FONT_TABULAR_MONO)
                                                        .text_size(px(typography::TEXT_2XS))
                                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                                        .child(SharedString::from(sub_label)),
                                                ),
                                        )
                                        .when(!preview.is_empty(), |card| {
                                            card.child(
                                                div()
                                                    .font_family(typography::FONT_UI_SANS)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .line_height(px(
                                                        typography::LINE_HEIGHT_COMPACT,
                                                    ))
                                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                                    .child(SharedString::from(preview)),
                                            )
                                        })
                                        .when(item.is_loaded || can_pin, |card| {
                                            card.child(
                                                div()
                                                    .pt(px(spacing::SPACE_1))
                                                    .flex()
                                                    .items_center()
                                                    .justify_end()
                                                    .gap(px(spacing::SPACE_1))
                                                    .when(item.is_loaded, |actions| {
                                                        actions.child(
                                                            mono_ghost_button(
                                                                SharedString::from(format!(
                                                                    "pinned-jump-{ix}-{}",
                                                                    item.event_id
                                                                )),
                                                                "JUMP",
                                                            )
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.jump_to_timeline_event(
                                                                        &jump_room, &jump_ev, true,
                                                                        cx,
                                                                    );
                                                                },
                                                            )),
                                                        )
                                                    })
                                                    .when(can_pin, |actions| {
                                                        actions.child(
                                                            mono_ghost_button(
                                                                SharedString::from(format!(
                                                                    "pinned-unpin-{ix}-{}",
                                                                    item.event_id
                                                                )),
                                                                "UNPIN",
                                                            )
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.dispatch(
                                                                        CoreCommand::UnpinMessage {
                                                                            room_id: unpin_room
                                                                                .clone(),
                                                                            event_id: unpin_ev
                                                                                .clone(),
                                                                        },
                                                                    );
                                                                    cx.notify();
                                                                },
                                                            )),
                                                        )
                                                    }),
                                            )
                                        }),
                                );
                            }
                        }

                        body_col
                    }),
            )
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratrix_core::{DeliveryState, TimelinePayload};

    fn timeline_item(event_id: &str) -> TimelineEventItem {
        TimelineEventItem {
            event_id: event_id.to_owned(),
            room_id: "!r:example.org".to_owned(),
            sender: "@alice:example.org".to_owned(),
            sender_display_name: Some("Alice".to_owned()),
            timestamp_ms: 1_000,
            formatted_time: "00:00:01".to_owned(),
            payload: TimelinePayload::Text {
                body: "hello".to_owned(),
                inline_emotes: std::collections::BTreeMap::new(),
            },
            is_edited: false,
            latest_edit_ts_ms: None,
            is_encrypted: false,
            reactions: Vec::new(),
            in_reply_to: None,
            thread_root_id: None,
            thread_summary: None,
            delivery: DeliveryState::Sent,
        }
    }

    #[test]
    fn can_toggle_pin_for_message_gates_permissions_redacted_and_optimistic_ids() {
        let snap_allowed = RoomPinnedSnapshot {
            pinned_event_ids: vec!["$pinned".to_owned()],
            items: Vec::new(),
            can_pin: true,
        };
        let snap_forbidden = RoomPinnedSnapshot {
            pinned_event_ids: vec!["$pinned".to_owned()],
            items: Vec::new(),
            can_pin: false,
        };

        assert_eq!(can_toggle_pin_for_message(None, "$pinned", false), None);
        assert_eq!(
            can_toggle_pin_for_message(Some(&snap_forbidden), "$pinned", false),
            None
        );
        assert_eq!(
            can_toggle_pin_for_message(Some(&snap_allowed), "$pinned", true),
            None
        );
        assert_eq!(
            can_toggle_pin_for_message(Some(&snap_allowed), "local-txn-1", false),
            None
        );
        assert_eq!(
            can_toggle_pin_for_message(Some(&snap_allowed), "$pinned", false),
            Some(true)
        );
        assert_eq!(
            can_toggle_pin_for_message(Some(&snap_allowed), "$other", false),
            Some(false)
        );
    }

    #[test]
    fn find_timeline_event_index_handles_found_and_missing() {
        let a = timeline_item("$e1");
        let b = timeline_item("$e2");
        let c = timeline_item("$e3");
        let items = [&a, &b, &c];

        assert_eq!(find_timeline_event_index(&items, "$e1"), Some(0));
        assert_eq!(find_timeline_event_index(&items, "$e2"), Some(1));
        assert_eq!(find_timeline_event_index(&items, "$e3"), Some(2));
        assert_eq!(find_timeline_event_index(&items, "$missing"), None);
        assert_eq!(find_timeline_event_index(&items, "   "), None);
    }
}
