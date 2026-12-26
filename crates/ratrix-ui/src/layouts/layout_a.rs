//! Layout A — Classic 3-Pane Split (`SPEC.md` §5.4, Default).
//!
//! Structure:
//! `[Narrow Space Icon Rail (56px)] | [Room & Voice Tree + Bottom User Bar (240px)] | [Wide Main Chat Pane]`

use std::collections::HashSet;

use gpui::{
    div, img, prelude::*, px, AnyElement, ClickEvent, Context, FontWeight, ImageSource,
    MouseButton, MouseDownEvent, ObjectFit, SharedString, Window,
};
use ratrix_core::{
    state::current_unix_ms, CoreCommand, RoomItem, RoomJoinRuleMode, RoomKind,
    RoomNotificationMode, SpaceChildPreview, SpaceItem, SYNTHETIC_DM_SPACE_ID,
};
use ratrix_theme::{palette, semantic, spacing, typography};

use crate::{
    composer_state::should_show_room_draft_badge,
    layouts::shared::{
        count_direct_pending_invites, dedupe_dm_rooms_by_peer, format_room_label,
        render_bottom_user_bar, render_pending_invites_section, render_room_chat_pane,
        render_sidebar_active_call_pill, render_sidebar_nested_call_participants,
        render_sidebar_quick_join_button, render_sidebar_quick_switcher_trigger,
        render_sidebar_section, CallUiVisibility,
    },
    shell::RatrixShell,
    style::{
        mono_avatar_tile, mono_cta_button, mono_ghost_button, mono_rgb, mono_toggle_button,
        semantic_rgb,
    },
    timeline_state::derive_monogram_initials,
    views::call_stage::{
        collect_room_call_participants, space_active_call_count, CallParticipantBadge,
    },
};

