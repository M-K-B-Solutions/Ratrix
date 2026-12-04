//! Layout A — Classic 3-Pane Split (`SPEC.md` §5.4, Default).
//!
//! Structure:
//! `[Narrow Space Icon Rail (56px)] | [Room & Voice Tree + Bottom User Bar (240px)] | [Wide Main Chat Pane]`

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, SharedString, Window};
use ratrix_core::{CoreCommand, RoomItem, RoomKind, SpaceItem};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    layouts::shared::{
        format_room_label, render_bottom_user_bar, render_room_chat_pane, CallUiVisibility,
    },
    shell::RatrixShell,
    style::{
        mono_avatar_tile, mono_cta_button, mono_ghost_button, mono_rgb, mono_section_overline,
        mono_toggle_button,
    },
    timeline_state::derive_monogram_initials,
};

pub fn render_layout_a(
    shell: &mut RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state();
    let active_space_id = state.active_space_id.clone();
    let active_room_id = state.active_room_id.clone();
    let active_space_title = state
        .active_space()
        .map(|s| s.name.clone())
        .unwrap_or_else(|| "Spaces".to_owned());

    let space_has_attention = |space: &SpaceItem| -> bool {
        state
            .rooms
            .iter()
            .any(|r| r.space_id == space.id && (r.unread_count > 0 || r.is_invited))
    };

    let render_space_tile = |space: &SpaceItem| -> AnyElement {
        let is_active = space.id == active_space_id;
        let has_attention = space_has_attention(space);
        let space_id = space.id.clone();
        let code = space.code.clone();

        let (bg, fg, border_col) = if is_active {
            (
                palette::PURE_WHITE,
                palette::INVERT_FG,
                palette::BORDER_BRIGHT,
            )
        } else {
            (
                palette::BG_ELEVATED,
                palette::TEXT_SECONDARY,
                palette::BORDER_SUBTLE,
            )
        };

        div()
            .id(SharedString::from(format!("layout-a-space-{}", space.id)))
            .relative()
            .cursor_pointer()
            .w(px(spacing::SPACE_TILE_SIZE))
            .h(px(spacing::SPACE_TILE_SIZE))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(mono_rgb(bg))
            .text_color(mono_rgb(fg))
            .when(is_active, |el| {
                el.border_2().border_color(mono_rgb(border_col))
            })
            .when(!is_active, |el| {
                el.border_1().border_color(mono_rgb(border_col)).hover(|s| {
                    s.bg(mono_rgb(palette::BG_HOVER))
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .border_color(mono_rgb(palette::BORDER_STRONG))
                })
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.dispatch(CoreCommand::SelectSpace(space_id.clone()));
                this.composer_input.read(cx).focus(window);
            }))
            .child(
                div()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_SM))
                    .font_weight(FontWeight::BOLD)
                    .child(code),
            )
            .when(has_attention, |tile| {
                tile.child(
                    div()
                        .absolute()
                        .top(px(spacing::SPACE_MICRO))
                        .right(px(spacing::SPACE_MICRO))
                        .w(px(5.0))
                        .h(px(5.0))
                        .bg(mono_rgb(if is_active {
                            palette::INVERT_FG
                        } else {
                            palette::PURE_WHITE
                        })),
                )
            })
            .into_any_element()
    };

    let regular_space_tiles: Vec<AnyElement> = state
        .spaces
        .iter()
        .filter(|s| !s.is_synthetic_dm_bucket)
        .map(render_space_tile)
        .collect();

    let dm_space_tiles: Vec<AnyElement> = state
        .spaces
        .iter()
        .filter(|s| s.is_synthetic_dm_bucket)
        .map(render_space_tile)
        .collect();

    // 2. Partition active Space channels into non-empty sections
    let is_dm_view = state
        .active_space()
        .is_some_and(|s| s.is_synthetic_dm_bucket);
    let rtc = shell.rtc_state();
    let call_active = rtc.connection.is_active();
    let active_call_room_id = rtc.active_room_id.clone();
    let live_participant_count = rtc.participants.len() + 1;

    let section_specs = partition_sidebar_sections(is_dm_view, state.rooms_for_active_space());
    let section_elements: Vec<AnyElement> = section_specs
        .into_iter()
        .map(|(header, rooms)| {
            let rows: Vec<AnyElement> = rooms
                .into_iter()
                .map(|room| {
                    if room.is_invited {
                        render_invited_room_row(room, room.id == active_room_id, cx)
                    } else if room.kind == RoomKind::Voice {
                        render_voice_room_row(
                            room,
                            &active_room_id,
                            call_active,
                            active_call_room_id.as_deref(),
                            live_participant_count,
                            cx,
                        )
                    } else {
                        render_text_room_row(room, &active_room_id, cx)
                    }
                })
                .collect();
            render_sidebar_section(header, rows)
        })
        .collect();

    let has_dm_bucket = !dm_space_tiles.is_empty();
    let room_modal_open = shell.is_room_modal_open();
    let is_voice_room = state
        .active_room()
        .is_some_and(|r| r.kind == RoomKind::Voice);
    let call_vis = CallUiVisibility::compute(
        state.layout,
        call_active,
        shell.call_stage_expanded,
        &active_room_id,
        active_call_room_id.as_deref(),
        is_voice_room,
    );
    let bottom_bar = render_bottom_user_bar(shell, "layout-a", call_vis, cx);
    let main_chat_pane = render_room_chat_pane(shell, false, window, cx);

    div()
        .flex()
        .flex_row()
        .flex_1()
        .min_h_0()
        .w_full()
        // Pane 1: Narrow Space Rail
        .child(
            div()
                .id("layout-a-space-rail")
                .w(px(spacing::SPACE_RAIL_WIDTH))
                .flex_shrink_0()
                .h_full()
                .overflow_y_scroll()
                .py(px(spacing::SPACE_3))
                .bg(mono_rgb(palette::BG_VOID))
                .border_r_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .when(has_dm_bucket, |rail| {
                    rail.children(dm_space_tiles).child(
                        div()
                            .w(px(28.0))
                            .h(px(1.0))
                            .my(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::BORDER_SUBTLE)),
                    )
                })
                .children(regular_space_tiles),
        )
        // Pane 2: Room & Voice Tree + Persistent Bottom User Bar
        .child(
            div()
                .w(px(spacing::ROOM_TREE_WIDTH))
                .flex_shrink_0()
                .h_full()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_r_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                // Active Space header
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
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_SM))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .overflow_hidden()
                                .child(SharedString::from(active_space_title)),
                        )
                        .child(
                            mono_toggle_button("layout-a-add-room-btn", "+ Room", room_modal_open)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_room_modal(window, cx);
                                })),
                        ),
                )
                // Channel tree scroll container
                .child(
                    div()
                        .id("layout-a-channel-tree")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .py(px(spacing::SPACE_2))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_3))
                        .children(section_elements),
                )
                .child(bottom_bar),
        )
        // Pane 3: Wide Main Chat / Room Pane
        .child(main_chat_pane)
        .into_any_element()
}

