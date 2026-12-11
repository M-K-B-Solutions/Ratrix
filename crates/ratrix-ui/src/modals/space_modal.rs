//! Sharp `0px` monochrome Create Space and Customize Space Modals.

use gpui::{
    div, prelude::*, px, AnyElement, App, Context, Entity, Focusable, FontWeight, MouseButton,
    SharedString, Window,
};
use ratrix_core::{
    parse_matrix_join_target, parse_space_invite_input, CoreCommand, ParsedMatrixJoinTarget,
    RoomItem, RoomKind, SpaceItem, SYNTHETIC_DM_SPACE_ID,
};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    components::text_input::{InputEvent, MonoTextInput},
    shell::RatrixShell,
    style::{
        modal_scrim_bg, mono_avatar_tile, mono_cta_button, mono_framed_action_button,
        mono_ghost_button, mono_hairline_h, mono_modal_header, mono_rgb, mono_section_overline,
    },
};

/// Maximum character length allowed for a Space name in UI forms.
const MAX_SPACE_NAME_CHARS: usize = 128;

/// Parses a comma-, semicolon-, whitespace-, or newline-delimited list of Matrix User IDs
/// and delegates strict MXID validation and deduplication to `ratrix_core::parse_space_invite_input`.
pub fn parse_space_invite_input_flexible(raw: &str) -> Result<Vec<String>, String> {
    let normalized = raw
        .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    parse_space_invite_input(&normalized)
}

/// Pure validation for the Create Space form, producing `CoreCommand::CreateSpace` on success.
pub fn validate_create_space_form(
    name_raw: &str,
    topic_raw: &str,
    invites_raw: &str,
) -> Result<CoreCommand, String> {
    let name = name_raw.trim();
    if name.is_empty() {
        return Err("Enter a Space name before creating.".to_owned());
    }
    if name.chars().count() > MAX_SPACE_NAME_CHARS {
        return Err(format!(
            "Space name must be {MAX_SPACE_NAME_CHARS} characters or fewer."
        ));
    }
    let topic_trimmed = topic_raw.trim();
    let topic = (!topic_trimmed.is_empty()).then(|| topic_trimmed.to_owned());
    let invite_user_ids = parse_space_invite_input_flexible(invites_raw)?;

    Ok(CoreCommand::CreateSpace {
        name: name.to_owned(),
        topic,
        invite_user_ids,
    })
}

/// Active tab inside the `+` Add Space modal.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum AddSpaceModalTab {
    #[default]
    Create,
    Join,
}

/// Pure, GPUI-free state transitions for the `+` Add Space (Create / Join) modal.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AddSpaceModalState {
    pub tab: AddSpaceModalTab,
    pub create_error: Option<String>,
    pub join_error: Option<String>,
}

impl AddSpaceModalState {
    /// Switches the active tab and clears transient validation errors.
    pub fn switch_tab(&mut self, tab: AddSpaceModalTab) {
        self.tab = tab;
        self.create_error = None;
        self.join_error = None;
    }

    /// Resets the modal back to `Create` and clears all stale validation errors.
    pub fn reset(&mut self) {
        self.tab = AddSpaceModalTab::Create;
        self.create_error = None;
        self.join_error = None;
    }
}

/// Validated Join Space payload preserving the trimmed raw string for `CoreCommand::JoinRoom`
/// alongside a concise monochrome preview string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedJoinSpaceTarget {
    pub dispatch_target: String,
    pub canonical_target: String,
    pub via_servers: Vec<String>,
    pub preview_text: String,
}

/// Formats a concise monochrome target preview from a parsed Matrix join target.
pub fn format_join_space_preview(parsed: &ParsedMatrixJoinTarget) -> String {
    match parsed.via_servers.len() {
        0 => format!("Target: {}", parsed.room_id_or_alias),
        1 => format!("Target: {} (via 1 server)", parsed.room_id_or_alias),
        n => format!("Target: {} (via {n} servers)", parsed.room_id_or_alias),
    }
}

/// Validates a Space link, `matrix:` URI, `#alias:server`, or `!id:server` via
/// `ratrix_core::parse_matrix_join_target`, preserving the trimmed raw input for dispatch.
pub fn validate_join_space_input(raw: &str) -> Result<ValidatedJoinSpaceTarget, String> {
    let trimmed = raw.trim();
    let parsed = parse_matrix_join_target(trimmed)?;
    let preview_text = format_join_space_preview(&parsed);
    Ok(ValidatedJoinSpaceTarget {
        dispatch_target: trimmed.to_owned(),
        canonical_target: parsed.room_id_or_alias,
        via_servers: parsed.via_servers,
        preview_text,
    })
}

/// Pure, GPUI-free state transitions for the Customize Space modal.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CustomizeSpaceState {
    pub space_id: String,
    pub initial_name: String,
    pub initial_topic: String,
    pub validation_error: Option<String>,
    pub status_notice: Option<String>,
    pub confirm_leave: bool,
}

impl CustomizeSpaceState {
    /// Initializes modal state for a real Matrix Space.
    pub fn open(&mut self, space_id: String, current_name: String, current_topic: String) {
        self.space_id = space_id;
        self.initial_name = current_name.trim().to_owned();
        self.initial_topic = current_topic.trim().to_owned();
        self.validation_error = None;
        self.status_notice = None;
        self.confirm_leave = false;
    }