pub fn render_layout_a(
    shell: &mut RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state_arc();
    let rtc = shell.rtc_state_arc();
    let now_ms = current_unix_ms();
    let active_space_id = state.active_space_id.clone();
    let active_room_id = state.active_room_id.clone();
    let active_space_title = resolve_sidebar_space_title(&active_space_id, state.active_space());
    let active_space_title_for_menu = active_space_title.clone();
    let active_space_id_for_menu = active_space_id.clone();

    let has_pending_invites = !state.pending_invites.is_empty();
    let direct_invite_count = count_direct_pending_invites(&state.pending_invites);
    let dm_modal_open = shell.is_dm_modal_open();
    let create_space_modal_open = shell.is_create_space_modal_open();
    let space_header_active = shell.is_space_header_actions_menu_open(&active_space_id)
        || shell.is_space_settings_modal_open();
    let show_customize_space =
        should_show_customize_space_button(&active_space_id, state.active_space());

    struct SpaceTileSpec {
        space_id: String,
        code: String,
        is_synthetic_dm_bucket: bool,
        is_active: bool,
        has_attention: bool,
        active_call_count: usize,
        avatar_url: Option<String>,
    }

    let space_specs: Vec<SpaceTileSpec> = {
        let (dm_spaces, regular_spaces) = partition_space_rail(&state.spaces);
        dm_spaces
            .into_iter()
            .chain(regular_spaces)
            .map(|space| {
                let is_active = space.id == active_space_id;
                let has_attention = (space.is_synthetic_dm_bucket && has_pending_invites)
                    || state.rooms.iter().any(|r| {
                        r.space_id == space.id
                            && (r.is_invited
                                || (r.unread_count > 0
                                    && state.room_notification_mode_for(&r.id)
                                        != RoomNotificationMode::Muted))
                    });
                let active_call_count = space_active_call_count(space, &state, &rtc, now_ms);
                let avatar_url = if space.is_synthetic_dm_bucket {
                    None
                } else {
                    state.space_avatar_url(&space.id).map(str::to_owned)
                };
                SpaceTileSpec {
                    space_id: space.id.clone(),
                    code: space.code.clone(),
                    is_synthetic_dm_bucket: space.is_synthetic_dm_bucket,
                    is_active,
                    has_attention,
                    active_call_count,
                    avatar_url,
                }
            })
            .collect()
    };

    let mut dm_space_tiles: Vec<AnyElement> = Vec::new();
    let mut regular_space_tiles: Vec<AnyElement> = Vec::new();
    for SpaceTileSpec {
        space_id,
        code,
        is_synthetic_dm_bucket,
        is_active,
        has_attention,
        active_call_count,
        avatar_url,
    } in space_specs
    {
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

        let tile_content: AnyElement = if let Some(ref mxc_uri) = avatar_url {
            shell.ensure_media_requested(mxc_uri);
            if let crate::media_assets::MediaAssetView::Ready(render_img) =
                shell.media_assets.lookup(mxc_uri)
            {
                img(ImageSource::Render(render_img.clone()))
                    .id(SharedString::from(format!("layout-a-space-av-{space_id}")))
                    .w_full()
                    .h_full()
                    .object_fit(ObjectFit::Cover)
                    .into_any_element()
            } else {
                div()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_SM))
                    .font_weight(FontWeight::BOLD)
                    .child(code)
                    .into_any_element()
            }
        } else {
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_SM))
                .font_weight(FontWeight::BOLD)
                .child(code)
                .into_any_element()
        };

        let click_space_id = space_id.clone();
        let tile = div()
            .id(SharedString::from(format!("layout-a-space-{space_id}")))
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
                el.border_1()
                    .border_color(if active_call_count > 0 {
                        semantic_rgb(semantic::OK_BORDER)
                    } else {
                        mono_rgb(border_col)
                    })
                    .hover(|s| {
                        s.bg(mono_rgb(palette::BG_HOVER))
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .border_color(mono_rgb(palette::BORDER_STRONG))
                    })
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.dispatch(CoreCommand::SelectSpace(click_space_id.clone()));
                this.composer_input
                    .update(cx, |input, cx| input.focus(window, cx));
            }))
            .child(tile_content)
            .when(is_synthetic_dm_bucket && direct_invite_count > 0, |tile| {
                tile.child(
                    div()
                        .id("layout-a-dm-invite-badge")
                        .absolute()
                        .top(px(-4.0))
                        .right(px(-4.0))
                        .px(px(3.0))
                        .bg(mono_rgb(palette::PURE_WHITE))
                        .text_color(mono_rgb(palette::INVERT_FG))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .line_height(px(11.0))
                        .font_weight(FontWeight::BOLD)
                        .child(SharedString::from(direct_invite_count.to_string())),
                )
            })
            .when(
                has_attention && !(is_synthetic_dm_bucket && direct_invite_count > 0),
                |tile| {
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
                },
            )
            .when(active_call_count > 0, |tile| {
                tile.child(
                    div()
                        .id(SharedString::from(format!(
                            "layout-a-space-call-{space_id}"
                        )))
                        .absolute()
                        .bottom(px(-4.0))
                        .right(px(-4.0))
                        .px(px(3.0))
                        .bg(semantic_rgb(semantic::OK_BG))
                        .border_1()
                        .border_color(semantic_rgb(semantic::OK_BORDER))
                        .text_color(semantic_rgb(semantic::OK_FG))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .line_height(px(11.0))
                        .font_weight(FontWeight::BOLD)
                        .child(SharedString::from(format!("●{active_call_count}"))),
                )
            })
            .into_any_element();

        if is_synthetic_dm_bucket {
            dm_space_tiles.push(tile);
        } else {
            regular_space_tiles.push(tile);
        }
    }
    let has_dm_bucket = !dm_space_tiles.is_empty();
    let create_space_tile = render_create_space_tile(create_space_modal_open, cx);

    // 2. Partition active Space channels into sections
    let is_dm_view = active_space_id == SYNTHETIC_DM_SPACE_ID
        || state
            .active_space()
            .is_some_and(|s| s.is_synthetic_dm_bucket);
    let call_active = rtc.connection.is_active();
    let active_call_room_id = rtc.active_room_id.clone();
    let local_speaking = shell.mic_meter().gate_open;
    let open_mixer_participant_id = shell
        .participant_mixer_popover
        .as_ref()
        .map(|p| p.participant_id.clone());
    let room_modal_open = shell.is_room_modal_open();

    let pending_invites_section =
        render_pending_invites_section(&state.pending_invites, "layout-a", cx);

    let pending_invite_ids: HashSet<&str> = state
        .pending_invites
        .iter()
        .map(|inv| inv.room_id.as_str())
        .collect();
    let active_space_rooms = dedupe_dm_rooms_by_peer(
        ordered_rooms_for_space(
            &active_space_id,
            state.active_space(),
            &state.rooms,
            is_dm_view,
        )
        .into_iter()
        .filter(|r| !(r.is_invited && pending_invite_ids.contains(r.id.as_str()))),
        &state.dm_peer_statuses,
    )
    .into_iter();

    let unjoined_previews = state.unjoined_rooms_for_space(&active_space_id);
    let section_specs = partition_sidebar_sections_with_unjoined(
        &active_space_id,
        is_dm_view,
        active_space_rooms,
        unjoined_previews,
    );
    let section_elements: Vec<AnyElement> = section_specs
        .into_iter()
        .map(|section| {
            let header = section.header;
            let rows: Vec<AnyElement> = if section.is_empty() {
                let empty_label = if header == "DIRECT MESSAGES" {
                    "No direct messages yet"
                } else if header == "CHANNELS" {
                    "No channels yet"
                } else {
                    "No rooms yet"
                };
                vec![render_empty_section_note(empty_label)]
            } else {
                let mut rows: Vec<AnyElement> = section
                    .joined
                    .into_iter()
                    .map(|room| {
                        if room.is_invited {
                            render_invited_room_row(room, room.id == active_room_id, cx)
                        } else {
                            let is_muted = state.room_notification_mode_for(&room.id)
                                == RoomNotificationMode::Muted;
                            let has_draft = should_show_room_draft_badge(
                                &room.id,
                                &active_room_id,
                                room.is_invited,
                                state.room_draft_for(&room.id),
                            );
                            let participants = collect_room_call_participants(
                                &room.id,
                                &state,
                                &rtc,
                                local_speaking,
                                now_ms,
                            );
                            let live_call_count = if call_active
                                && active_call_room_id.as_deref() == Some(room.id.as_str())
                            {
                                participants
                                    .len()
                                    .max(state.active_call_member_count_at(&room.id, now_ms))
                                    .max(1)
                            } else {
                                participants
                                    .len()
                                    .max(state.active_call_member_count_at(&room.id, now_ms))
                            };
                            if room.kind == RoomKind::Voice {
                                render_voice_room_row(
                                    shell,
                                    room,
                                    &active_room_id,
                                    is_muted,
                                    has_draft,
                                    call_active,
                                    active_call_room_id.as_deref(),
                                    live_call_count,
                                    &participants,
                                    open_mixer_participant_id.as_deref(),
                                    cx,
                                )
                            } else {
                                render_text_room_row(
                                    shell,
                                    room,
                                    &active_room_id,
                                    is_muted,
                                    has_draft,
                                    call_active,
                                    active_call_room_id.as_deref(),
                                    live_call_count,
                                    &participants,
                                    open_mixer_participant_id.as_deref(),
                                    cx,
                                )
                            }
                        }
                    })
                    .collect();
                rows.extend(section.unjoined.into_iter().map(|preview| {
                    let is_knocked = state.knocked_room_ids.contains(&preview.room_id);
                    render_unjoined_space_room_row(
                        preview,
                        is_knocked,
                        "layout-a",
                        typography::TEXT_SM,
                        spacing::SPACE_2,
                        cx,
                    )
                }));
                rows
            };
            let trailing = match header {
                "DIRECT MESSAGES" if is_dm_view => {
                    Some(render_new_dm_plus_button(dm_modal_open, cx))
                }
                "ROOMS" | "CHANNELS" => Some(render_add_room_plus_button(room_modal_open, cx)),
                _ => None,
            };
            render_sidebar_section(header, trailing, rows)
        })
        .collect();

    let is_voice_room = state
        .active_room()
        .is_some_and(|r| r.kind == RoomKind::Voice);
    let call_vis = CallUiVisibility::compute_with_media(
        state.layout,
        call_active,
        shell.call_stage_override,
        shell.has_active_call_video(),
        &active_room_id,
        active_call_room_id.as_deref(),
        is_voice_room,
    );
    let bottom_bar = render_bottom_user_bar(shell, "layout-a", call_vis, cx);
    let quick_switcher_open = shell.is_quick_jump_open();
    let main_chat_pane = render_room_chat_pane(shell, false, window, cx);

    div()
        .flex()
        .flex_row()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .w_full()
        // Pane 1: Narrow Space Rail (non-scrolling outer shell with dedicated inner scrollable Space list)
        .child(
            div()
                .id("layout-a-space-rail")
                .w(px(spacing::SPACE_RAIL_WIDTH))
                .flex_shrink_0()
                .h_full()
                .py(px(spacing::SPACE_3))
                .bg(mono_rgb(palette::BG_VOID))
                .border_r_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .children(dm_space_tiles)
                .when(has_dm_bucket, |rail| {
                    rail.child(
                        div()
                            .flex_shrink_0()
                            .w(px(28.0))
                            .h(px(1.0))
                            .my(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::BORDER_SUBTLE)),
                    )
                })
                .child(
                    div()
                        .id("layout-a-space-rail-list")
                        .w_full()
                        .min_h_0()
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .children(regular_space_tiles),
                )
                .child(create_space_tile),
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
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_SM))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child(SharedString::from(active_space_title)),
                        )
                        .when(show_customize_space, |hdr| {
                            hdr.child(
                                mono_toggle_button(
                                    "layout-a-customize-space-btn",
                                    "[*]",
                                    space_header_active,
                                )
                                .px(px(6.0))
                                .py(px(1.0))
                                .flex_shrink_0()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_space_header_actions_menu(
                                            active_space_id_for_menu.clone(),
                                            active_space_title_for_menu.clone(),
                                            f32::from(ev.position.x),
                                            f32::from(ev.position.y),
                                            cx,
                                        );
                                    }),
                                ),
                            )
                        }),
                )
                .child(render_sidebar_quick_switcher_trigger(
                    "layout-a-quick-switcher-btn",
                    quick_switcher_open,
                    cx,
                ))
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
                        .children(pending_invites_section)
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
                        this.dispatch(CoreCommand::AcceptInvite {
                            room_id: room_id_join.clone(),
                        });
                    })),
                )
                .child(
                    mono_ghost_button(
                        SharedString::from(format!("layout-a-decline-{}", room.id)),
                        "×",
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.dispatch(CoreCommand::DeclineInvite {
                            room_id: room_id_decline.clone(),
                        });
                    })),
                ),
        )
        .into_any_element()
}

