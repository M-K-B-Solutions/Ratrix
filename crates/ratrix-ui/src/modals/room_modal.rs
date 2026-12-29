//! Sharp `0px` monochrome Create / Join Room Modal (`[CREATE ROOM]` | `[JOIN ROOM]` + pending invites).

use gpui::{
    div, prelude::*, px, AnyElement, App, Context, Entity, Focusable, FontWeight, MouseButton,
    SharedString, Window,
};
use ratrix_core::{
    build_people_exclude_set, resolve_direct_mxid_candidate, validate_matrix_user_id, CoreCommand,
    PendingInvite, PendingKnockPrompt, PublicRoomEntry, RoomKind, SpaceItem,
    DEFAULT_PEOPLE_PICKER_LIMIT,
};
use ratrix_theme::{palette, semantic, spacing, typography, SemanticHue};

use crate::{
    components::{
        people_picker::{render_people_picker_results, PeoplePickerViewConfig},
        text_input::{InputEvent, MonoTextInput},
    },
    shell::RatrixShell,
    style::{
        modal_scrim_bg, mono_cta_button, mono_framed_action_button, mono_ghost_button,
        mono_hairline_h, mono_modal_header, mono_rgb, mono_section_overline, mono_toggle_button,
        semantic_badge, semantic_rgb,
    },
};

/// Debounce delay for typing in the Explore Public Rooms search field.
pub const PUBLIC_ROOMS_SEARCH_DEBOUNCE_MS: u64 = 300;

/// Active tab inside the `Create / Join Room` modal.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum RoomModalTab {
    #[default]
    Create,
    Join,
    Explore,
}

/// Interactive form state for creating a Matrix room (with E2EE toggle & invites), joining by ID / `#alias:server`, or exploring `/publicRooms`.
pub struct RoomModalFormState {
    pub tab: RoomModalTab,
    pub room_name_input: Entity<MonoTextInput>,
    pub encrypted: bool,
    pub kind: RoomKind,
    pub invites_input: Entity<MonoTextInput>,
    pub selected_invite_user_ids: Vec<String>,
    pub join_target_input: Entity<MonoTextInput>,
    pub knock_reason_input: Entity<MonoTextInput>,
    pub explore_search_input: Entity<MonoTextInput>,
    pub explore_server_input: Entity<MonoTextInput>,
    pub validation_error: Option<String>,
}

impl RoomModalFormState {
    pub fn new(cx: &mut Context<RatrixShell>) -> Self {
        Self {
            tab: RoomModalTab::Create,
            room_name_input: cx
                .new(|cx| MonoTextInput::new("Room name (e.g. engineering-sync)", false, true, cx)),
            encrypted: true,
            kind: RoomKind::Text,
            invites_input: cx.new(|cx| {
                MonoTextInput::new("Search people or enter @user:server...", false, true, cx)
            }),
            selected_invite_user_ids: Vec::new(),
            join_target_input: cx
                .new(|cx| MonoTextInput::new("!room_id:server or #alias:server", false, true, cx)),
            knock_reason_input: cx
                .new(|cx| MonoTextInput::new("Optional reason to join...", false, true, cx)),
            explore_search_input: cx
                .new(|cx| MonoTextInput::new("Search public rooms & Spaces...", false, true, cx)),
            explore_server_input: cx.new(|cx| {
                MonoTextInput::new("Local homeserver (or e.g. matrix.org)", false, true, cx)
            }),
            validation_error: None,
        }
    }

    pub fn focus_active_tab(&self, window: &mut Window, cx: &mut App) {
        let handle = match self.tab {
            RoomModalTab::Create => self.room_name_input.read(cx).focus_handle(cx),
            RoomModalTab::Join => self.join_target_input.read(cx).focus_handle(cx),
            RoomModalTab::Explore => self.explore_search_input.read(cx).focus_handle(cx),
        };
        window.focus(&handle, cx);
    }

