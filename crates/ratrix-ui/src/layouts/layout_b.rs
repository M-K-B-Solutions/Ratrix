//! Layout B — Voice-First Stage + Collapsible Chat Drawer (`SPEC.md` §5.4).
//!
//! Structure:
//! - Active call: `[Compact Left Room Rail] | [Dominant Central Call/Screenshare Stage + HUD] | [Collapsible Right Chat Drawer]`
//! - Idle (no active call): `[Compact Left Room Rail] | [Full-Width Chat Pane]`

use std::{cell::RefCell, collections::HashMap};

use gpui::{
    div, prelude::*, px, relative, AnyElement, ClickEvent, Context, CursorStyle, Entity, EntityId,
    FontWeight, MouseButton, MouseDownEvent, SharedString, StyleRefinement, WeakEntity, Window,
};
use ratrix_core::{
    state::current_unix_ms, CoreCommand, RoomItem, RoomKind, RoomNotificationMode,
    SYNTHETIC_DM_SPACE_ID,
};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    composer_state::should_show_room_draft_badge,
    layouts::{
        layout_a::{
            cached_sidebar_room_indices, clear_sidebar_room_list_cache,
            partition_sidebar_sections_with_unjoined, render_empty_section_note,
            render_unjoined_space_room_row, resolve_sidebar_space_title,
            should_show_customize_space_button, SidebarCacheGate,
        },
        shared::{
            clamp_layout_b_drawer_width, count_direct_pending_invites, format_room_label,
            render_bottom_user_bar, render_pending_invites_section, render_room_chat_pane,
            render_sidebar_active_call_pill, render_sidebar_incoming_call_badge,
            render_sidebar_nested_call_participants, render_sidebar_quick_join_button,
            render_sidebar_quick_switcher_trigger, render_sidebar_section, CallUiVisibility,
            RESIZE_SPLITTER_THICKNESS_PX,
        },
    },
    rtc_bridge::UiCallConnectionState,
    shell::RatrixShell,
    style::{mono_avatar_tile, mono_rgb, mono_toggle_button, render_status_square},
    timeline_state::derive_monogram_initials,
    views::call_stage::{
        cached_room_call_participants, clear_room_call_participants_cache, render_call_stage,
    },
};

/// Cached GPUI 0.3 view wrapping Layout B's non-focused compact left room rail (excluding the
/// tiny uncached bottom user/RTT bar so 1 Hz RTT jitter never invalidates the compact room list).
///
/// Subscribes to `RatrixShell` via `cx.observe` gated by [`SidebarCacheGate`] so `VideoViewport`
/// 60 Hz ticks and unrelated shell/telemetry updates never dirty or rebuild the compact room rail.
struct CachedLayoutBSidebar {
    shell: WeakEntity<RatrixShell>,
    gate: SidebarCacheGate,
}

impl gpui::Render for CachedLayoutBSidebar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(shell) = self.shell.upgrade() else {
            return div().into_any_element();
        };
        self.gate
            .seed_from_shell_if_needed(shell.read(cx), current_unix_ms());
        shell.update(cx, |shell, shell_cx| {
            render_layout_b_sidebar_contents(shell, shell_cx)
        })
    }
}

fn layout_b_sidebar_cached_style() -> StyleRefinement {
    let mut style = StyleRefinement::default();
    style.size.width = Some(relative(1.0).into());
    style.size.height = Some(relative(1.0).into());
    style
}

thread_local! {
    static LAYOUT_B_CACHED_SIDEBARS: RefCell<HashMap<EntityId, Entity<CachedLayoutBSidebar>>> =
        RefCell::new(HashMap::new());
}

/// Forces Layout B's cached compact left room rail entity to re-render after a live theme reload
/// without perturbing the O(1) `SidebarCacheGate` fast-path.
pub(crate) fn notify_layout_b_cached_sidebar(shell_id: EntityId, cx: &mut gpui::App) {
    let sidebar = LAYOUT_B_CACHED_SIDEBARS.with(|map| map.borrow().get(&shell_id).cloned());
    if let Some(sidebar) = sidebar {
        sidebar.update(cx, |_, cx| cx.notify());
    }
}