    /// Resets all transient Customize Space modal state.
    pub fn reset(&mut self) {
        self.space_id.clear();
        self.initial_name.clear();
        self.initial_topic.clear();
        self.validation_error = None;
        self.status_notice = None;
        self.confirm_leave = false;
    }

    /// Clears transient validation errors or notices when the user edits an input.
    pub fn on_field_changed(&mut self) {
        self.validation_error = None;
        self.status_notice = None;
    }

    /// Validates profile inputs and computes minimal changed fields for `CoreCommand::UpdateSpaceProfile`.
    pub fn prepare_save_profile(
        &mut self,
        name_raw: &str,
        topic_raw: &str,
    ) -> Result<CoreCommand, String> {
        if self.space_id.is_empty() || self.space_id == SYNTHETIC_DM_SPACE_ID {
            let err = "Select a valid Matrix Space to update.".to_owned();
            self.validation_error = Some(err.clone());
            self.status_notice = None;
            return Err(err);
        }

        let trimmed_name = name_raw.trim();
        if trimmed_name.is_empty() {
            let err = "Space name cannot be empty.".to_owned();
            self.validation_error = Some(err.clone());
            self.status_notice = None;
            return Err(err);
        }
        if trimmed_name.chars().count() > MAX_SPACE_NAME_CHARS {
            let err = format!("Space name must be {MAX_SPACE_NAME_CHARS} characters or fewer.");
            self.validation_error = Some(err.clone());
            self.status_notice = None;
            return Err(err);
        }

        let trimmed_topic = topic_raw.trim();
        let name_changed = trimmed_name != self.initial_name;
        let topic_changed = trimmed_topic != self.initial_topic;

        if !name_changed && !topic_changed {
            let notice = "No profile changes to save.".to_owned();
            self.validation_error = None;
            self.status_notice = Some(notice.clone());
            return Err(notice);
        }

        let name = name_changed.then(|| trimmed_name.to_owned());
        let topic = topic_changed.then(|| trimmed_topic.to_owned());

        self.initial_name = trimmed_name.to_owned();
        self.initial_topic = trimmed_topic.to_owned();
        self.validation_error = None;
        self.status_notice = Some("Space profile update sent.".to_owned());

        Ok(CoreCommand::UpdateSpaceProfile {
            space_id: self.space_id.clone(),
            name,
            topic,
        })
    }

    /// First step of the two-step Leave Space confirmation.
    pub fn request_leave_confirmation(&mut self) {
        self.confirm_leave = true;
        self.validation_error = None;
    }

    /// Cancels a pending Leave Space confirmation.
    pub fn cancel_leave_confirmation(&mut self) {
        self.confirm_leave = false;
    }

    /// Second step of the two-step Leave Space confirmation: emits `CoreCommand::LeaveSpace`.
    pub fn confirm_leave_command(&mut self) -> Result<CoreCommand, String> {
        if !self.confirm_leave {
            let err = "Confirm leaving this Space before proceeding.".to_owned();
            self.validation_error = Some(err.clone());
            return Err(err);
        }
        if self.space_id.is_empty() || self.space_id == SYNTHETIC_DM_SPACE_ID {
            let err = "Select a valid Matrix Space to leave.".to_owned();
            self.validation_error = Some(err.clone());
            self.confirm_leave = false;
            return Err(err);
        }
        self.confirm_leave = false;
        self.validation_error = None;
        Ok(CoreCommand::LeaveSpace {
            space_id: self.space_id.clone(),
        })
    }
}

/// Normalized joined non-DM channel row for the Customize Space "Manage Channels" section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceChannelEntry {
    pub room_id: String,
    pub name: String,
    pub kind: RoomKind,
    pub in_space: bool,
}

/// Filters all joined non-DM rooms (`!room.is_direct && !room.is_invited`) and determines
/// whether each channel belongs to `space_id` (via either `RoomItem::space_id` or `SpaceItem::child_room_ids`).
///
/// Channels already in the Space are listed first, followed by available channels to add,
/// ordered deterministically by case-folded name and room ID.
pub fn collect_manageable_space_channels(
    space_id: &str,
    spaces: &[SpaceItem],
    rooms: &[RoomItem],
) -> Vec<SpaceChannelEntry> {
    let target_space = spaces.iter().find(|space| space.id == space_id);

    let mut entries: Vec<SpaceChannelEntry> = rooms
        .iter()
        .filter(|room| !room.is_direct && !room.is_invited)
        .map(|room| {
            let in_space = room.space_id == space_id
                || target_space.is_some_and(|space| {
                    space
                        .child_room_ids
                        .iter()
                        .any(|child_id| child_id == &room.id)
                });
            SpaceChannelEntry {
                room_id: room.id.clone(),
                name: room.name.clone(),
                kind: room.kind,
                in_space,
            }
        })
        .collect();

    entries.sort_by(|a, b| {
        b.in_space
            .cmp(&a.in_space)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.room_id.cmp(&b.room_id))
    });

    entries
}

/// Interactive GPUI form state for the `+` Add Space (Create / Join) modal.
pub struct CreateSpaceFormState {
    pub logic: AddSpaceModalState,
    pub name_input: Entity<MonoTextInput>,
    pub topic_input: Entity<MonoTextInput>,
    pub invites_input: Entity<MonoTextInput>,
    pub join_target_input: Entity<MonoTextInput>,
}