fn render_invited_room_row(
    room: &RoomItem,
    is_active: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let room_id_select = room.id.clone();
    let room_id_join = room.id.clone();
    let room_id_decline = room.id.clone();
    let (bg, fg) = if is_active {
        (palette::BG_HOVER, palette::PURE_WHITE)
    } else {
        (palette::BG_BASE, palette::TEXT_PRIMARY)
    };

    div()
        .id(SharedString::from(format!("layout-a-inv-{}", room.id)))
        .cursor_pointer()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .bg(mono_rgb(bg))
        .text_color(mono_rgb(fg))
        .border_l_2()
        .border_color(mono_rgb(if is_active {
            palette::BORDER_BRIGHT
        } else {
            palette::BORDER_STRONG
        }))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spacing::SPACE_1))
        .on_click(cx.listener(move |this, _, _, _| {
            this.dispatch(CoreCommand::SelectRoom(room_id_select.clone()));
        }))
        .child(
            div()
                .min_w_0()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_XS))
                .overflow_hidden()
                .child(SharedString::from(format!("+ {}", room.name))),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .child(
                    mono_cta_button(
                        SharedString::from(format!("layout-a-join-{}", room.id)),
                        "Join",
                        true,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.dispatch(CoreCommand::JoinRoom {
                            room_id: room_id_join.clone(),
                        });
                        this.dispatch(CoreCommand::SelectRoom(room_id_join.clone()));
                    })),
                )
                .child(
                    mono_ghost_button(
                        SharedString::from(format!("layout-a-decline-{}", room.id)),
                        "×",
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.dispatch(CoreCommand::LeaveRoom {
                            room_id: room_id_decline.clone(),
                        });
                    })),
                ),
        )
        .into_any_element()
}