    pub fn reset(&mut self, cx: &mut Context<RatrixShell>) {
        self.tab = RoomModalTab::Create;
        self.encrypted = true;
        self.kind = RoomKind::Text;
        self.validation_error = None;
        self.selected_invite_user_ids.clear();
        self.room_name_input.update(cx, |inp, cx| inp.clear(cx));
        self.invites_input.update(cx, |inp, cx| inp.clear(cx));
        self.join_target_input.update(cx, |inp, cx| inp.clear(cx));
        self.knock_reason_input.update(cx, |inp, cx| inp.clear(cx));
        self.explore_search_input
            .update(cx, |inp, cx| inp.clear(cx));
        self.explore_server_input
            .update(cx, |inp, cx| inp.clear(cx));
    }

    pub fn add_invite_user_id(&mut self, raw: String) {
        if let Ok(valid) = validate_matrix_user_id(&raw) {
            if !self
                .selected_invite_user_ids
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&valid))
            {
                self.selected_invite_user_ids.push(valid);
            }
            self.validation_error = None;
        }
    }

    pub fn remove_invite_user_id(&mut self, user_id: &str) {
        self.selected_invite_user_ids
            .retain(|existing| !existing.eq_ignore_ascii_case(user_id));
    }

    pub fn handle_create_field_event(
        &mut self,
        idx: usize,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<RatrixShell>,
    ) -> bool {
        match event {
            InputEvent::Changed => {
                self.validation_error = None;
                false
            }
            InputEvent::TabNext | InputEvent::TabPrev => {
                let next = (idx + 1) % 2;
                let handle = if next == 0 {
                    self.room_name_input.read(cx).focus_handle(cx)
                } else {
                    self.invites_input.read(cx).focus_handle(cx)
                };
                window.focus(&handle, cx);
                false
            }
            InputEvent::Submit => true,
            _ => false,
        }
    }
}

/// Parses and validates an optional comma-separated list of Matrix User IDs (`@localpart:server`).
pub fn parse_invite_user_ids(raw: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for segment in raw.split(',') {
        let trimmed = segment.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !is_valid_matrix_user_id(trimmed) {
            return Err(format!(
                "Invalid Matrix User ID `{trimmed}` (expected @user:server)."
            ));
        }
        if !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_owned());
        }
    }
    Ok(out)
}

/// Validates room name and optional comma-separated invite user IDs for `[CREATE ROOM]`.
pub fn validate_create_room_form(
    name_raw: &str,
    invites_raw: &str,
) -> Result<(String, Vec<String>), String> {
    let name = name_raw.trim();
    if name.is_empty() {
        return Err("Enter a room name before creating.".to_owned());
    }
    if name.chars().count() > 128 {
        return Err("Room name must be 128 characters or fewer.".to_owned());
    }
    let invites = parse_invite_user_ids(invites_raw)?;
    Ok((name.to_owned(), invites))
}

/// Validates a Matrix Room ID (`!id:server`) or Room Alias (`#alias:server`) for `[JOIN ROOM]`.
pub fn validate_join_room_target(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter a Room ID (!id:server) or Room Alias (#alias:server).".to_owned());
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err("Room ID or alias cannot contain spaces.".to_owned());
    }
    let rest = if let Some(r) = trimmed.strip_prefix('!') {
        r
    } else if let Some(r) = trimmed.strip_prefix('#') {
        r
    } else {
        return Err("Room target must start with `!` (Room ID) or `#` (Room Alias).".to_owned());
    };
    let Some((local, server)) = rest.split_once(':') else {
        return Err("Room target must include `:server` (e.g. #general:matrix.org).".to_owned());
    };
    if local.is_empty() || server.is_empty() {
        return Err("Room target must have a non-empty identifier and homeserver.".to_owned());
    }
    Ok(trimmed.to_owned())
}

fn is_valid_matrix_user_id(s: &str) -> bool {
    if s.chars().any(char::is_whitespace) {
        return false;
    }
    let Some(rest) = s.strip_prefix('@') else {
        return false;
    };
    let Some((local, server)) = rest.split_once(':') else {
        return false;
    };
    !local.is_empty() && !server.is_empty()
}