/// Resolves the sidebar header title, normalizing the synthetic DM bucket to `DIRECT MESSAGES`.
pub fn resolve_sidebar_space_title(
    active_space_id: &str,
    active_space: Option<&SpaceItem>,
) -> String {
    if active_space_id == SYNTHETIC_DM_SPACE_ID
        || active_space.is_some_and(|s| s.is_synthetic_dm_bucket)
    {
        "DIRECT MESSAGES".to_owned()
    } else {
        active_space
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "Spaces".to_owned())
    }
}

/// Returns `true` when the sidebar header should render the `[*]` Customize Space trigger.
/// Shown only for real Matrix Spaces; hidden for `SYNTHETIC_DM_SPACE_ID` or an empty active Space.
pub fn should_show_customize_space_button(
    active_space_id: &str,
    active_space: Option<&SpaceItem>,
) -> bool {
    !active_space_id.is_empty()
        && active_space_id != SYNTHETIC_DM_SPACE_ID
        && active_space.is_some_and(|space| !space.is_synthetic_dm_bucket)
}

fn render_create_space_tile(is_open: bool, cx: &mut Context<RatrixShell>) -> AnyElement {
    let (bg, fg, border_col) = if is_open {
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
        .id("layout-a-create-space-btn")
        .cursor_pointer()
        .w(px(spacing::SPACE_TILE_SIZE))
        .h(px(spacing::SPACE_TILE_SIZE))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(mono_rgb(bg))
        .text_color(mono_rgb(fg))
        .when(is_open, |el| {
            el.border_2().border_color(mono_rgb(border_col))
        })
        .when(!is_open, |el| {
            el.border_1().border_color(mono_rgb(border_col)).hover(|s| {
                s.bg(mono_rgb(palette::BG_HOVER))
                    .text_color(mono_rgb(palette::PURE_WHITE))
                    .border_color(mono_rgb(palette::BORDER_STRONG))
            })
        })
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_create_space_modal(window, cx);
        }))
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_MD))
                .font_weight(FontWeight::BOLD)
                .child("+"),
        )
        .into_any_element()
}