impl CreateSpaceFormState {
    pub fn new(cx: &mut Context<RatrixShell>) -> Self {
        Self {
            logic: AddSpaceModalState::default(),
            name_input: cx
                .new(|cx| MonoTextInput::new("Space name (e.g. Engineering)", false, true, cx)),
            topic_input: cx
                .new(|cx| MonoTextInput::new("Optional topic or description", false, true, cx)),
            invites_input: cx.new(|cx| {
                MonoTextInput::new_multiline(
                    "Optional: @alice:matrix.org, @bob:example.org",
                    true,
                    cx,
                )
            }),
            join_target_input: cx.new(|cx| {
                MonoTextInput::new(
                    "https://matrix.to/#/#space:matrix.org or #alias:server",
                    false,
                    true,
                    cx,
                )
            }),
        }
    }

    pub fn focus_initial(&self, window: &mut Window, cx: &mut App) {
        self.focus_active_tab(window, cx);
    }

    pub fn focus_active_tab(&self, window: &mut Window, cx: &mut App) {
        let handle = match self.logic.tab {
            AddSpaceModalTab::Create => self.name_input.read(cx).focus_handle(cx),
            AddSpaceModalTab::Join => self.join_target_input.read(cx).focus_handle(cx),
        };
        window.focus(&handle, cx);
    }

    pub fn switch_tab(
        &mut self,
        tab: AddSpaceModalTab,
        window: &mut Window,
        cx: &mut Context<RatrixShell>,
    ) {
        self.logic.switch_tab(tab);
        self.focus_active_tab(window, cx);
    }

    pub fn reset(&mut self, cx: &mut Context<RatrixShell>) {
        self.logic.reset();
        self.name_input.update(cx, |inp, cx| inp.clear(cx));
        self.topic_input.update(cx, |inp, cx| inp.clear(cx));
        self.invites_input.update(cx, |inp, cx| inp.clear(cx));
        self.join_target_input.update(cx, |inp, cx| inp.clear(cx));
    }

    pub fn handle_field_event(
        &mut self,
        idx: usize,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<RatrixShell>,
    ) -> bool {
        match event {
            InputEvent::Changed => {
                self.logic.create_error = None;
                false
            }
            InputEvent::TabNext => {
                let next = (idx + 1) % 3;
                self.focus_field(next, window, cx);
                false
            }
            InputEvent::TabPrev => {
                let prev = (idx + 2) % 3;
                self.focus_field(prev, window, cx);
                false
            }
            InputEvent::Submit => true,
            _ => false,
        }
    }

    fn focus_field(&self, idx: usize, window: &mut Window, cx: &mut App) {
        let handle = match idx {
            0 => self.name_input.read(cx).focus_handle(cx),
            1 => self.topic_input.read(cx).focus_handle(cx),
            _ => self.invites_input.read(cx).focus_handle(cx),
        };
        window.focus(&handle, cx);
    }
}

/// Interactive GPUI form state for the Customize Space modal.
pub struct CustomizeSpaceFormState {
    pub name_input: Entity<MonoTextInput>,
    pub topic_input: Entity<MonoTextInput>,
    pub logic: CustomizeSpaceState,
}

impl CustomizeSpaceFormState {
    pub fn new(cx: &mut Context<RatrixShell>) -> Self {
        Self {
            name_input: cx.new(|cx| MonoTextInput::new("Space name", false, true, cx)),
            topic_input: cx.new(|cx| MonoTextInput::new("Optional Space topic", false, true, cx)),
            logic: CustomizeSpaceState::default(),
        }
    }

    pub fn open_for_space(
        &mut self,
        space_id: String,
        current_name: String,
        current_topic: String,
        cx: &mut Context<RatrixShell>,
    ) {
        self.logic
            .open(space_id, current_name.clone(), current_topic.clone());
        self.name_input
            .update(cx, |inp, cx| inp.set_text(current_name, cx));
        self.topic_input
            .update(cx, |inp, cx| inp.set_text(current_topic, cx));
    }