pub fn render_room_modal(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let state = shell.state();
    let form = &shell.room_modal_form;
    let active_tab = form.tab;
    let pending_invites: &[PendingInvite] = &state.pending_invites;
    let invite_count = pending_invites.len();

    let join_tab_label = if invite_count > 0 {
        format!("Join Room ({invite_count})")
    } else {
        "Join Room".to_owned()
    };

    let tab_body = match active_tab {
        RoomModalTab::Create => render_create_room_tab(shell, cx),
        RoomModalTab::Join => render_join_room_tab(shell, pending_invites, cx),
        RoomModalTab::Explore => render_explore_public_rooms_tab(shell, cx),
    };
    let panel_width = if active_tab == RoomModalTab::Explore {
        660.0
    } else {
        560.0
    };

    div()
        .id("room-modal-backdrop")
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
                .id("room-modal-panel")
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .w(px(panel_width))
                .max_h_full()
                .overflow_y_scroll()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .flex_col()
                // Header
                .child(mono_modal_header(
                    "Room · Create or Join",
                    "room-modal-close-btn",
                    cx.listener(|this, _, window, cx| {
                        this.close_modal(window, cx);
                    }),
                ))
                // Hairline Tab bar
                .child(
                    div()
                        .px(px(spacing::SPACE_4))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_b_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_4))
                        .child(render_room_tab_item(
                            "room-modal-tab-create",
                            "Create Room".into(),
                            active_tab == RoomModalTab::Create,
                            cx.listener(|this, _, window, cx| {
                                this.room_modal_form.tab = RoomModalTab::Create;
                                this.room_modal_form.validation_error = None;
                                this.room_modal_form.focus_active_tab(window, cx);
                                cx.notify();
                            }),
                        ))
                        .child(render_room_tab_item(
                            "room-modal-tab-join",
                            SharedString::from(join_tab_label),
                            active_tab == RoomModalTab::Join,
                            cx.listener(|this, _, window, cx| {
                                this.room_modal_form.tab = RoomModalTab::Join;
                                this.room_modal_form.validation_error = None;
                                this.room_modal_form.focus_active_tab(window, cx);
                                cx.notify();
                            }),
                        ))
                        .child(render_room_tab_item(
                            "room-modal-tab-explore",
                            "Explore Public Rooms".into(),
                            active_tab == RoomModalTab::Explore,
                            cx.listener(|this, _, window, cx| {
                                this.open_explore_public_rooms_tab(window, cx);
                            }),
                        )),
                )
                // Body
                .child(
                    div()
                        .p(px(spacing::SPACE_4))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_4))
                        .child(tab_body),
                ),
        )
        .into_any_element()
}

fn render_room_tab_item(
    id: &'static str,
    label: SharedString,
    active: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .cursor_pointer()
        .py(px(spacing::SPACE_2))
        .when(active, |el| {
            el.border_b_2()
                .border_color(mono_rgb(palette::BORDER_BRIGHT))
        })
        .when(!active, |el| {
            el.hover(|s| s.text_color(mono_rgb(palette::PURE_WHITE)))
        })
        .text_color(mono_rgb(if active {
            palette::PURE_WHITE
        } else {
            palette::TEXT_MUTED
        }))
        .on_click(on_click)
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_XS))
                .font_weight(if active {
                    FontWeight::BOLD
                } else {
                    FontWeight::MEDIUM
                })
                .child(label),
        )
        .into_any_element()
}

