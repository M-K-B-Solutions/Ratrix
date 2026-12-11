//! Sharp `0px` monochrome New Direct Message / Add Friend Modal (`@user:server` + User Directory Search).

use gpui::{
    div, prelude::*, px, AnyElement, App, Context, Entity, Focusable, FontWeight, MouseButton,
    SharedString, Window,
};
use ratrix_core::{
    normalize_user_search_query, validate_matrix_user_id, CoreCommand, UserSearchResult,
    DEFAULT_USER_SEARCH_LIMIT,
};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    components::text_input::{InputEvent, MonoTextInput},
    shell::RatrixShell,
    style::{
        modal_scrim_bg, mono_avatar_tile, mono_cta_button, mono_framed_action_button,
        mono_ghost_button, mono_hairline_h, mono_modal_header, mono_rgb, mono_section_overline,
    },
    timeline_state::derive_monogram_initials,
};

/// Pure, GPUI-free state transitions for the New Direct Message / Add Friend modal.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DmModalState {
    pub validation_error: Option<String>,
    pub has_searched: bool,
    pub last_submitted_query: Option<String>,
}

impl DmModalState {
    pub fn reset(&mut self) {
        self.validation_error = None;
        self.has_searched = false;
        self.last_submitted_query = None;
    }

    pub fn on_query_changed(&mut self) {
        self.validation_error = None;
    }

    /// Validates a user directory search query and transitions modal search state.
    pub fn prepare_search(&mut self, raw: &str) -> Result<CoreCommand, String> {
        let Some(query) = normalize_user_search_query(raw) else {
            let err = "Enter a username, display name, or @user:server to search.".to_owned();
            self.validation_error = Some(err.clone());
            return Err(err);
        };
        self.validation_error = None;
        self.has_searched = true;
        self.last_submitted_query = Some(query.clone());
        Ok(CoreCommand::SearchUsers {
            query,
            limit: DEFAULT_USER_SEARCH_LIMIT,
        })
    }

    /// Validates a fully-qualified `@user:server` MXID for starting a 1:1 encrypted DM.
    pub fn prepare_start_dm(&mut self, raw: &str) -> Result<CoreCommand, String> {
        match validate_matrix_user_id(raw) {
            Ok(user_id) => {
                self.validation_error = None;
                Ok(CoreCommand::StartDirectMessage { user_id })
            }
            Err(err) => {
                self.validation_error = Some(err.clone());
                Err(err)
            }
        }
    }

    /// Resolves pressing Enter in the query input:
    /// - A valid `@user:server` MXID starts (or opens) the 1:1 DM directly.
    /// - Any other non-empty query searches the homeserver user directory.
    pub fn prepare_enter_submit(&mut self, raw: &str) -> Result<CoreCommand, String> {
        if validate_matrix_user_id(raw).is_ok() {
            self.prepare_start_dm(raw)
        } else {
            self.prepare_search(raw)
        }
    }
}

/// Interactive GPUI form state for the New Direct Message / Add Friend modal.
pub struct DmModalFormState {
    pub query_input: Entity<MonoTextInput>,
    pub logic: DmModalState,
}

impl DmModalFormState {
    pub fn new(cx: &mut Context<RatrixShell>) -> Self {
        Self {
            query_input: cx.new(|cx| {
                MonoTextInput::new("@user:server or search display name...", false, true, cx)
            }),
            logic: DmModalState::default(),
        }
    }