    pub fn focus_initial(&self, window: &mut Window, cx: &mut App) {
        let handle = self.name_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    pub fn reset(&mut self, cx: &mut Context<RatrixShell>) {
        self.logic.reset();
        self.name_input.update(cx, |inp, cx| inp.clear(cx));
        self.topic_input.update(cx, |inp, cx| inp.clear(cx));
    }

    pub fn handle_field_event(
        &mut self,
        idx: usize,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<RatrixShell>,
    ) -> bool {
        match event {
            InputEvent::Changed => {
                self.logic.on_field_changed();
                false
            }
            InputEvent::TabNext | InputEvent::TabPrev => {
                let next = (idx + 1) % 2;
                let handle = if next == 0 {
                    self.name_input.read(cx).focus_handle(cx)
                } else {
                    self.topic_input.read(cx).focus_handle(cx)
                };
                window.focus(&handle, cx);
                false
            }
            InputEvent::Submit => true,
            _ => false,
        }
    }
}

pub fn render_create_space_modal(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let active_tab = shell.create_space_form.logic.tab;
    let body = match active_tab {
        AddSpaceModalTab::Create => render_create_space_tab(shell, cx),
        AddSpaceModalTab::Join => render_join_space_tab(shell, cx),
    };

    div()
        .id("space-create-modal-backdrop")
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
                .id("space-create-modal-panel")
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .w(px(560.0))
                .max_h_full()
                .overflow_y_scroll()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .flex_col()
                .child(mono_modal_header(
                    "Space · Create or Join",
                    "space-create-modal-close-btn",
                    cx.listener(|this, _, window, cx| {
                        this.close_modal(window, cx);
                    }),
                ))
                .child(
                    div()
                        .px(px(spacing::SPACE_4))
                        .pt(px(spacing::SPACE_3))
                        .pb(px(spacing::SPACE_1))
                        .child(
                            div()
                                .w_full()
                                .border_1()
                                .border_color(mono_rgb(palette::BORDER_STRONG))
                                .bg(mono_rgb(palette::BG_BASE))
                                .flex()
                                .items_center()
                                .child(
                                    div()
                                        .flex_1()
                                        .border_r_1()
                                        .border_color(mono_rgb(palette::BORDER_STRONG))
                                        .child(render_add_space_tab_button(
                                            "space-modal-tab-create",
                                            "CREATE SPACE",
                                            active_tab == AddSpaceModalTab::Create,
                                            cx.listener(|this, _, window, cx| {
                                                this.create_space_form.switch_tab(
                                                    AddSpaceModalTab::Create,
                                                    window,
                                                    cx,
                                                );
                                                cx.notify();
                                            }),
                                        )),
                                )
                                .child(render_add_space_tab_button(
                                    "space-modal-tab-join",
                                    "JOIN SPACE",
                                    active_tab == AddSpaceModalTab::Join,
                                    cx.listener(|this, _, window, cx| {
                                        this.create_space_form.switch_tab(
                                            AddSpaceModalTab::Join,
                                            window,
                                            cx,
                                        );
                                        cx.notify();
                                    }),
                                )),
                        ),
                )
                .child(body),
        )
        .into_any_element()
}

fn render_add_space_tab_button(
    id: &'static str,
    label: &'static str,
    is_active: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let base = div()
        .id(id)
        .flex_1()
        .cursor_pointer()
        .px(px(spacing::SPACE_3))
        .py(px(spacing::SPACE_2))
        .flex()
        .items_center()
        .justify_center()
        .on_click(on_click);

    if is_active {
        base.bg(mono_rgb(palette::PURE_WHITE))
            .text_color(mono_rgb(palette::INVERT_FG))
            .hover(|s| s.bg(mono_rgb(palette::TEXT_PRIMARY)))
            .active(|s| s.bg(mono_rgb(palette::TEXT_SECONDARY)))
            .child(
                div()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .font_weight(FontWeight::BOLD)
                    .child(label),
            )
            .into_any_element()
    } else {
        base.bg(mono_rgb(palette::BG_BASE))
            .text_color(mono_rgb(palette::TEXT_SECONDARY))
            .hover(|s| {
                s.bg(mono_rgb(palette::BG_HOVER))
                    .text_color(mono_rgb(palette::PURE_WHITE))
            })
            .active(|s| s.bg(mono_rgb(palette::BG_ELEVATED)))
            .child(
                div()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .font_weight(FontWeight::MEDIUM)
                    .child(label),
            )
            .into_any_element()
    }
}

fn render_create_space_tab(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let form = &shell.create_space_form;

    div()
        .p(px(spacing::SPACE_4))
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_3))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(mono_section_overline("SPACE NAME (REQUIRED)"))
                .child(form.name_input.clone()),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(mono_section_overline("TOPIC (OPTIONAL)"))
                .child(form.topic_input.clone()),
        )
        .child(mono_hairline_h())
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(mono_section_overline("INVITE USERS (OPTIONAL)"))
                .child(form.invites_input.clone())
                .child(
                    div()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child("Comma-, space-, or newline-separated @user:server IDs (Shift+Enter for new line)."),
                ),
        )
        .when_some(form.logic.create_error.clone(), |col, err_msg| {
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
                    mono_ghost_button("space-create-cancel-btn", "[CANCEL]")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.close_modal(window, cx);
                        })),
                )
                .child(
                    mono_cta_button(
                        "space-create-submit-btn",
                        "[CREATE SPACE]",
                        true,
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.submit_create_space_form(window, cx);
                    })),
                ),
        )
        .into_any_element()
}

fn render_join_space_tab(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let form = &shell.create_space_form;
    let raw_input = form.join_target_input.read(cx).text().to_owned();
    let live_preview = if !raw_input.trim().is_empty() {
        validate_join_space_input(&raw_input)
            .ok()
            .map(|validated| validated.preview_text)
    } else {
        None
    };

    div()
        .p(px(spacing::SPACE_4))
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_3))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(mono_section_overline("SPACE LINK, ALIAS, OR ID"))
                .child(form.join_target_input.clone())
                .child(
                    div()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child("Accepts matrix.to links, matrix: URIs, #alias:server, or !space_id:server."),
                ),
        )
        .when_some(live_preview, |col, preview| {
            col.child(render_status_notice_box(preview))
        })
        .when_some(form.logic.join_error.clone(), |col, err_msg| {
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
                    mono_ghost_button("space-join-cancel-btn", "[CANCEL]")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.close_modal(window, cx);
                        })),
                )
                .child(
                    mono_cta_button(
                        "space-join-submit-btn",
                        "[JOIN SPACE]",
                        true,
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.submit_join_space_form(window, cx);
                    })),
                ),
        )
        .into_any_element()
}