fn render_create_room_tab(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let form = &shell.room_modal_form;
    let encrypted = form.encrypted;
    let kind = form.kind;
    let parent_space_label = shell
        .state()
        .active_space()
        .filter(|s| !s.is_synthetic_dm_bucket)
        .map(|s| format!("Space: {}", s.name))
        .unwrap_or_else(|| "Standalone Room".to_owned());

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_3))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(mono_section_overline("Room Name"))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(SharedString::from(parent_space_label)),
                        ),
                )
                .child(form.room_name_input.clone()),
        )
        .child(mono_hairline_h())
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
                        .child(mono_section_overline("Encryption & Channel Type"))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_1))
                                .child(
                                    mono_toggle_button(
                                        "room-create-e2ee-toggle",
                                        if encrypted { "E2EE: On" } else { "E2EE: Off" },
                                        encrypted,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.room_modal_form.encrypted =
                                            !this.room_modal_form.encrypted;
                                        cx.notify();
                                    })),
                                )
                                .child(
                                    mono_toggle_button(
                                        "room-create-type-text",
                                        "Text",
                                        kind == RoomKind::Text,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.room_modal_form.kind = RoomKind::Text;
                                        cx.notify();
                                    })),
                                )
                                .child(
                                    mono_toggle_button(
                                        "room-create-type-voice",
                                        "Voice",
                                        kind == RoomKind::Voice,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.room_modal_form.kind = RoomKind::Voice;
                                        cx.notify();
                                    })),
                                ),
                        ),
                )
                .child(
                    div()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child(if encrypted {
                            "Megolm E2EE enabled on creation. Standard members (PL 0) are granted MatrixRTC call.member permissions."
                        } else {
                            "Unencrypted plaintext room. Standard members (PL 0) are granted MatrixRTC call.member permissions."
                        }),
                ),
        )
        .child(mono_hairline_h())
        .child({
            let state = shell.state();
            let invite_query = form.invites_input.read(cx).text().to_owned();
            let selected_invites = form.selected_invite_user_ids.clone();
            let excluded = build_people_exclude_set(state, selected_invites.clone());
            let candidates = state.search_known_and_directory_people(
                &invite_query,
                selected_invites.clone(),
                DEFAULT_PEOPLE_PICKER_LIMIT,
            );
            let direct_mxid = resolve_direct_mxid_candidate(&invite_query, &excluded, &candidates);
            let picker_cfg = PeoplePickerViewConfig {
                id_prefix: "room-create-invite",
                section_title: "People · Known & Directory",
                query: &invite_query,
                is_directory_loading: state.user_search_loading,
                max_list_height_px: 180.0,
                direct_mxid_subtitle: "Invite Matrix ID on room creation",
                empty_no_query_text: "Type a name or @user:server to invite people (optional).",
                empty_with_query_text: "No matching people or directory hits.",
            };
            let picker_el = render_people_picker_results(
                &picker_cfg,
                &candidates,
                direct_mxid,
                |mxid, cx| {
                    let uid = mxid.to_owned();
                    mono_cta_button("room-create-invite-direct-btn", "Add", true)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.add_room_create_invite(uid.clone(), cx);
                        }))
                        .into_any_element()
                },
                |cand, idx, cx| {
                    let uid = cand.user_id.clone();
                    mono_cta_button(
                        SharedString::from(format!("room-create-invite-add-{idx}")),
                        "Add",
                        true,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.add_room_create_invite(uid.clone(), cx);
                    }))
                    .into_any_element()
                },
                cx,
            );

            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(mono_section_overline("Invite People (Optional)"))
                .when(!selected_invites.is_empty(), |col| {
                    col.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(spacing::SPACE_1))
                            .children(selected_invites.into_iter().enumerate().map(|(idx, uid)| {
                                let uid_for_remove = uid.clone();
                                div()
                                    .id(SharedString::from(format!(
                                        "room-create-invite-chip-{idx}"
                                    )))
                                    .cursor_pointer()
                                    .px(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_MICRO))
                                    .bg(mono_rgb(palette::BG_BASE))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_STRONG))
                                    .rounded(px(2.0))
                                    .hover(|s| s.border_color(mono_rgb(palette::BORDER_BRIGHT)))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.remove_room_create_invite(&uid_for_remove, cx);
                                    }))
                                    .child(SharedString::from(format!("{uid} ×")))
                            })),
                    )
                })
                .child(form.invites_input.clone())
                .child(picker_el)
        })
        .when_some(form.validation_error.clone(), |col, err_msg| {
            col.child(render_validation_error_box(err_msg))
        })
        .child(
            div()
                .pt(px(spacing::SPACE_2))
                .border_t_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .items_center()
                .justify_end()
                .gap(px(spacing::SPACE_2))
                .child(
                    mono_ghost_button("room-create-cancel-btn", "Cancel").on_click(
                        cx.listener(|this, _, window, cx| {
                            this.close_modal(window, cx);
                        }),
                    ),
                )
                .child(
                    mono_cta_button("room-create-submit-btn", "Create Room", true).on_click(
                        cx.listener(|this, _, window, cx| {
                            this.submit_create_room_form(window, cx);
                        }),
                    ),
                ),
        )
        .into_any_element()
}