/// Orders rooms for the active Space sidebar in exact MSC1772 `SpaceItem::child_room_ids` order,
/// appending any fallback rooms whose `space_id == active_space_id` if not already listed.
pub fn ordered_rooms_for_space<'a>(
    active_space_id: &str,
    active_space: Option<&SpaceItem>,
    rooms: &'a [RoomItem],
    is_dm_view: bool,
) -> Vec<&'a RoomItem> {
    if is_dm_view || active_space_id.is_empty() || active_space_id == SYNTHETIC_DM_SPACE_ID {
        return rooms
            .iter()
            .filter(|r| r.space_id == active_space_id)
            .collect();
    }

    let mut ordered = Vec::new();
    let mut seen = HashSet::new();
    if let Some(space) = active_space {
        for child_id in &space.child_room_ids {
            if let Some(room) = rooms.iter().find(|r| &r.id == child_id) {
                if seen.insert(room.id.as_str()) {
                    ordered.push(room);
                }
            }
        }
    }
    for room in rooms {
        if room.space_id == active_space_id && seen.insert(room.id.as_str()) {
            ordered.push(room);
        }
    }
    ordered
}

fn partition_space_rail(spaces: &[SpaceItem]) -> (Vec<&SpaceItem>, Vec<&SpaceItem>) {
    let mut dm_spaces = Vec::new();
    let mut regular_spaces = Vec::new();
    for space in spaces {
        if space.is_synthetic_dm_bucket || space.id == SYNTHETIC_DM_SPACE_ID {
            dm_spaces.push(space);
        } else {
            regular_spaces.push(space);
        }
    }
    (dm_spaces, regular_spaces)
}

/// Partitioned sidebar section pairing joined rooms with optional unjoined Space child previews.
#[derive(Debug, PartialEq, Eq)]
pub struct SidebarSection<'a> {
    pub header: &'static str,
    pub joined: Vec<&'a RoomItem>,
    pub unjoined: Vec<&'a SpaceChildPreview>,
}

impl SidebarSection<'_> {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.joined.is_empty() && self.unjoined.is_empty()
    }
}

/// Returns unjoined Space child previews for a real Space in server/MSC1772 order.
///
/// Returns an empty vector when viewing Direct Messages (`SYNTHETIC_DM_SPACE_ID` or synthetic DM
/// bucket) or when `active_space_id` is empty.
pub(crate) fn collect_unjoined_space_previews<'a>(
    active_space_id: &str,
    is_dm_view: bool,
    previews: &'a [SpaceChildPreview],
) -> Vec<&'a SpaceChildPreview> {
    if is_dm_view || active_space_id.is_empty() || active_space_id == SYNTHETIC_DM_SPACE_ID {
        return Vec::new();
    }
    previews.iter().collect()
}

#[inline]
pub(crate) fn format_unjoined_preview_label(preview: &SpaceChildPreview) -> String {
    if preview.is_voice {
        format!("◈ {}", preview.name)
    } else {
        format!("# {}", preview.name)
    }
}

pub fn partition_sidebar_sections_with_unjoined<'a>(
    active_space_id: &str,
    is_dm_view: bool,
    rooms: impl Iterator<Item = &'a RoomItem>,
    unjoined_previews: &'a [SpaceChildPreview],
) -> Vec<SidebarSection<'a>> {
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
        } else {
            first_group.push(room);
        }
    }

    let mut sections = Vec::new();
    if !invited.is_empty() {
        sections.push(SidebarSection {
            header: "INVITES",
            joined: invited,
            unjoined: Vec::new(),
        });
    }

    if is_dm_view {
        sections.push(SidebarSection {
            header: "DIRECT MESSAGES",
            joined: first_group,
            unjoined: Vec::new(),
        });
        if !second_group.is_empty() {
            sections.push(SidebarSection {
                header: "ROOMS",
                joined: second_group,
                unjoined: Vec::new(),
            });
        }
    } else {
        sections.push(SidebarSection {
            header: "CHANNELS",
            joined: first_group,
            unjoined: collect_unjoined_space_previews(
                active_space_id,
                is_dm_view,
                unjoined_previews,
            ),
        });
    }
    sections
}

#[cfg(test)]
fn partition_sidebar_sections<'a>(
    is_dm_view: bool,
    rooms: impl Iterator<Item = &'a RoomItem>,
) -> Vec<(&'static str, Vec<&'a RoomItem>)> {
    let space_id = if is_dm_view {
        SYNTHETIC_DM_SPACE_ID
    } else {
        "!space:example.org"
    };
    partition_sidebar_sections_with_unjoined(space_id, is_dm_view, rooms, &[])
        .into_iter()
        .map(|section| (section.header, section.joined))
        .collect()
}

pub(crate) fn render_empty_section_note(label: &'static str) -> AnyElement {
    div()
        .px(px(spacing::SPACE_3))
        .py(px(spacing::SPACE_1))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_2XS))
        .text_color(mono_rgb(palette::TEXT_MUTED))
        .child(label)
        .into_any_element()
}