pub fn render_customize_space_modal(
    shell: &RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state();
    let form = &shell.customize_space_form;
    let space_id = form.logic.space_id.clone();
    let space = state.spaces.iter().find(|s| s.id == space_id);
    let space_name = space
        .map(|s| s.name.clone())
        .unwrap_or_else(|| form.logic.initial_name.clone());
    let space_code = space
        .map(|s| s.code.clone())
        .unwrap_or_else(|| SpaceItem::derive_code(&space_name));
    let confirm_leave = form.logic.confirm_leave;

    let manageable_channels =
        collect_manageable_space_channels(&space_id, &state.spaces, &state.rooms);
    let in_space_count = manageable_channels.iter().filter(|c| c.in_space).count();
    let total_channels = manageable_channels.len();
    let channels_count_tag = format!("{in_space_count} in space · {total_channels} joined");

    let channel_rows: Vec<AnyElement> = manageable_channels
        .into_iter()
        .enumerate()
        .map(|(idx, entry)| render_manage_channel_row(idx, &space_id, entry, cx))
        .collect();
    let has_channels = !channel_rows.is_empty();

    div()
        .id("space-customize-modal-backdrop")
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
                .id("space-customize-modal-panel")
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .w(px(560.0))
                .max_h_full()
                .overflow_y_scroll()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .flex_col()
                .child(mono_modal_header(
                    SharedString::from(format!("Customize Space · {space_name}")),
                    "space-customize-modal-close-btn",
                    cx.listener(|this, _, window, cx| {
                        this.close_modal(window, cx);
                    }),
                ))
                .child(
                    div()
                        .p(px(spacing::SPACE_4))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_3))
                        // 1. Space Profile Section
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_2))
                                .child(mono_section_overline("SPACE PROFILE"))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(spacing::SPACE_1))
                                        .child(
                                            div()
                                                .font_family(typography::FONT_TABULAR_MONO)
                                                .text_size(px(typography::TEXT_2XS))
                                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                                .child("NAME"),
                                        )
                                        .child(form.name_input.clone()),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(spacing::SPACE_1))
                                        .child(
                                            div()
                                                .font_family(typography::FONT_TABULAR_MONO)
                                                .text_size(px(typography::TEXT_2XS))
                                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                                .child("TOPIC"),
                                        )
                                        .child(form.topic_input.clone()),
                                )
                                .when_some(form.logic.validation_error.clone(), |col, err_msg| {
                                    col.child(render_validation_error_box(err_msg))
                                })
                                .when_some(form.logic.status_notice.clone(), |col, notice| {
                                    col.child(render_status_notice_box(notice))
                                })
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_end()
                                        .child(
                                            mono_cta_button(
                                                "space-customize-save-btn",
                                                "[SAVE]",
                                                true,
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.submit_customize_space_profile(cx);
                                            })),
                                        ),
                                ),
                        )
                        .child(mono_hairline_h())
                        // 2. Space Avatar Section
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_2))
                                .child(mono_section_overline("SPACE AVATAR"))
                                .child(
                                    div()
                                        .p(px(spacing::SPACE_2))
                                        .bg(mono_rgb(palette::BG_BASE))
                                        .border_1()
                                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(spacing::SPACE_3))
                                        .child(
                                            div()
                                                .min_w_0()
                                                .flex_1()
                                                .flex()
                                                .items_center()
                                                .gap(px(spacing::SPACE_2))
                                                .child(mono_avatar_tile(space_code, 36.0))
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .flex()
                                                        .flex_col()
                                                        .gap(px(spacing::SPACE_MICRO))
                                                        .child(
                                                            div()
                                                                .font_family(
                                                                    typography::FONT_TABULAR_MONO,
                                                                )
                                                                .text_size(px(typography::TEXT_SM))
                                                                .font_weight(FontWeight::BOLD)
                                                                .text_color(mono_rgb(
                                                                    palette::PURE_WHITE,
                                                                ))
                                                                .truncate()
                                                                .child(SharedString::from(
                                                                    space_name.clone(),
                                                                )),
                                                        )
                                                        .child(
                                                            div()
                                                                .font_family(
                                                                    typography::FONT_TABULAR_MONO,
                                                                )
                                                                .text_size(px(typography::TEXT_2XS))
                                                                .text_color(mono_rgb(
                                                                    palette::TEXT_MUTED,
                                                                ))
                                                                .child(
                                                                    "PNG, JPEG, or WebP (max 8 MiB)",
                                                                ),
                                                        ),
                                                ),
                                        )
                                        .child(
                                            mono_framed_action_button(
                                                "space-customize-avatar-btn",
                                                "[CHOOSE AVATAR]",
                                            )
                                            .flex_shrink_0()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.pick_space_avatar(cx);
                                            })),
                                        ),
                                ),
                        )
                        .child(mono_hairline_h())
                        // 3. Manage Rooms in Space Section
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
                                        .child(mono_section_overline("MANAGE ROOMS IN SPACE"))
                                        .child(
                                            div()
                                                .font_family(typography::FONT_TABULAR_MONO)
                                                .text_size(px(typography::TEXT_2XS))
                                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                                .child(SharedString::from(channels_count_tag)),
                                        ),
                                )
                                .child(
                                    div()
                                        .id("space-customize-channels-scroll")
                                        .max_h(px(220.0))
                                        .overflow_y_scroll()
                                        .bg(mono_rgb(palette::BG_BASE))
                                        .border_1()
                                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                        .flex()
                                        .flex_col()
                                        .when(!has_channels, |list| {
                                            list.child(
                                                div()
                                                    .p(px(spacing::SPACE_3))
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                                    .child("No joined rooms available yet."),
                                            )
                                        })
                                        .when(has_channels, |list| list.children(channel_rows)),
                                ),
                        )
                        // 4. Leave Space Two-Step Confirmation Footer Strip
                        .child(
                            div()
                                .pt(px(spacing::SPACE_3))
                                .border_t_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_2))
                                .when(!confirm_leave, |footer| {
                                    footer.child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(spacing::SPACE_2))
                                            .child(
                                                mono_ghost_button(
                                                    "space-customize-leave-btn",
                                                    "[LEAVE SPACE]",
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.customize_space_form
                                                        .logic
                                                        .request_leave_confirmation();
                                                    cx.notify();
                                                })),
                                            )
                                            .child(
                                                mono_ghost_button(
                                                    "space-customize-close-footer-btn",
                                                    "[CLOSE]",
                                                )
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.close_modal(window, cx);
                                                })),
                                            ),
                                    )
                                })
                                .when(confirm_leave, |footer| {
                                    footer.child(
                                        div()
                                            .p(px(spacing::SPACE_2))
                                            .bg(mono_rgb(palette::BG_BASE))
                                            .border_l_2()
                                            .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                            .flex()
                                            .flex_col()
                                            .gap(px(spacing::SPACE_2))
                                            .child(
                                                div()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                                    .child(
                                                        "Confirm leaving this Space? Joined rooms stay in your room list.",
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .justify_end()
                                                    .gap(px(spacing::SPACE_2))
                                                    .child(
                                                        mono_ghost_button(
                                                            "space-customize-leave-cancel-btn",
                                                            "[CANCEL]",
                                                        )
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.customize_space_form
                                                                .logic
                                                                .cancel_leave_confirmation();
                                                            cx.notify();
                                                        })),
                                                    )
                                                    .child(
                                                        mono_cta_button(
                                                            "space-customize-leave-confirm-btn",
                                                            "[CONFIRM LEAVE]",
                                                            true,
                                                        )
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.confirm_leave_space(
                                                                    window, cx,
                                                                );
                                                            },
                                                        )),
                                                    ),
                                            ),
                                    )
                                }),
                        ),
                ),
        )
        .into_any_element()
}