fn render_join_room_tab(
    shell: &RatrixShell,
    pending_invites: &[PendingInvite],
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state();
    let form = &shell.room_modal_form;
    let knock_prompt: Option<PendingKnockPrompt> = state.pending_knock_prompt.clone();
    let knocked_rooms: Vec<String> = state.knocked_room_ids.iter().cloned().collect();

    let invite_rows: Vec<AnyElement> = pending_invites
        .iter()
        .map(|invite| {
            let room_id_accept = invite.room_id.clone();
            let room_id_decline = invite.room_id.clone();
            let kind_tag = invite.kind_tag();
            let inviter_sub = invite
                .inviter_label()
                .map(|who| format!("Invited by {who} · {}", invite.room_id))
                .unwrap_or_else(|| invite.room_id.clone());
            div()
                .id(SharedString::from(format!(
                    "room-modal-invite-{}",
                    invite.room_id
                )))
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
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_MICRO))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_SM))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .overflow_hidden()
                                .child(SharedString::from(format!("{kind_tag} {}", invite.name))),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .overflow_hidden()
                                .child(SharedString::from(inviter_sub)),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .child(
                            mono_cta_button(
                                SharedString::from(format!("room-modal-accept-{}", invite.room_id)),
                                "Accept",
                                true,
                            )
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    this.dispatch(CoreCommand::AcceptInvite {
                                        room_id: room_id_accept.clone(),
                                    });
                                    this.close_modal(window, cx);
                                },
                            )),
                        )
                        .child(
                            mono_ghost_button(
                                SharedString::from(format!(
                                    "room-modal-decline-{}",
                                    invite.room_id
                                )),
                                "Decline",
                            )
                            .on_click(cx.listener(
                                move |this, _, _, _| {
                                    this.dispatch(CoreCommand::DeclineInvite {
                                        room_id: room_id_decline.clone(),
                                    });
                                },
                            )),
                        ),
                )
                .into_any_element()
        })
        .collect();

    let has_invites = !invite_rows.is_empty();

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_4))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(mono_section_overline("Join by Room ID or Alias"))
                .child(form.join_target_input.clone())
                .when_some(form.validation_error.clone(), |col, err_msg| {
                    col.child(render_validation_error_box(err_msg))
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            mono_cta_button("room-join-submit-btn", "Join Room", true).on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.submit_join_room_form(window, cx);
                                }),
                            ),
                        ),
                ),
        )
        .when_some(knock_prompt, |col, prompt| {
            let target_knock = prompt.target.clone();
            let via_knock = prompt.via.clone();
            col.child(
                div()
                    .id("room-modal-knock-prompt")
                    .p(px(spacing::SPACE_3))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_l_2()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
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
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                    .child(SharedString::from(format!(
                                        "Ask to Join · {}",
                                        prompt.target
                                    ))),
                            )
                            .child(semantic_badge("KNOCK", SemanticHue::Warn)),
                    )
                    .child(
                        div()
                            .font_family(typography::FONT_UI_SANS)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child(SharedString::from(prompt.message)),
                    )
                    .child(form.knock_reason_input.clone())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                mono_ghost_button("room-modal-knock-dismiss-btn", "[DISMISS]")
                                    .on_click(cx.listener(|this, _, _, _| {
                                        this.dispatch(CoreCommand::DismissKnockPrompt);
                                    })),
                            )
                            .child(
                                mono_framed_action_button(
                                    "room-modal-ask-to-join-btn",
                                    "[ASK TO JOIN]",
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        let raw_reason = this
                                            .room_modal_form
                                            .knock_reason_input
                                            .read(cx)
                                            .text()
                                            .trim()
                                            .to_owned();
                                        let reason = (!raw_reason.is_empty()).then_some(raw_reason);
                                        this.dispatch(CoreCommand::KnockRoom {
                                            room_id_or_alias: target_knock.clone(),
                                            via: via_knock.clone(),
                                            reason,
                                        });
                                        this.room_modal_form
                                            .knock_reason_input
                                            .update(cx, |inp, cx| inp.clear(cx));
                                    },
                                )),
                            ),
                    ),
            )
        })
        .when(!knocked_rooms.is_empty(), |col| {
            col.child(
                div()
                    .pt(px(spacing::SPACE_3))
                    .border_t_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_2))
                    .child(mono_section_overline("Pending Join Requests"))
                    .children(knocked_rooms.into_iter().enumerate().map(|(idx, rid)| {
                        div()
                            .id(SharedString::from(format!("room-modal-knocked-{idx}")))
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::BG_BASE))
                            .border_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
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
                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                    .child(SharedString::from(rid)),
                            )
                            .child(semantic_badge("REQUESTED TO JOIN", SemanticHue::Warn))
                    })),
            )
        })
        .child(
            div()
                .pt(px(spacing::SPACE_3))
                .border_t_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .child(mono_section_overline("Pending Invites"))
                .when(!has_invites, |col| {
                    col.child(
                        div()
                            .py(px(spacing::SPACE_2))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child("No pending invites"),
                    )
                })
                .when(has_invites, |col| {
                    col.child(div().flex().flex_col().children(invite_rows))
                }),
        )
        .into_any_element()
}