pub(crate) fn render_new_dm_plus_button(
    is_open: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    mono_toggle_button("layout-a-new-dm-btn", "+", is_open)
        .px(px(6.0))
        .py(px(1.0))
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_dm_modal(window, cx);
        }))
        .into_any_element()
}

pub(crate) fn render_add_room_plus_button(
    is_open: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    mono_toggle_button("layout-a-add-room-btn", "+", is_open)
        .px(px(6.0))
        .py(px(1.0))
        .on_click(cx.listener(|this, _, window, cx| {
            this.open_room_modal(window, cx);
        }))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_text_room_row(
    shell: &mut RatrixShell,
    room: &RoomItem,
    active_room_id: &str,
    is_muted: bool,
    has_draft: bool,
    call_active: bool,
    active_call_room_id: Option<&str>,
    live_call_count: usize,
    participants: &[CallParticipantBadge],
    open_mixer_participant_id: Option<&str>,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let is_active = room.id == active_room_id;
    let is_call_live = call_active && active_call_room_id == Some(room.id.as_str());
    let room_id = room.id.clone();
    let room_id_ctx = room.id.clone();
    let is_direct = room.is_direct;
    let label = format_room_label(room);
    let label_ctx = label.clone();

    let (bg, fg) = if is_active {
        (palette::BG_HOVER, palette::PURE_WHITE)
    } else if live_call_count > 0 {
        (palette::BG_ELEVATED, palette::PURE_WHITE)
    } else {
        (palette::BG_ELEVATED, palette::TEXT_SECONDARY)
    };

    let dm_avatar = if room.is_direct {
        Some(mono_avatar_tile(derive_monogram_initials(&room.name), 28.0))
    } else {
        None
    };

    let channel_row = div()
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
            this.composer_input
                .update(cx, |input, cx| input.focus(window, cx));
        }))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                this.open_sidebar_room_context_menu(
                    room_id_ctx.clone(),
                    label_ctx.clone(),
                    is_direct,
                    f32::from(ev.position.x),
                    f32::from(ev.position.y),
                    cx,
                );
            }),
        )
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
                        .when(is_active || is_call_live, |el| {
                            el.font_weight(FontWeight::BOLD)
                        })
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
                .when(has_draft, |meta| {
                    meta.child(
                        div()
                            .px(px(spacing::SPACE_MICRO))
                            .border_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child("[DRAFT]"),
                    )
                })
                .when(live_call_count > 0, |meta| {
                    meta.child(render_sidebar_active_call_pill(live_call_count))
                })
                .when(live_call_count > 0 && !call_active, |meta| {
                    meta.child(render_sidebar_quick_join_button("layout-a", &room.id, cx))
                })
                .when(is_muted, |meta| {
                    meta.child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child("MUTED"),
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
        );

    let Some(nested_participants) = render_sidebar_nested_call_participants(
        shell,
        "layout-a",
        &room.id,
        participants,
        open_mixer_participant_id,
        false,
        cx,
    ) else {
        return channel_row.into_any_element();
    };

    div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(channel_row)
        .child(nested_participants)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_voice_room_row(
    shell: &mut RatrixShell,
    room: &RoomItem,
    active_room_id: &str,
    is_muted: bool,
    has_draft: bool,
    call_active: bool,
    active_call_room_id: Option<&str>,
    live_call_count: usize,
    participants: &[CallParticipantBadge],
    open_mixer_participant_id: Option<&str>,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let is_active = room.id == active_room_id;
    let is_call_live = call_active && active_call_room_id == Some(room.id.as_str());
    let room_id = room.id.clone();
    let room_id_ctx = room.id.clone();
    let is_direct = room.is_direct;
    let label = format!("◈ {}", room.name);
    let label_ctx = format_room_label(room);

    let (bg, fg) = if is_active {
        (palette::BG_HOVER, palette::PURE_WHITE)
    } else if is_call_live || live_call_count > 0 {
        (palette::BG_ELEVATED, palette::PURE_WHITE)
    } else {
        (palette::BG_ELEVATED, palette::TEXT_SECONDARY)
    };

    let channel_row = div()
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
        .on_click(cx.listener(move |this, ev: &ClickEvent, _, _| {
            this.dispatch(CoreCommand::SelectRoom(room_id.clone()));
            this.maybe_join_voice_on_double_click(&room_id, true, ev.click_count());
        }))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                this.open_sidebar_room_context_menu(
                    room_id_ctx.clone(),
                    label_ctx.clone(),
                    is_direct,
                    f32::from(ev.position.x),
                    f32::from(ev.position.y),
                    cx,
                );
            }),
        )
        .child(
            div()
                .min_w_0()
                .flex_1()
                .truncate()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_SM))
                .when(is_active || is_call_live || live_call_count > 0, |el| {
                    el.font_weight(FontWeight::BOLD)
                })
                .child(SharedString::from(label)),
        )
        .when(has_draft, |row| {
            row.child(
                div()
                    .flex_shrink_0()
                    .px(px(spacing::SPACE_MICRO))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                    .child("[DRAFT]"),
            )
        })
        .when(is_muted, |row| {
            row.child(
                div()
                    .flex_shrink_0()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child("MUTED"),
            )
        })
        .when(live_call_count > 0, |row| {
            row.child(render_sidebar_active_call_pill(live_call_count))
        })
        .when(live_call_count > 0 && !call_active, |row| {
            row.child(render_sidebar_quick_join_button("layout-a", &room.id, cx))
        });

    let Some(nested_participants) = render_sidebar_nested_call_participants(
        shell,
        "layout-a",
        &room.id,
        participants,
        open_mixer_participant_id,
        false,
        cx,
    ) else {
        return channel_row.into_any_element();
    };

    div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(channel_row)
        .child(nested_participants)
        .into_any_element()
}