fn render_manage_channel_row(
    idx: usize,
    space_id: &str,
    entry: SpaceChannelEntry,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let prefix = match entry.kind {
        RoomKind::Text => "#",
        RoomKind::Voice => "◈",
    };
    let label = format!("{prefix} {}", entry.name);
    let target_space_id = space_id.to_owned();
    let target_room_id = entry.room_id.clone();

    let action_btn = if entry.in_space {
        mono_ghost_button(
            SharedString::from(format!("space-channel-remove-{idx}")),
            "[REMOVE]",
        )
        .flex_shrink_0()
        .on_click(cx.listener(move |this, _, _, _| {
            this.dispatch(CoreCommand::RemoveRoomFromSpace {
                space_id: target_space_id.clone(),
                room_id: target_room_id.clone(),
            });
        }))
    } else {
        mono_framed_action_button(
            SharedString::from(format!("space-channel-add-{idx}")),
            "[ADD]",
        )
        .flex_shrink_0()
        .on_click(cx.listener(move |this, _, _, _| {
            this.dispatch(CoreCommand::AddRoomToSpace {
                space_id: target_space_id.clone(),
                room_id: target_room_id.clone(),
            });
        }))
    };

    div()
        .id(SharedString::from(format!("space-channel-row-{idx}")))
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_2))
        .border_b_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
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
                .text_size(px(typography::TEXT_SM))
                .when(entry.in_space, |el| el.font_weight(FontWeight::BOLD))
                .text_color(mono_rgb(if entry.in_space {
                    palette::PURE_WHITE
                } else {
                    palette::TEXT_SECONDARY
                }))
                .child(SharedString::from(label)),
        )
        .child(action_btn)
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