/// Builds a [`CoreCommand::FetchPublicRooms`] command from raw UI input fields.
pub fn build_public_rooms_fetch_command(
    server_raw: &str,
    search_raw: &str,
    since: Option<String>,
) -> CoreCommand {
    let server = {
        let s = server_raw.trim();
        if s.is_empty() {
            None
        } else {
            Some(s.to_owned())
        }
    };
    let search_term = {
        let q = search_raw.trim();
        if q.is_empty() {
            None
        } else {
            Some(q.to_owned())
        }
    };
    CoreCommand::FetchPublicRooms {
        server,
        search_term,
        since,
    }
}

/// Derives a crisp 2-character uppercase monogram for a public room entry.
#[inline]
pub fn public_room_monogram(name: &str) -> String {
    SpaceItem::derive_code(name)
}

fn render_explore_public_rooms_tab(
    shell: &RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let dir = &shell.state().public_rooms;
    let form = &shell.room_modal_form;
    let is_loading = dir.loading;
    let is_loading_more = dir.loading_more;
    let next_batch = dir.next_batch.clone();
    let total_est = dir.total_room_count_estimate;
    let active_server = dir.server.clone();

    let rows: Vec<AnyElement> = dir
        .rooms
        .iter()
        .map(|entry| render_public_room_row(entry, active_server.as_deref(), cx))
        .collect();

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_3))
        .child(mono_section_overline(
            "PUBLIC ROOM DIRECTORY (/PUBLICROOMS)",
        ))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(form.explore_search_input.clone()),
                )
                .child(div().w(px(210.0)).child(form.explore_server_input.clone()))
                .child(
                    mono_cta_button(
                        "explore-public-rooms-search-btn",
                        if is_loading { "LOADING..." } else { "[SEARCH]" },
                        !is_loading,
                    )
                    .when(!is_loading, |btn| {
                        btn.on_click(cx.listener(|this, _, _, cx| {
                            this.fetch_public_rooms_now(None, cx);
                        }))
                    }),
                ),
        )
        .when_some(dir.last_error.clone(), |col, err| {
            col.child(
                div()
                    .px(px(spacing::SPACE_3))
                    .py(px(spacing::SPACE_2))
                    .bg(semantic_rgb(semantic::DANGER_BG))
                    .border_1()
                    .border_color(semantic_rgb(semantic::DANGER_BORDER))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .text_color(semantic_rgb(semantic::DANGER_FG))
                    .child(SharedString::from(format!("[ERROR] {err}"))),
            )
        })
        .when_some(total_est, |col, est| {
            col.child(
                div()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child(SharedString::from(format!(
                        "SHOWING {} OF ~{} PUBLIC ROOMS{}",
                        dir.rooms.len(),
                        est,
                        active_server
                            .as_deref()
                            .map(|s| format!(" ON {s}"))
                            .unwrap_or_default()
                    ))),
            )
        })
        .child(
            div()
                .id("explore-public-rooms-list")
                .max_h(px(340.0))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_2))
                .when(is_loading && rows.is_empty(), |list| {
                    list.child(
                        div()
                            .py(px(spacing::SPACE_4))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child("Querying public room directory..."),
                    )
                })
                .when(
                    !is_loading && rows.is_empty() && dir.last_error.is_none(),
                    |list| {
                        list.child(
                            div()
                                .py(px(spacing::SPACE_4))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child("No public rooms matched your search."),
                        )
                    },
                )
                .children(rows),
        )
        .when_some(next_batch, |col, cursor| {
            col.child(
                div().flex().justify_center().child(
                    mono_framed_action_button(
                        "explore-public-rooms-load-more-btn",
                        if is_loading_more {
                            "LOADING MORE..."
                        } else {
                            "[LOAD MORE]"
                        },
                    )
                    .when(!is_loading_more, |btn| {
                        btn.on_click(cx.listener(move |this, _, _, cx| {
                            this.fetch_public_rooms_now(Some(cursor.clone()), cx);
                        }))
                    }),
                ),
            )
        })
        .into_any_element()
}