fn partition_sidebar_sections<'a>(
    is_dm_view: bool,
    rooms: impl Iterator<Item = &'a RoomItem>,
) -> Vec<(&'static str, Vec<&'a RoomItem>)> {
    let mut invited = Vec::new();
    let mut first_group = Vec::new();
    let mut second_group = Vec::new();

    for room in rooms {
        if room.is_invited {
            invited.push(room);
        } else if is_dm_view {
            if room.is_direct {
                first_group.push(room);
            } else {
                second_group.push(room);
            }
        } else if room.kind == RoomKind::Text {
            first_group.push(room);
        } else {
            second_group.push(room);
        }
    }

    let mut sections = Vec::new();
    if !invited.is_empty() {
        sections.push(("INVITES", invited));
    }
    let (first_header, second_header) = if is_dm_view {
        ("DIRECT MESSAGES", "ROOMS")
    } else {
        ("CHANNELS", "VOICE")
    };
    if !first_group.is_empty() {
        sections.push((first_header, first_group));
    }
    if !second_group.is_empty() {
        sections.push((second_header, second_group));
    }
    sections
}

fn render_sidebar_section(header: &'static str, rows: Vec<AnyElement>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_MICRO))
        .child(
            div()
                .px(px(spacing::SPACE_3))
                .pb(px(spacing::SPACE_1))
                .child(mono_section_overline(header)),
        )
        .children(rows)
        .into_any_element()
}

fn render_text_room_row(
    room: &RoomItem,
    active_room_id: &str,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let is_active = room.id == active_room_id;
    let room_id = room.id.clone();
    let label = format_room_label(room);

    let (bg, fg) = if is_active {
        (palette::BG_HOVER, palette::PURE_WHITE)
    } else {
        (palette::BG_ELEVATED, palette::TEXT_SECONDARY)
    };

    let dm_avatar = if room.is_direct {
        Some(mono_avatar_tile(derive_monogram_initials(&room.name), 28.0))
    } else {
        None
    };

    div()
        .id(SharedString::from(format!("layout-a-room-{}", room.id)))
        .cursor_pointer()
        .pr(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .pl(px(if is_active {
            spacing::SPACE_2 - 2.0
        } else {
            spacing::SPACE_2
        }))
        .when(is_active, |el| {
            el.border_l_2()
                .border_color(mono_rgb(palette::BORDER_BRIGHT))
        })
        .when(!is_active, |el| {
            el.hover(|s| {
                s.bg(mono_rgb(palette::BG_HOVER))
                    .text_color(mono_rgb(palette::PURE_WHITE))
            })
        })
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spacing::SPACE_2))
        .bg(mono_rgb(bg))
        .text_color(mono_rgb(fg))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.dispatch(CoreCommand::SelectRoom(room_id.clone()));
            this.composer_input.read(cx).focus(window);
        }))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .children(dm_avatar)
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_SM))
                        .when(is_active, |el| el.font_weight(FontWeight::BOLD))
                        .child(SharedString::from(label)),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .flex_shrink_0()
                .when(!room.is_encrypted, |meta| {
                    meta.child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child("Plain"),
                    )
                })
                .when(room.unread_count > 0, |meta| {
                    meta.child(
                        div()
                            .px(px(spacing::SPACE_1))
                            .bg(mono_rgb(if is_active {
                                palette::PURE_WHITE
                            } else {
                                palette::BG_BASE
                            }))
                            .text_color(mono_rgb(if is_active {
                                palette::INVERT_FG
                            } else {
                                palette::PURE_WHITE
                            }))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .child(SharedString::from(room.unread_count.to_string())),
                    )
                }),
        )
        .into_any_element()
}