    pub fn focus_initial(&self, window: &mut Window, cx: &mut App) {
        let handle = self.query_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    pub fn reset(&mut self, cx: &mut Context<RatrixShell>) {
        self.logic.reset();
        self.query_input.update(cx, |inp, cx| inp.clear(cx));
    }

    pub fn handle_query_event(&mut self, event: &InputEvent) -> bool {
        match event {
            InputEvent::Changed => {
                self.logic.on_query_changed();
                false
            }
            InputEvent::Submit => true,
            _ => false,
        }
    }
}

/// Validates a Matrix User ID (`@localpart:server`) for starting a Direct Message.
pub fn validate_dm_user_id(raw: &str) -> Result<String, String> {
    validate_matrix_user_id(raw)
}

pub fn render_dm_modal(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let state = shell.state();
    let form = &shell.dm_modal_form;
    let current_input = form.query_input.read(cx).text().to_owned();
    let direct_mxid = validate_dm_user_id(&current_input).ok();
    let is_loading = state.user_search_loading;
    let active_query = state.user_search_query.clone();
    let results = &state.user_search_results;
    let has_searched = form.logic.has_searched || !active_query.is_empty();

    let status_tag = if is_loading {
        "Searching...".to_owned()
    } else if !results.is_empty() {
        format!("{} found", results.len())
    } else if has_searched {
        "0 found".to_owned()
    } else {
        String::new()
    };

    let result_rows: Vec<AnyElement> = results
        .iter()
        .enumerate()
        .map(|(idx, user)| render_search_result_row(idx, user, cx))
        .collect();
    let has_results = !result_rows.is_empty();

    div()
        .id("dm-modal-backdrop")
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
                .id("dm-modal-panel")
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
                    "New Direct Message · Add Friend",
                    "dm-modal-close-btn",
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
                        // Query / MXID input + Search button
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_2))
                                .child(mono_section_overline("Find User or Enter Matrix ID"))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(spacing::SPACE_2))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .child(form.query_input.clone()),
                                        )
                                        .child(
                                            mono_framed_action_button(
                                                "dm-modal-search-btn",
                                                if is_loading { "Searching" } else { "Search" },
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.submit_dm_search(cx);
                                            })),
                                        ),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_UI_SANS)
                                        .text_size(px(typography::TEXT_XS))
                                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                        .child("Search your homeserver user directory or enter a full @user:server ID to start an encrypted 1:1 DM."),
                                ),
                        )
                        // Direct @user:server quick-start card when input is a valid MXID
                        .when_some(direct_mxid, |col, valid_mxid| {
                            let uid_for_click = valid_mxid.clone();
                            col.child(
                                div()
                                    .p(px(spacing::SPACE_2))
                                    .bg(mono_rgb(palette::BG_BASE))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_STRONG))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex()
                                            .items_center()
                                            .gap(px(spacing::SPACE_2))
                                            .child(mono_avatar_tile(
                                                derive_monogram_initials(&valid_mxid),
                                                28.0,
                                            ))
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
                                                            .child(SharedString::from(valid_mxid)),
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
                                                            .child("Direct encrypted 1:1 DM"),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        mono_cta_button(
                                            "dm-modal-direct-start-btn",
                                            "Message",
                                            true,
                                        )
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.start_dm_with_user_id(
                                                uid_for_click.clone(),
                                                window,
                                                cx,
                                            );
                                        })),
                                    ),
                            )
                        })
                        .when_some(form.logic.validation_error.clone(), |col, err_msg| {
                            col.child(render_validation_error_box(err_msg))
                        })
                        .child(mono_hairline_h())
                        // Scrollable user search results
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
                                        .child(mono_section_overline("Directory Results"))
                                        .when(!status_tag.is_empty(), |hdr| {
                                            hdr.child(
                                                div()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_2XS))
                                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                                    .child(SharedString::from(status_tag)),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .id("dm-modal-results-scroll")
                                        .max_h(px(260.0))
                                        .overflow_y_scroll()
                                        .flex()
                                        .flex_col()
                                        .when(is_loading, |list| {
                                            list.child(render_empty_results_note(
                                                "Searching user directory...".to_owned(),
                                            ))
                                        })
                                        .when(!is_loading && has_results, |list| {
                                            list.children(result_rows)
                                        })
                                        .when(
                                            !is_loading && !has_results && has_searched,
                                            |list| {
                                                let shown_query = form
                                                    .logic
                                                    .last_submitted_query
                                                    .as_deref()
                                                    .filter(|q| !q.is_empty())
                                                    .unwrap_or(&active_query);
                                                list.child(render_empty_results_note(format!(
                                                    "No directory matches for \"{shown_query}\". You can still enter a full @user:server ID above."
                                                )))
                                            },
                                        )
                                        .when(
                                            !is_loading && !has_results && !has_searched,
                                            |list| {
                                                list.child(render_empty_results_note(
                                                    "Type a name or @user:server and press Search."
                                                        .to_owned(),
                                                ))
                                            },
                                        ),
                                ),
                        )
                        // Footer actions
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
                                    mono_ghost_button("dm-modal-cancel-btn", "Cancel").on_click(
                                        cx.listener(|this, _, window, cx| {
                                            this.close_modal(window, cx);
                                        }),
                                    ),
                                )
                                .child(
                                    mono_cta_button("dm-modal-submit-btn", "Start DM", true)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.submit_dm_direct_form(window, cx);
                                        })),
                                ),
                        ),
                ),
        )
        .into_any_element()
}