fn render_public_room_row(
    entry: &PublicRoomEntry,
    active_server: Option<&str>,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let monogram = public_room_monogram(&entry.name);
    let room_id = entry.room_id.clone();
    let is_space = entry.is_space;
    let already_joined = entry.already_joined;
    let via: Vec<String> = active_server
        .map(|s| vec![s.to_owned()])
        .unwrap_or_default();
    let alias_text = entry.canonical_alias.clone();
    let topic_text = entry.topic.as_deref().map(|t| {
        let mut s: String = t.chars().take(120).collect();
        if t.chars().count() > 120 {
            s.push_str("...");
        }
        s
    });
    let member_label = if entry.num_joined_members == 1 {
        "1 member".to_owned()
    } else {
        format!("{} members", entry.num_joined_members)
    };

    div()
        .id(SharedString::from(format!(
            "public-room-row-{}",
            entry.room_id
        )))
        .p(px(spacing::SPACE_3))
        .bg(mono_rgb(palette::BG_BASE))
        .border_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .hover(|s| s.border_color(mono_rgb(palette::BORDER_STRONG)))
        .flex()
        .items_start()
        .gap(px(spacing::SPACE_3))
        // Monogram avatar
        .child(
            div()
                .w(px(36.0))
                .h(px(36.0))
                .flex_shrink_0()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .items_center()
                .justify_center()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_XS))
                .font_weight(FontWeight::BOLD)
                .text_color(mono_rgb(palette::PURE_WHITE))
                .child(SharedString::from(monogram)),
        )
        // Metadata column
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_MICRO))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(typography::FONT_UI_SANS)
                                .text_size(px(typography::TEXT_SM))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child(SharedString::from(entry.name.clone())),
                        )
                        .child(
                            div()
                                .px(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .border_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child(if is_space { "SPACE" } else { "ROOM" }),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(SharedString::from(member_label)),
                        ),
                )
                .when_some(alias_text, |col, alias| {
                    col.child(
                        div()
                            .truncate()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(SharedString::from(alias)),
                    )
                })
                .when_some(topic_text, |col, topic| {
                    col.child(
                        div()
                            .font_family(typography::FONT_UI_SANS)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child(SharedString::from(topic)),
                    )
                }),
        )
        // Action button
        .child(if already_joined {
            mono_framed_action_button(
                SharedString::from(format!("public-room-open-{}", entry.room_id)),
                "[OPEN]",
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                if is_space {
                    this.dispatch(CoreCommand::SelectSpace(room_id.clone()));
                } else {
                    this.dispatch(CoreCommand::SelectRoom(room_id.clone()));
                }
                this.close_modal(window, cx);
            }))
        } else {
            mono_cta_button(
                SharedString::from(format!("public-room-join-{}", entry.room_id)),
                "[JOIN]",
                true,
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                if via.is_empty() {
                    this.dispatch(CoreCommand::JoinRoom {
                        room_id: room_id.clone(),
                    });
                } else {
                    this.dispatch(CoreCommand::JoinSpaceRoom {
                        room_id: room_id.clone(),
                        via: via.clone(),
                    });
                }
                this.close_modal(window, cx);
            }))
        })
        .into_any_element()
}