fn get_or_create_layout_b_sidebar(cx: &mut Context<RatrixShell>) -> Entity<CachedLayoutBSidebar> {
    let shell_id = cx.entity_id();
    if let Some(existing) =
        LAYOUT_B_CACHED_SIDEBARS.with(|map| map.borrow().get(&shell_id).cloned())
    {
        return existing;
    }
    let shell_entity = cx.entity();
    let shell_weak = shell_entity.downgrade();
    let sidebar = cx.new(move |sidebar_cx| {
        sidebar_cx
            .observe(
                &shell_entity,
                |sidebar: &mut CachedLayoutBSidebar, shell, cx| {
                    if sidebar
                        .gate
                        .observe_shell(shell.read(cx), current_unix_ms())
                    {
                        cx.notify();
                    }
                },
            )
            .detach();
        CachedLayoutBSidebar {
            shell: shell_weak,
            gate: SidebarCacheGate::new(),
        }
    });
    LAYOUT_B_CACHED_SIDEBARS.with(|map| {
        map.borrow_mut().insert(shell_id, sidebar.clone());
    });
    cx.on_release(move |_, _| {
        LAYOUT_B_CACHED_SIDEBARS.with(|map| {
            map.borrow_mut().remove(&shell_id);
        });
        clear_sidebar_room_list_cache();
        clear_room_call_participants_cache();
    })
    .detach();
    sidebar
}

/// Returns `true` when Layout B should display the central Call Stage + collapsible drawer split,
/// and `false` when idle so the chat pane expands to fill the full main workspace width.
#[inline]
pub const fn layout_b_shows_call_stage(connection: &UiCallConnectionState) -> bool {
    connection.is_active()
}

pub fn render_layout_b(
    shell: &mut RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state_arc();
    let rtc = shell.rtc_state_arc();
    let drawer_open = state.right_chat_drawer_open;
    let show_call_stage = layout_b_shows_call_stage(&rtc.connection);
    let drawer_width_px = clamp_layout_b_drawer_width(shell.layout_b_drawer_width_px);
    let drawer_dragging = shell.is_dragging_layout_b_drawer();

    let cached_sidebar = get_or_create_layout_b_sidebar(cx);

    let is_voice_room = state
        .active_room()
        .is_some_and(|r| r.kind == RoomKind::Voice);
    let call_vis = CallUiVisibility::compute_with_media(
        state.layout,
        rtc.connection.is_active(),
        shell.call_stage_override,
        shell.has_active_call_video(),
        &state.active_room_id,
        rtc.active_room_id.as_deref(),
        is_voice_room,
    );
    // Keep the bottom user / mini call status bar uncached so live 1 Hz RTT updates cleanly
    // without invalidating or rebuilding the cached compact room rail.
    let bottom_bar = render_bottom_user_bar(shell, "layout-b", call_vis, cx);

    // Keep Call Stage and right chat drawer (with focused composer input) uncached.
    let main_workspace: Vec<AnyElement> = if show_call_stage {
        let drawer_toggle_btn = mono_toggle_button("layout-b-toggle-drawer", "Chat", drawer_open)
            .on_click(cx.listener(|this, _, _, _| {
                this.dispatch(CoreCommand::ToggleRightChatDrawer);
            }))
            .into_any_element();
        let call_stage = render_call_stage(shell, Some(drawer_toggle_btn), cx);
        let mut panes = vec![call_stage];
        if drawer_open {
            panes.push(
                div()
                    .id("layout-b-drawer-resize-splitter")
                    .w(px(RESIZE_SPLITTER_THICKNESS_PX))
                    .h_full()
                    .flex_shrink_0()
                    .cursor(CursorStyle::ResizeColumn)
                    .bg(mono_rgb(if drawer_dragging {
                        palette::PURE_WHITE
                    } else {
                        palette::BORDER_STRONG
                    }))
                    .hover(|s| s.bg(mono_rgb(palette::PURE_WHITE)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.start_layout_b_drawer_resize(f32::from(ev.position.x), cx);
                        }),
                    )
                    .into_any_element(),
            );
            panes.push(
                div()
                    .w(px(drawer_width_px))
                    .flex_shrink_0()
                    .h_full()
                    .border_l_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .flex()
                    .flex_col()
                    .child(render_room_chat_pane(shell, true, window, cx))
                    .into_any_element(),
            );
        }
        panes
    } else {
        vec![render_room_chat_pane(shell, false, window, cx)]
    };

    div()
        .flex()
        .flex_row()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .w_full()
        .child(
            div()
                .w(px(spacing::COMPACT_RAIL_WIDTH))
                .flex_shrink_0()
                .h_full()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_r_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .child(cached_sidebar.cached(layout_b_sidebar_cached_style())),
                )
                .child(bottom_bar),
        )
        .children(main_workspace)
        .into_any_element()
}