fn render_search_result_row(
    idx: usize,
    user: &UserSearchResult,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let label = user.display_label();
    let initials = derive_monogram_initials(&label);
    let user_id_display = user.user_id.clone();
    let user_id_action = user.user_id.clone();

    div()
        .id(SharedString::from(format!("dm-search-result-{idx}")))
        .py(px(spacing::SPACE_2))
        .px(px(spacing::SPACE_2))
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
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .child(mono_avatar_tile(initials, 28.0))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_MICRO))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_SM))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .truncate()
                                .child(SharedString::from(label)),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .truncate()
                                .child(SharedString::from(user_id_display)),
                        ),
                ),
        )
        .child(
            mono_cta_button(
                SharedString::from(format!("dm-search-start-{idx}")),
                "Message",
                true,
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.start_dm_with_user_id(user_id_action.clone(), window, cx);
            })),
        )
        .into_any_element()
}

fn render_empty_results_note(text: String) -> AnyElement {
    div()
        .py(px(spacing::SPACE_2))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_XS))
        .text_color(mono_rgb(palette::TEXT_MUTED))
        .child(SharedString::from(text))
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
    fn validate_dm_user_id_accepts_valid_and_rejects_malformed_mxids() {
        assert_eq!(
            validate_dm_user_id("  @alice:matrix.org  ").unwrap(),
            "@alice:matrix.org"
        );
        assert_eq!(
            validate_dm_user_id("@bob:localhost:8008").unwrap(),
            "@bob:localhost:8008"
        );
        for bad in [
            "",
            "   ",
            "alice",
            "alice:matrix.org",
            "@alice",
            "@:matrix.org",
            "@alice:",
            "@ali ce:matrix.org",
            "!room:matrix.org",
            "#alias:matrix.org",
        ] {
            assert!(
                validate_dm_user_id(bad).is_err(),
                "expected `{bad}` to be rejected"
            );
        }
    }

    #[test]
    fn dm_modal_state_transitions_cover_search_direct_dm_enter_and_reset() {
        let mut state = DmModalState::default();
        assert!(!state.has_searched);
        assert!(state.validation_error.is_none());

        // Empty search records an inline validation error without marking searched.
        assert!(state.prepare_search("   ").is_err());
        assert!(state.validation_error.is_some());
        assert!(!state.has_searched);

        // Typing clears validation error.
        state.on_query_changed();
        assert!(state.validation_error.is_none());

        // Free-form Enter submits CoreCommand::SearchUsers and marks searched.
        let search_cmd = state.prepare_enter_submit("  alice  ").unwrap();
        assert_eq!(
            search_cmd,
            CoreCommand::SearchUsers {
                query: "alice".to_owned(),
                limit: DEFAULT_USER_SEARCH_LIMIT,
            }
        );
        assert!(state.has_searched);
        assert_eq!(state.last_submitted_query.as_deref(), Some("alice"));
        assert!(state.validation_error.is_none());

        // Direct submit with a non-MXID fails validation and sets error.
        assert!(state.prepare_start_dm("alice").is_err());
        assert!(state.validation_error.is_some());

        // Enter with a valid @user:server submits CoreCommand::StartDirectMessage and clears error.
        let dm_cmd = state.prepare_enter_submit(" @alice:matrix.org ").unwrap();
        assert_eq!(
            dm_cmd,
            CoreCommand::StartDirectMessage {
                user_id: "@alice:matrix.org".to_owned(),
            }
        );
        assert!(state.validation_error.is_none());

        // Reset restores clean initial modal state.
        state.reset();
        assert!(!state.has_searched);
        assert!(state.last_submitted_query.is_none());
        assert!(state.validation_error.is_none());
    }
}