fn render_validation_error_box(msg: String) -> AnyElement {
    div()
        .pl(px(spacing::SPACE_3))
        .pr(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(palette::BG_BASE))
        .border_l_2()
        .border_color(mono_rgb(palette::BORDER_BRIGHT))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_XS))
        .text_color(mono_rgb(palette::PURE_WHITE))
        .child(SharedString::from(format!("Error: {msg}")))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_invite_user_ids_trims_dedups_and_rejects_malformed_ids() {
        assert_eq!(
            parse_invite_user_ids("  ,  , ").unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            parse_invite_user_ids(
                " @bob:localhost:8008 , @carol:example.org , @bob:localhost:8008 "
            )
            .unwrap(),
            vec![
                "@bob:localhost:8008".to_owned(),
                "@carol:example.org".to_owned()
            ]
        );
        assert!(parse_invite_user_ids("bob:localhost:8008").is_err());
        assert!(parse_invite_user_ids("@bob").is_err());
        assert!(parse_invite_user_ids("@:localhost").is_err());
        assert!(parse_invite_user_ids("@bob:").is_err());
        assert!(parse_invite_user_ids("@bob user:localhost").is_err());
    }

    #[test]
    fn validate_create_room_form_enforces_non_empty_name_and_valid_invites() {
        assert!(validate_create_room_form("   ", "").is_err());
        let (name, invites) =
            validate_create_room_form("  Ratrix Dev Room  ", "@bob:localhost:8008").unwrap();
        assert_eq!(name, "Ratrix Dev Room");
        assert_eq!(invites, vec!["@bob:localhost:8008".to_owned()]);
    }

    #[test]
    fn validate_join_room_target_accepts_room_ids_and_aliases() {
        assert_eq!(
            validate_join_room_target(" !abc123:localhost:8008 ").unwrap(),
            "!abc123:localhost:8008"
        );
        assert_eq!(
            validate_join_room_target("#ratrix-dev:localhost:8008").unwrap(),
            "#ratrix-dev:localhost:8008"
        );
        assert!(validate_join_room_target("").is_err());
        assert!(validate_join_room_target("ratrix-dev:localhost:8008").is_err());
        assert!(validate_join_room_target("#ratrix-dev").is_err());
        assert!(validate_join_room_target("#:localhost").is_err());
        assert!(validate_join_room_target("#ratrix dev:localhost").is_err());
    }

    #[test]
    fn public_rooms_fetch_command_and_monogram_handle_search_and_pagination() {
        assert_eq!(
            build_public_rooms_fetch_command("  ", "  ", None),
            CoreCommand::FetchPublicRooms {
                server: None,
                search_term: None,
                since: None,
            }
        );
        assert_eq!(
            build_public_rooms_fetch_command(" matrix.org ", " rust ", Some("batch_2".to_owned())),
            CoreCommand::FetchPublicRooms {
                server: Some("matrix.org".to_owned()),
                search_term: Some("rust".to_owned()),
                since: Some("batch_2".to_owned()),
            }
        );
        assert_eq!(public_room_monogram("Rust Community"), "RC");
        assert_eq!(public_room_monogram("Matrix"), "MA");
    }
}