fn render_voice_room_row(
    room: &RoomItem,
    active_room_id: &str,
    call_active: bool,
    active_call_room_id: Option<&str>,
    live_participant_count: usize,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let is_active = room.id == active_room_id;
    let is_call_live = call_active && active_call_room_id == Some(room.id.as_str());
    let room_id = room.id.clone();
    let glyph = if is_call_live { "●" } else { "◈" };
    let label = format!("{glyph} {}", room.name);
    let peers_tag = if is_call_live {
        format!("● {live_participant_count}")
    } else if room.active_participants > 0 {
        format!("● {}", room.active_participants)
    } else {
        String::new()
    };

    let (bg, fg) = if is_active {
        (palette::BG_HOVER, palette::PURE_WHITE)
    } else {
        (palette::BG_ELEVATED, palette::TEXT_SECONDARY)
    };

    div()
        .id(SharedString::from(format!("layout-a-voice-{}", room.id)))
        .cursor_pointer()
        .pr(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .pl(px(if is_active {
            spacing::SPACE_2 - 2.0
        } else {
            spacing::SPACE_2
        }))
        .when(is_active, |el| {
            el.border_l_2()
                .border_color(mono_rgb(palette::BORDER_BRIGHT))
        })
        .when(!is_active, |el| {
            el.hover(|s| {
                s.bg(mono_rgb(palette::BG_HOVER))
                    .text_color(mono_rgb(palette::PURE_WHITE))
            })
        })
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spacing::SPACE_1))
        .bg(mono_rgb(bg))
        .text_color(mono_rgb(fg))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.dispatch(CoreCommand::SelectRoom(room_id.clone()));
            if is_call_live {
                this.set_call_stage_expanded(true, window, cx);
            }
        }))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .truncate()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_SM))
                .when(is_active, |el| el.font_weight(FontWeight::BOLD))
                .child(SharedString::from(label)),
        )
        .when(!peers_tag.is_empty(), |row| {
            row.child(
                div()
                    .flex_shrink_0()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .font_weight(if is_call_live {
                        FontWeight::BOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(mono_rgb(if is_call_live {
                        palette::PURE_WHITE
                    } else {
                        palette::TEXT_MUTED
                    }))
                    .child(SharedString::from(peers_tag)),
            )
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_room(name: &str, kind: RoomKind, is_direct: bool, is_invited: bool) -> RoomItem {
        RoomItem {
            id: format!("!{name}:example.org"),
            space_id: "space".to_owned(),
            name: name.to_owned(),
            topic: String::new(),
            kind,
            is_direct,
            dm_peer_mxid: None,
            is_encrypted: true,
            is_invited,
            unread_count: 0,
            active_participants: 0,
        }
    }

    #[test]
    fn dm_view_shows_only_direct_messages_header_when_only_dms_exist() {
        let rooms = [make_room("Sam", RoomKind::Text, true, false)];
        let sections = partition_sidebar_sections(true, rooms.iter());
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].0, "DIRECT MESSAGES");
        assert_eq!(sections[0].1.len(), 1);
    }

    #[test]
    fn dm_view_shows_rooms_header_only_for_non_dm_ungrouped_rooms() {
        let rooms = [
            make_room("Sam", RoomKind::Text, true, false),
            make_room("ungrouped", RoomKind::Text, false, false),
        ];
        let sections = partition_sidebar_sections(true, rooms.iter());
        let headers: Vec<&str> = sections.iter().map(|(h, _)| *h).collect();
        assert_eq!(headers, vec!["DIRECT MESSAGES", "ROOMS"]);
    }

    #[test]
    fn space_view_hides_empty_channels_or_voice_headers() {
        let text_only = [make_room("general", RoomKind::Text, false, false)];
        let headers_text: Vec<&str> = partition_sidebar_sections(false, text_only.iter())
            .into_iter()
            .map(|(h, _)| h)
            .collect();
        assert_eq!(headers_text, vec!["CHANNELS"]);

        let voice_only = [make_room("Lounge", RoomKind::Voice, false, false)];
        let headers_voice: Vec<&str> = partition_sidebar_sections(false, voice_only.iter())
            .into_iter()
            .map(|(h, _)| h)
            .collect();
        assert_eq!(headers_voice, vec!["VOICE"]);

        let empty: [RoomItem; 0] = [];
        assert!(partition_sidebar_sections(false, empty.iter()).is_empty());
        assert!(partition_sidebar_sections(true, empty.iter()).is_empty());
    }
}