fn render_status_notice_box(msg: String) -> AnyElement {
    div()
        .pl(px(spacing::SPACE_3))
        .pr(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(palette::BG_BASE))
        .border_l_2()
        .border_color(mono_rgb(palette::BORDER_STRONG))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_XS))
        .text_color(mono_rgb(palette::TEXT_SECONDARY))
        .child(SharedString::from(msg))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_room(
        id: &str,
        space_id: &str,
        name: &str,
        kind: RoomKind,
        is_direct: bool,
        is_invited: bool,
    ) -> RoomItem {
        RoomItem {
            id: id.to_owned(),
            space_id: space_id.to_owned(),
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

    fn make_space(id: &str, name: &str, child_room_ids: Vec<&str>) -> SpaceItem {
        SpaceItem {
            id: id.to_owned(),
            code: SpaceItem::derive_code(name),
            name: name.to_owned(),
            child_room_ids: child_room_ids.into_iter().map(str::to_owned).collect(),
            is_synthetic_dm_bucket: false,
        }
    }

    #[test]
    fn create_space_form_validates_name_topic_and_invites() {
        // Blank / whitespace-only name rejected.
        assert!(validate_create_space_form("", "", "").is_err());
        assert!(validate_create_space_form("   \t\n ", "topic", "").is_err());

        // Valid name + optional topic + comma/whitespace/newline-separated deduplicated invites.
        let cmd = validate_create_space_form(
            "  Ratrix Core  ",
            "  Monochrome engineering  ",
            " @alice:matrix.org , @bob:localhost:8008\n@carol:example.org   @alice:matrix.org ; ",
        )
        .unwrap();
        assert_eq!(
            cmd,
            CoreCommand::CreateSpace {
                name: "Ratrix Core".to_owned(),
                topic: Some("Monochrome engineering".to_owned()),
                invite_user_ids: vec![
                    "@alice:matrix.org".to_owned(),
                    "@bob:localhost:8008".to_owned(),
                    "@carol:example.org".to_owned(),
                ],
            }
        );

        // Blank topic normalizes to None, blank invites normalize to empty Vec.
        let minimal = validate_create_space_form("Ops", "   ", " , \n ").unwrap();
        assert_eq!(
            minimal,
            CoreCommand::CreateSpace {
                name: "Ops".to_owned(),
                topic: None,
                invite_user_ids: Vec::new(),
            }
        );

        // Malformed invite MXIDs rejected.
        for bad_invites in [
            "alice",
            "alice:matrix.org",
            "@alice",
            "@:matrix.org",
            "@alice:",
            "@alice:matrix.org, !room:matrix.org",
            "@ali ce:matrix.org",
        ] {
            assert!(
                validate_create_space_form("Ops", "", bad_invites).is_err(),
                "expected malformed invite input `{bad_invites}` to be rejected"
            );
        }
    }

    #[test]
    fn customize_space_state_validates_profile_and_two_step_leave() {
        let mut state = CustomizeSpaceState::default();
        state.open(
            "!space:matrix.org".to_owned(),
            "Ratrix Labs".to_owned(),
            "Systems & RTC".to_owned(),
        );

        // Blank name is rejected with validation_error.
        assert!(state.prepare_save_profile("   ", "Systems & RTC").is_err());
        assert!(state.validation_error.is_some());

        // Typing clears transient errors/notices.
        state.on_field_changed();
        assert!(state.validation_error.is_none());
        assert!(state.status_notice.is_none());

        // Unchanged name and topic detected without emitting a redundant command.
        assert!(state
            .prepare_save_profile("  Ratrix Labs ", " Systems & RTC ")
            .is_err());
        assert!(state.validation_error.is_none());
        assert!(state.status_notice.is_some());

        // Name-only change produces exact UpdateSpaceProfile payload with topic: None.
        let rename_cmd = state
            .prepare_save_profile("Ratrix HQ", "Systems & RTC")
            .unwrap();
        assert_eq!(
            rename_cmd,
            CoreCommand::UpdateSpaceProfile {
                space_id: "!space:matrix.org".to_owned(),
                name: Some("Ratrix HQ".to_owned()),
                topic: None,
            }
        );

        // Topic-only change produces exact UpdateSpaceProfile payload with name: None.
        let topic_cmd = state
            .prepare_save_profile("Ratrix HQ", "Pure monochrome comms")
            .unwrap();
        assert_eq!(
            topic_cmd,
            CoreCommand::UpdateSpaceProfile {
                space_id: "!space:matrix.org".to_owned(),
                name: None,
                topic: Some("Pure monochrome comms".to_owned()),
            }
        );

        // Changing both produces both Some(...) fields (and clearing topic sends Some("")).
        let both_cmd = state.prepare_save_profile("Ratrix", "").unwrap();
        assert_eq!(
            both_cmd,
            CoreCommand::UpdateSpaceProfile {
                space_id: "!space:matrix.org".to_owned(),
                name: Some("Ratrix".to_owned()),
                topic: Some(String::new()),
            }
        );

        // Two-step leave confirmation guards against accidental single-click leave.
        assert!(!state.confirm_leave);
        assert!(state.confirm_leave_command().is_err());

        state.request_leave_confirmation();
        assert!(state.confirm_leave);

        state.cancel_leave_confirmation();
        assert!(!state.confirm_leave);
        assert!(state.confirm_leave_command().is_err());

        state.request_leave_confirmation();
        let leave_cmd = state.confirm_leave_command().unwrap();
        assert_eq!(
            leave_cmd,
            CoreCommand::LeaveSpace {
                space_id: "!space:matrix.org".to_owned(),
            }
        );
        assert!(!state.confirm_leave);
    }

    #[test]
    fn manageable_space_channels_excludes_dms_and_invites_and_marks_membership() {
        let spaces = vec![
            SpaceItem::synthetic_dm_bucket(vec!["!dm:hs".to_owned(), "!orphan:hs".to_owned()]),
            make_space("!space-a:hs", "Alpha", vec!["!general:hs", "!shared:hs"]),
            make_space("!space-b:hs", "Beta", vec!["!shared:hs", "!voice:hs"]),
        ];
        let rooms = vec![
            make_room(
                "!dm:hs",
                SYNTHETIC_DM_SPACE_ID,
                "Alice",
                RoomKind::Text,
                true,
                false,
            ),
            make_room(
                "!invited:hs",
                SYNTHETIC_DM_SPACE_ID,
                "pending-room",
                RoomKind::Text,
                false,
                true,
            ),
            make_room(
                "!orphan:hs",
                SYNTHETIC_DM_SPACE_ID,
                "ungrouped",
                RoomKind::Text,
                false,
                false,
            ),
            make_room(
                "!general:hs",
                "!space-a:hs",
                "general",
                RoomKind::Text,
                false,
                false,
            ),
            // Multi-space room whose primary space_id is !space-b:hs but is also in !space-a:hs's child_room_ids
            make_room(
                "!shared:hs",
                "!space-b:hs",
                "shared",
                RoomKind::Text,
                false,
                false,
            ),
            make_room(
                "!voice:hs",
                "!space-b:hs",
                "lounge",
                RoomKind::Voice,
                false,
                false,
            ),
        ];

        let channels = collect_manageable_space_channels("!space-a:hs", &spaces, &rooms);
        assert_eq!(channels.len(), 4);

        // Excludes DM and invited rooms.
        assert!(!channels.iter().any(|c| c.room_id == "!dm:hs"));
        assert!(!channels.iter().any(|c| c.room_id == "!invited:hs"));

        // Rooms in !space-a:hs come first (general, shared), followed by available rooms (lounge, ungrouped).
        assert_eq!(channels[0].room_id, "!general:hs");
        assert!(channels[0].in_space);
        assert_eq!(channels[1].room_id, "!shared:hs");
        assert!(channels[1].in_space);
        assert_eq!(channels[2].room_id, "!voice:hs");
        assert_eq!(channels[2].kind, RoomKind::Voice);
        assert!(!channels[2].in_space);
        assert_eq!(channels[3].room_id, "!orphan:hs");
        assert!(!channels[3].in_space);
    }

    #[test]
    fn join_space_input_accepts_links_uris_aliases_and_ids_with_preview() {
        let matrix_to = validate_join_space_input(
            "  https://matrix.to/#/!space:matrix.org?via=matrix.org&via=example.org  ",
        )
        .unwrap();
        assert_eq!(
            matrix_to.dispatch_target,
            "https://matrix.to/#/!space:matrix.org?via=matrix.org&via=example.org"
        );
        assert_eq!(matrix_to.canonical_target, "!space:matrix.org");
        assert_eq!(matrix_to.via_servers, vec!["matrix.org", "example.org"]);
        assert_eq!(
            matrix_to.preview_text,
            "Target: !space:matrix.org (via 2 servers)"
        );

        let matrix_uri = validate_join_space_input("matrix:r/engineering:example.org").unwrap();
        assert_eq!(
            matrix_uri.dispatch_target,
            "matrix:r/engineering:example.org"
        );
        assert_eq!(matrix_uri.canonical_target, "#engineering:example.org");
        assert!(matrix_uri.via_servers.is_empty());
        assert_eq!(matrix_uri.preview_text, "Target: #engineering:example.org");

        let alias = validate_join_space_input("  #ratrix:matrix.org ").unwrap();
        assert_eq!(alias.dispatch_target, "#ratrix:matrix.org");
        assert_eq!(alias.canonical_target, "#ratrix:matrix.org");
        assert_eq!(alias.preview_text, "Target: #ratrix:matrix.org");

        let room_id = validate_join_space_input("!abc123:hs.example").unwrap();
        assert_eq!(room_id.dispatch_target, "!abc123:hs.example");
        assert_eq!(room_id.canonical_target, "!abc123:hs.example");
        assert_eq!(room_id.preview_text, "Target: !abc123:hs.example");
    }

    #[test]
    fn join_space_input_rejects_empty_user_links_and_malformed_targets() {
        for invalid in [
            "",
            "   \t\n ",
            "@user:matrix.org",
            "https://matrix.to/#/@user:matrix.org",
            "matrix:u/alice:matrix.org",
            "not-a-matrix-target",
            "#missingserver",
            "https://example.com/#/#space:matrix.org",
        ] {
            let err = validate_join_space_input(invalid).unwrap_err();
            assert!(
                !err.trim().is_empty(),
                "expected non-empty error message for invalid target `{invalid}`"
            );
        }
    }

    #[test]
    fn add_space_modal_state_switches_tabs_and_resets_stale_errors() {
        let mut state = AddSpaceModalState::default();
        assert_eq!(state.tab, AddSpaceModalTab::Create);
        assert!(state.create_error.is_none());
        assert!(state.join_error.is_none());

        state.create_error = Some("Enter a Space name before creating.".to_owned());
        state.switch_tab(AddSpaceModalTab::Join);
        assert_eq!(state.tab, AddSpaceModalTab::Join);
        assert!(state.create_error.is_none());
        assert!(state.join_error.is_none());

        state.join_error = Some("Invalid Space or room target".to_owned());
        state.reset();
        assert_eq!(state.tab, AddSpaceModalTab::Create);
        assert!(state.create_error.is_none());
        assert!(state.join_error.is_none());
    }
}