pub(crate) fn render_unjoined_space_room_row(
    preview: &SpaceChildPreview,
    is_knocked: bool,
    id_prefix: &'static str,
    label_text_size: f32,
    row_gap: f32,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let room_id_row = preview.room_id.clone();
    let via_row = preview.via.clone();
    let room_id_btn = preview.room_id.clone();
    let via_btn = preview.via.clone();
    let is_knock_only = matches!(preview.join_rule, Some(RoomJoinRuleMode::Knock));
    let label = format_unjoined_preview_label(preview);
    let badge_text = if is_knocked {
        "[REQUESTED]"
    } else if is_knock_only {
        "[ASK TO JOIN]"
    } else {
        "[JOIN]"
    };

    div()
        .id(SharedString::from(format!(
            "{id_prefix}-unjoined-{}",
            preview.room_id
        )))
        .when(!is_knocked, |el| el.cursor_pointer())
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .bg(mono_rgb(palette::BG_ELEVATED))
        .text_color(mono_rgb(palette::TEXT_MUTED))
        .when(!is_knocked, |el| {
            el.hover(|s| {
                s.bg(mono_rgb(palette::BG_HOVER))
                    .text_color(mono_rgb(palette::PURE_WHITE))
            })
            .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
            .on_click(cx.listener(move |this, _, _, _| {
                if is_knock_only {
                    this.dispatch(CoreCommand::KnockRoom {
                        room_id_or_alias: room_id_row.clone(),
                        via: via_row.clone(),
                        reason: None,
                    });
                } else {
                    this.dispatch(CoreCommand::JoinSpaceRoom {
                        room_id: room_id_row.clone(),
                        via: via_row.clone(),
                    });
                }
            }))
        })
        .flex()
        .items_center()
        .justify_between()
        .gap(px(row_gap))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .truncate()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(label_text_size))
                .child(SharedString::from(label)),
        )
        .child(
            div()
                .id(SharedString::from(format!(
                    "{id_prefix}-unjoined-join-{}",
                    preview.room_id
                )))
                .flex_shrink_0()
                .when(!is_knocked, |el| el.cursor_pointer())
                .px(px(spacing::SPACE_1))
                .py(px(1.0))
                .bg(mono_rgb(palette::BG_BASE))
                .text_color(mono_rgb(if is_knocked {
                    palette::TEXT_MUTED
                } else {
                    palette::TEXT_SECONDARY
                }))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .when(!is_knocked, |el| {
                    el.hover(|s| {
                        s.bg(mono_rgb(palette::BG_HOVER))
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .border_color(mono_rgb(palette::BORDER_STRONG))
                    })
                    .active(|s| {
                        s.bg(mono_rgb(palette::BG_VOID))
                            .border_color(mono_rgb(palette::BORDER_STRONG))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if is_knock_only {
                            this.dispatch(CoreCommand::KnockRoom {
                                room_id_or_alias: room_id_btn.clone(),
                                via: via_btn.clone(),
                                reason: None,
                            });
                        } else {
                            this.dispatch(CoreCommand::JoinSpaceRoom {
                                room_id: room_id_btn.clone(),
                                via: via_btn.clone(),
                            });
                        }
                    }))
                })
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .line_height(px(typography::LINE_HEIGHT_COMPACT))
                        .whitespace_nowrap()
                        .child(badge_text),
                ),
        )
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

    fn make_space(id: &str, name: &str, code: &str, is_synthetic_dm_bucket: bool) -> SpaceItem {
        SpaceItem {
            id: id.to_owned(),
            name: name.to_owned(),
            code: code.to_owned(),
            is_synthetic_dm_bucket,
            child_room_ids: Vec::new(),
        }
    }

    fn make_preview(space_id: &str, name: &str, is_voice: bool) -> SpaceChildPreview {
        SpaceChildPreview {
            room_id: format!("!{name}:example.org"),
            space_id: space_id.to_owned(),
            name: name.to_owned(),
            topic: String::new(),
            is_voice,
            via: vec!["example.org".to_owned()],
            member_count: Some(3),
            join_rule: None,
        }
    }

    #[test]
    fn dm_view_exposes_direct_messages_header_even_with_zero_dms() {
        let empty: [RoomItem; 0] = [];
        let sections = partition_sidebar_sections(true, empty.iter());
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].0, "DIRECT MESSAGES");
        assert!(sections[0].1.is_empty());
    }

    #[test]
    fn dm_view_shows_only_direct_messages_header_when_only_dms_exist() {
        let rooms = [make_room("Sam", RoomKind::Text, true, false)];
        let sections = partition_sidebar_sections(true, rooms.iter());
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].0, "DIRECT MESSAGES");
        assert_eq!(sections[0].1.len(), 1);
        assert_eq!(sections[0].1[0].name, "Sam");
    }

    #[test]
    fn dm_view_labels_unparented_non_dm_rooms_as_rooms() {
        let rooms = [
            make_room("Sam", RoomKind::Text, true, false),
            make_room("ungrouped", RoomKind::Text, false, false),
        ];
        let sections = partition_sidebar_sections(true, rooms.iter());
        let headers: Vec<&str> = sections.iter().map(|(h, _)| *h).collect();
        assert_eq!(headers, vec!["DIRECT MESSAGES", "ROOMS"]);
        assert_eq!(sections[0].1.len(), 1);
        assert_eq!(sections[1].1.len(), 1);
        assert_eq!(sections[1].1[0].name, "ungrouped");

        // Even with 0 DMs, DIRECT MESSAGES remains above unparented ROOMS.
        let unparented_only = [make_room("orphan", RoomKind::Text, false, false)];
        let sections_no_dm = partition_sidebar_sections(true, unparented_only.iter());
        let headers_no_dm: Vec<&str> = sections_no_dm.iter().map(|(h, _)| *h).collect();
        assert_eq!(headers_no_dm, vec!["DIRECT MESSAGES", "ROOMS"]);
        assert!(sections_no_dm[0].1.is_empty());
        assert_eq!(sections_no_dm[1].1.len(), 1);
    }

    #[test]
    fn space_view_renders_single_unified_channels_section_preserving_order() {
        // 0 rooms still exposes CHANNELS cleanly so users can click '+'.
        let empty: [RoomItem; 0] = [];
        let empty_sections = partition_sidebar_sections(false, empty.iter());
        assert_eq!(empty_sections.len(), 1);
        assert_eq!(empty_sections[0].0, "CHANNELS");
        assert!(empty_sections[0].1.is_empty());

        // Text-only space uses CHANNELS.
        let text_only = [make_room("general", RoomKind::Text, false, false)];
        let sections_text = partition_sidebar_sections(false, text_only.iter());
        let headers_text: Vec<&str> = sections_text.iter().map(|(h, _)| *h).collect();
        assert_eq!(headers_text, vec!["CHANNELS"]);
        assert_eq!(sections_text[0].1.len(), 1);

        // Voice-only space uses CHANNELS.
        let voice_only = [make_room("Lounge", RoomKind::Voice, false, false)];
        let sections_voice = partition_sidebar_sections(false, voice_only.iter());
        let headers_voice: Vec<&str> = sections_voice.iter().map(|(h, _)| *h).collect();
        assert_eq!(headers_voice, vec!["CHANNELS"]);
        assert_eq!(sections_voice[0].1.len(), 1);

        // Mixed text and voice remain in exact input order inside a single CHANNELS section.
        let mixed = [
            make_room("Lounge", RoomKind::Voice, false, false),
            make_room("general", RoomKind::Text, false, false),
            make_room("dev", RoomKind::Text, false, false),
        ];
        let sections_mixed = partition_sidebar_sections(false, mixed.iter());
        let headers_mixed: Vec<&str> = sections_mixed.iter().map(|(h, _)| *h).collect();
        assert_eq!(headers_mixed, vec!["CHANNELS"]);
        let names: Vec<&str> = sections_mixed[0]
            .1
            .iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(names, vec!["Lounge", "general", "dev"]);
    }

    #[test]
    fn space_unified_channels_preserves_msc1772_voice_before_text_order() {
        let mut space = make_space("!ops:example.org", "Ops", "OP", false);
        space.child_room_ids = vec![
            "!voice-stage:example.org".to_owned(),
            "!general:example.org".to_owned(),
        ];

        let mut text_room = make_room("general", RoomKind::Text, false, false);
        text_room.id = "!general:example.org".to_owned();
        text_room.space_id = "!ops:example.org".to_owned();

        let mut voice_room = make_room("Voice Stage", RoomKind::Voice, false, false);
        voice_room.id = "!voice-stage:example.org".to_owned();
        voice_room.space_id = "!ops:example.org".to_owned();

        // Store rooms as [Text, Voice] in `state.rooms` to prove `child_room_ids` governs order.
        let rooms = vec![text_room, voice_room];
        let ordered = ordered_rooms_for_space("!ops:example.org", Some(&space), &rooms, false);
        let sections = partition_sidebar_sections_with_unjoined(
            "!ops:example.org",
            false,
            ordered.into_iter(),
            &[],
        );

        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].header, "CHANNELS");
        let channel_kinds_and_ids: Vec<(RoomKind, &str)> = sections[0]
            .joined
            .iter()
            .map(|r| (r.kind, r.id.as_str()))
            .collect();
        assert_eq!(
            channel_kinds_and_ids,
            vec![
                (RoomKind::Voice, "!voice-stage:example.org"),
                (RoomKind::Text, "!general:example.org"),
            ]
        );
    }

    #[test]
    fn space_rail_partitions_guaranteed_dm_bucket_at_index_zero_from_regular_spaces() {
        let spaces = vec![
            make_space(SYNTHETIC_DM_SPACE_ID, "Direct Messages", "DM", true),
            make_space("!space1:example.org", "Ratrix", "RX", false),
            make_space("!space2:example.org", "Rust", "RS", false),
        ];
        let (dm_spaces, regular_spaces) = partition_space_rail(&spaces);
        assert_eq!(dm_spaces.len(), 1);
        assert_eq!(dm_spaces[0].id, SYNTHETIC_DM_SPACE_ID);
        assert_eq!(regular_spaces.len(), 2);
        assert_eq!(regular_spaces[0].id, "!space1:example.org");
        assert_eq!(regular_spaces[1].id, "!space2:example.org");
    }

    #[test]
    fn customize_space_button_visible_only_for_real_spaces() {
        let dm_space = make_space(SYNTHETIC_DM_SPACE_ID, "Direct Messages", "DM", true);
        let real_space = make_space("!space1:example.org", "Ratrix", "RX", false);

        assert!(should_show_customize_space_button(
            &real_space.id,
            Some(&real_space)
        ));
        assert!(!should_show_customize_space_button(
            SYNTHETIC_DM_SPACE_ID,
            Some(&dm_space)
        ));
        assert!(!should_show_customize_space_button("", None));
        assert!(!should_show_customize_space_button(
            "!missing:example.org",
            None
        ));
        assert!(!should_show_customize_space_button(
            "!synthetic-override:example.org",
            Some(&dm_space)
        ));
    }

    #[test]
    fn ordered_rooms_for_space_follows_msc1772_child_room_ids_order() {
        let mut space = make_space("!ops:example.org", "Ops", "OP", false);
        space.child_room_ids = vec![
            "!second:example.org".to_owned(),
            "!first:example.org".to_owned(),
        ];

        let mut r1 = make_room("first", RoomKind::Text, false, false);
        r1.id = "!first:example.org".to_owned();
        r1.space_id = "!ops:example.org".to_owned();
        let mut r2 = make_room("second", RoomKind::Text, false, false);
        r2.id = "!second:example.org".to_owned();
        r2.space_id = "!ops:example.org".to_owned();
        let mut r3 = make_room("extra", RoomKind::Voice, false, false);
        r3.id = "!extra:example.org".to_owned();
        r3.space_id = "!ops:example.org".to_owned();

        let rooms = vec![r1, r2, r3];
        let ordered = ordered_rooms_for_space("!ops:example.org", Some(&space), &rooms, false);
        let ids: Vec<&str> = ordered.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "!second:example.org",
                "!first:example.org",
                "!extra:example.org"
            ]
        );
    }

    #[test]
    fn real_space_unjoined_previews_populate_unified_channels_section_in_order() {
        let space_id = "!ops:example.org";
        let previews = [
            make_preview(space_id, "lounge", true),
            make_preview(space_id, "general", false),
            make_preview(space_id, "alerts", false),
        ];

        let collected = collect_unjoined_space_previews(space_id, false, &previews);
        assert_eq!(collected.len(), 3);
        assert_eq!(format_unjoined_preview_label(collected[0]), "◈ lounge");
        assert_eq!(format_unjoined_preview_label(collected[1]), "# general");
        assert_eq!(format_unjoined_preview_label(collected[2]), "# alerts");

        let empty_joined: [RoomItem; 0] = [];
        let voice_only_previews = [make_preview(space_id, "war-room", true)];
        let voice_sections = partition_sidebar_sections_with_unjoined(
            space_id,
            false,
            empty_joined.iter(),
            &voice_only_previews,
        );
        let voice_headers: Vec<&str> = voice_sections.iter().map(|s| s.header).collect();
        assert_eq!(voice_headers, vec!["CHANNELS"]);
        assert!(voice_sections[0].joined.is_empty());
        assert_eq!(voice_sections[0].unjoined.len(), 1);
        assert_eq!(voice_sections[0].unjoined[0].name, "war-room");

        let text_only_previews = [make_preview(space_id, "announcements", false)];
        let text_sections = partition_sidebar_sections_with_unjoined(
            space_id,
            false,
            empty_joined.iter(),
            &text_only_previews,
        );
        let text_headers: Vec<&str> = text_sections.iter().map(|s| s.header).collect();
        assert_eq!(text_headers, vec!["CHANNELS"]);
        assert!(text_sections[0].joined.is_empty());
        assert_eq!(text_sections[0].unjoined.len(), 1);
        assert!(!text_sections[0].is_empty());
    }

    #[test]
    fn dm_view_returns_zero_unjoined_space_previews() {
        let previews = [
            make_preview(SYNTHETIC_DM_SPACE_ID, "general", false),
            make_preview(SYNTHETIC_DM_SPACE_ID, "lounge", true),
        ];

        let dm_previews = collect_unjoined_space_previews(SYNTHETIC_DM_SPACE_ID, true, &previews);
        assert!(dm_previews.is_empty());

        // Even if is_dm_view were passed as false, SYNTHETIC_DM_SPACE_ID and empty space IDs
        // never expose unjoined Space previews.
        let synthetic_previews =
            collect_unjoined_space_previews(SYNTHETIC_DM_SPACE_ID, false, &previews);
        assert!(synthetic_previews.is_empty());

        let empty_previews = collect_unjoined_space_previews("", false, &previews);
        assert!(empty_previews.is_empty());

        let dms = [make_room("Sam", RoomKind::Text, true, false)];
        let sections = partition_sidebar_sections_with_unjoined(
            SYNTHETIC_DM_SPACE_ID,
            true,
            dms.iter(),
            &previews,
        );
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].header, "DIRECT MESSAGES");
        assert_eq!(sections[0].joined.len(), 1);
        assert!(sections[0].unjoined.is_empty());
    }

    #[test]
    fn sidebar_space_title_normalizes_synthetic_dm_bucket_to_direct_messages() {
        let dm_space = make_space(SYNTHETIC_DM_SPACE_ID, "DIRECT & UNGROUPED", "DM", true);
        let real_space = make_space("!space1:example.org", "Ratrix", "RX", false);

        assert_eq!(
            resolve_sidebar_space_title(SYNTHETIC_DM_SPACE_ID, Some(&dm_space)),
            "DIRECT MESSAGES"
        );
        assert_eq!(
            resolve_sidebar_space_title("!any:example.org", Some(&dm_space)),
            "DIRECT MESSAGES"
        );
        assert_eq!(
            resolve_sidebar_space_title("!space1:example.org", Some(&real_space)),
            "Ratrix"
        );
        assert_eq!(resolve_sidebar_space_title("", None), "Spaces");
    }
}