fn render_layout_b_sidebar_contents(
    shell: &mut RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state_arc();
    let rtc = shell.rtc_state_arc();
    let now_ms = current_unix_ms();
    let active_space_id = state.active_space_id.clone();
    let active_room_id = state.active_room_id.clone();
    let active_call_room_id = rtc.active_room_id.clone();
    let call_active = rtc.connection.is_active();
    let show_call_stage = layout_b_shows_call_stage(&rtc.connection);
    let local_speaking = shell.mic_meter().gate_open;
    let open_mixer_participant_id = shell
        .participant_mixer_popover
        .as_ref()
        .map(|p| p.participant_id.clone());

    let active_space_title = resolve_sidebar_space_title(&active_space_id, state.active_space());
    let active_space_title_for_menu = active_space_title.clone();
    let active_space_id_for_menu = active_space_id.clone();
    let show_customize_space =
        should_show_customize_space_button(&active_space_id, state.active_space());
    let create_space_modal_open = shell.is_create_space_modal_open();
    let space_header_active = shell.is_space_header_actions_menu_open(&active_space_id)
        || shell.is_space_settings_modal_open();
    let dm_modal_open = shell.is_dm_modal_open();
    let room_modal_open = shell.is_room_modal_open();

    let direct_invite_count = count_direct_pending_invites(&state.pending_invites);
    let render_compact_space = |space: &ratrix_core::SpaceItem| -> AnyElement {
        let is_active = space.id == active_space_id;
        let space_id = space.id.clone();
        let label = if space.is_synthetic_dm_bucket && direct_invite_count > 0 {
            format!("{} [{direct_invite_count}]", space.code)
        } else {
            space.code.clone()
        };
        mono_toggle_button(
            SharedString::from(format!("layout-b-space-{}", space.id)),
            label,
            is_active,
        )
        .on_click(cx.listener(move |this, _, _, _| {
            this.dispatch(CoreCommand::SelectSpace(space_id.clone()));
        }))
        .into_any_element()
    };

    let dm_space_buttons: Vec<AnyElement> = state
        .spaces
        .iter()
        .filter(|s| s.is_synthetic_dm_bucket)
        .map(render_compact_space)
        .collect();

    let regular_space_buttons: Vec<AnyElement> = state
        .spaces
        .iter()
        .filter(|s| !s.is_synthetic_dm_bucket)
        .map(render_compact_space)
        .collect();

    let has_dm_bucket = !dm_space_buttons.is_empty();
    let has_regular_spaces = !regular_space_buttons.is_empty();

    let is_dm_view = active_space_id == SYNTHETIC_DM_SPACE_ID
        || state
            .active_space()
            .is_some_and(|s| s.is_synthetic_dm_bucket);

    let pending_invites_section =
        render_pending_invites_section(&state.pending_invites, "layout-b", cx);

    let cached_indices =
        cached_sidebar_room_indices(&state, &rtc, &active_space_id, is_dm_view, now_ms);
    let active_space_rooms = cached_indices
        .iter()
        .filter_map(|&idx| state.rooms.get(idx));

    let unjoined_previews = state.unjoined_rooms_for_space(&active_space_id);
    let section_specs = partition_sidebar_sections_with_unjoined(
        &active_space_id,
        is_dm_view,
        active_space_rooms,
        unjoined_previews,
    );

    let render_compact_room =
        |shell: &mut RatrixShell, room: &RoomItem, cx: &mut Context<RatrixShell>| -> AnyElement {
            let is_active = room.id == active_room_id;
            let room_id = room.id.clone();
            let room_id_ctx = room.id.clone();
            let is_direct = room.is_direct;
            let is_voice = room.kind == RoomKind::Voice;
            let is_invited = room.is_invited;
            let label = if room.is_invited {
                format!("+ {}", room.name)
            } else {
                format_room_label(room)
            };
            let label_ctx = label.clone();

            let is_live_call_room =
                call_active && active_call_room_id.as_deref() == Some(room.id.as_str());
            let participants = if !is_invited {
                cached_room_call_participants(&room.id, &state, &rtc, local_speaking, now_ms)
            } else {
                std::sync::Arc::from([])
            };
            let live_call_count = if is_live_call_room {
                if matches!(
                    rtc.connection,
                    crate::rtc_bridge::UiCallConnectionState::Connected
                ) {
                    participants.len().max(1)
                } else {
                    participants
                        .len()
                        .max(state.active_call_member_count_at(&room.id, now_ms))
                        .max(1)
                }
            } else if !is_invited {
                participants
                    .len()
                    .max(state.active_call_member_count_at(&room.id, now_ms))
            } else {
                0
            };

            let (bg, fg, meta_fg) = if is_active {
                (palette::BG_HOVER, palette::PURE_WHITE, palette::PURE_WHITE)
            } else if live_call_count > 0 {
                (
                    palette::BG_ELEVATED,
                    palette::PURE_WHITE,
                    palette::TEXT_MUTED,
                )
            } else {
                (
                    palette::BG_ELEVATED,
                    palette::TEXT_SECONDARY,
                    palette::TEXT_MUTED,
                )
            };

            let has_incoming_ring = !is_invited
                && state
                    .incoming_call
                    .as_ref()
                    .is_some_and(|inc| inc.room_id == room.id);
            let is_muted = !room.is_invited
                && state.room_notification_mode_for(&room.id) == RoomNotificationMode::Muted;
            let has_draft = should_show_room_draft_badge(
                &room.id,
                &active_room_id,
                room.is_invited,
                state.room_draft_for(&room.id),
            );
            let right_tag = if room.is_invited {
                "INV".to_owned()
            } else if room.unread_count > 0 {
                room.unread_count.to_string()
            } else {
                String::new()
            };

            let row = div()
                .id(SharedString::from(format!("layout-b-room-{}", room.id)))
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
                .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                    this.dispatch(CoreCommand::SelectRoom(room_id.clone()));
                    if !show_call_stage || this.state().right_chat_drawer_open {
                        this.composer_input
                            .update(cx, |input, cx| input.focus(window, cx));
                    }
                    if !is_invited {
                        this.maybe_join_voice_on_double_click(&room_id, is_voice, ev.click_count());
                    }
                }))
                .when(!is_invited, |el| {
                    el.on_mouse_down(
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
                })
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .when(room.is_direct && !room.is_invited, |row| {
                            row.child(mono_avatar_tile(derive_monogram_initials(&room.name), 20.0))
                        })
                        .when_some(
                            (room.is_direct && !room.is_invited)
                                .then(|| {
                                    room.dm_peer_mxid
                                        .as_deref()
                                        .and_then(|uid| state.user_presence.get(uid).copied())
                                })
                                .flatten(),
                            |row, status| row.child(render_status_square(status, 6.0)),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .when(
                                    is_active || is_live_call_room || live_call_count > 0,
                                    |el| el.font_weight(FontWeight::BOLD),
                                )
                                .child(SharedString::from(label)),
                        ),
                )
                .when(
                    has_draft
                        || is_muted
                        || has_incoming_ring
                        || live_call_count > 0
                        || !right_tag.is_empty(),
                    |row| {
                        row.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_1))
                                .flex_shrink_0()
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
                                .when(has_incoming_ring, |meta| {
                                    meta.child(render_sidebar_incoming_call_badge())
                                })
                                .when(!has_incoming_ring && live_call_count > 0, |meta| {
                                    meta.child(render_sidebar_active_call_pill(live_call_count))
                                })
                                .when(
                                    !has_incoming_ring && live_call_count > 0 && !call_active,
                                    |meta| {
                                        meta.child(render_sidebar_quick_join_button(
                                            "layout-b", &room.id, cx,
                                        ))
                                    },
                                )
                                .when(is_muted, |meta| {
                                    meta.child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_2XS))
                                            .text_color(mono_rgb(palette::TEXT_MUTED))
                                            .child("MUTED"),
                                    )
                                })
                                .when(!right_tag.is_empty(), |meta| {
                                    meta.child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_2XS))
                                            .text_color(mono_rgb(meta_fg))
                                            .child(SharedString::from(right_tag)),
                                    )
                                }),
                        )
                    },
                );

            if let Some(nested_participants) = render_sidebar_nested_call_participants(
                shell,
                "layout-b",
                &room.id,
                &participants,
                open_mixer_participant_id.as_deref(),
                true,
                cx,
            ) {
                return div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(row)
                    .child(nested_participants)
                    .into_any_element();
            }

            row.into_any_element()
        };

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
                    .map(|room| render_compact_room(shell, room, cx))
                    .collect();
                rows.extend(section.unjoined.into_iter().map(|preview| {
                    let is_knocked = state.knocked_room_ids.contains(&preview.room_id);
                    render_unjoined_space_room_row(
                        preview,
                        is_knocked,
                        "layout-b",
                        typography::TEXT_XS,
                        spacing::SPACE_1,
                        cx,
                    )
                }));
                rows
            };
            let trailing = match header {
                "DIRECT MESSAGES" if is_dm_view => Some(
                    mono_toggle_button("layout-b-new-dm-btn", "+", dm_modal_open)
                        .px(px(6.0))
                        .py(px(1.0))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_dm_modal(window, cx);
                        }))
                        .into_any_element(),
                ),
                "ROOMS" | "CHANNELS" => Some(
                    mono_toggle_button("layout-b-add-room-btn", "+", room_modal_open)
                        .px(px(6.0))
                        .py(px(1.0))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_room_modal(window, cx);
                        }))
                        .into_any_element(),
                ),
                _ => None,
            };
            render_sidebar_section(header, trailing, rows)
        })
        .collect();

    let quick_switcher_open = shell.is_quick_jump_open();

    // Left compact room rail top pane (bottom user/RTT bar sits outside this CachedView).
    div()
        .size_full()
        .flex()
        .flex_col()
        .child(
            div()
                .h(px(spacing::ROOM_HEADER_HEIGHT))
                .px(px(spacing::SPACE_2))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_1))
                .child(
                    div()
                        .id("layout-b-spaces-strip")
                        .flex_1()
                        .min_w_0()
                        .overflow_x_scroll()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .children(dm_space_buttons)
                        .when(has_dm_bucket && has_regular_spaces, |strip| {
                            strip.child(
                                div()
                                    .w(px(1.0))
                                    .h(px(16.0))
                                    .mx(px(spacing::SPACE_MICRO))
                                    .bg(mono_rgb(palette::BORDER_SUBTLE)),
                            )
                        })
                        .children(regular_space_buttons),
                )
                .child(
                    mono_toggle_button("layout-b-create-space-btn", "+", create_space_modal_open)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_create_space_modal(window, cx);
                        })),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .px(px(spacing::SPACE_2))
                .py(px(spacing::SPACE_1))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_1))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(SharedString::from(active_space_title)),
                )
                .when(show_customize_space, |hdr| {
                    hdr.child(
                        mono_toggle_button(
                            "layout-b-customize-space-btn",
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
            "layout-b-quick-switcher-btn",
            quick_switcher_open,
            cx,
        ))
        .child(
            div()
                .id("layout-b-compact-rooms")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .overflow_x_hidden()
                .py(px(spacing::SPACE_2))
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .children(pending_invites_section)
                .children(section_elements),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use ratrix_core::{SpaceItem, SYNTHETIC_DM_SPACE_ID};

    use super::{layout_b_shows_call_stage, should_show_customize_space_button};
    use crate::rtc_bridge::UiCallConnectionState;

    #[test]
    fn layout_b_shows_call_stage_only_when_call_active() {
        assert!(!layout_b_shows_call_stage(&UiCallConnectionState::Idle));
        assert!(!layout_b_shows_call_stage(&UiCallConnectionState::Failed(
            "dropped".to_owned()
        )));

        assert!(layout_b_shows_call_stage(
            &UiCallConnectionState::DiscoveringFocus
        ));
        assert!(layout_b_shows_call_stage(&UiCallConnectionState::Joining));
        assert!(layout_b_shows_call_stage(&UiCallConnectionState::Connected));
        assert!(layout_b_shows_call_stage(
            &UiCallConnectionState::Reconnecting
        ));
    }

    #[test]
    fn layout_b_customize_space_parity_matches_real_spaces_only() {
        let real_space = SpaceItem {
            id: "!space:matrix.org".to_owned(),
            name: "Engineering".to_owned(),
            code: "ENG".to_owned(),
            is_synthetic_dm_bucket: false,
            child_room_ids: Vec::new(),
        };
        let dm_bucket = SpaceItem {
            id: SYNTHETIC_DM_SPACE_ID.to_owned(),
            name: "Direct Messages".to_owned(),
            code: "DM".to_owned(),
            is_synthetic_dm_bucket: true,
            child_room_ids: Vec::new(),
        };

        assert!(should_show_customize_space_button(
            &real_space.id,
            Some(&real_space)
        ));
        assert!(!should_show_customize_space_button(
            SYNTHETIC_DM_SPACE_ID,
            Some(&dm_bucket)
        ));
        assert!(!should_show_customize_space_button("", None));
    }
}
