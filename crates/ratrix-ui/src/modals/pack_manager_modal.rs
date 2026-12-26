//! Pure-monochrome MSC2545 Image Pack Manager Modal (`SPEC.md` §4.5 & §5.3).
//!
//! Allows viewing inherited Space + Room + Account packs in precedence order,
//! creating/deleting room or Space packs, uploading custom emojis/stickers,
//! renaming shortcodes, toggling usage (`emoticon` / `sticker`), and removing entries.

use std::sync::Arc;

use gpui::{
    div, img, prelude::*, px, AnyElement, App, Context, Entity, FontWeight, ImageSource,
    MouseButton, ObjectFit, RenderImage, SharedString, Window,
};
use ratrix_core::{validate_shortcode, CoreCommand, ImagePackUsage, PackScope};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    components::text_input::MonoTextInput,
    layouts::shared::render_mxc_image_box,
    shell::RatrixShell,
    style::{
        modal_scrim_bg, mono_cta_button, mono_ghost_button, mono_hairline_h, mono_modal_header,
        mono_rgb, mono_section_overline, mono_toggle_button,
    },
    timeline_state::format_byte_size,
};

/// Staged local image file validated off-thread before uploading to Matrix media repo.
#[derive(Clone)]
pub struct StagedPackImage {
    pub filename: String,
    pub mime_type: String,
    pub bytes: Arc<[u8]>,
    pub width: u32,
    pub height: u32,
    pub preview: Option<Arc<RenderImage>>,
}

/// Interactive state for the Pack Manager modal.
pub struct PackManagerFormState {
    pub target_is_space: bool,
    pub selected_state_key: String,
    pub new_pack_key_input: Entity<MonoTextInput>,
    pub new_pack_name_input: Entity<MonoTextInput>,
    pub upload_shortcode_input: Entity<MonoTextInput>,
    pub upload_use_emoticon: bool,
    pub upload_use_sticker: bool,
    pub staged_file: Option<StagedPackImage>,
    pub editing_shortcode: Option<String>,
    pub edit_shortcode_input: Entity<MonoTextInput>,
    pub edit_use_emoticon: bool,
    pub edit_use_sticker: bool,
    pub validation_error: Option<String>,
}

impl PackManagerFormState {
    pub fn new(cx: &mut Context<RatrixShell>) -> Self {
        Self {
            target_is_space: false,
            selected_state_key: String::new(),
            new_pack_key_input: cx
                .new(|cx| MonoTextInput::new("Pack ID (optional)", false, true, cx)),
            new_pack_name_input: cx
                .new(|cx| MonoTextInput::new("Pack display name...", false, false, cx)),
            upload_shortcode_input: cx
                .new(|cx| MonoTextInput::new("shortcode (a-z, 0-9, -, _)", false, true, cx)),
            upload_use_emoticon: true,
            upload_use_sticker: true,
            staged_file: None,
            editing_shortcode: None,
            edit_shortcode_input: cx.new(|cx| MonoTextInput::new("new shortcode", false, true, cx)),
            edit_use_emoticon: true,
            edit_use_sticker: true,
            validation_error: None,
        }
    }

    pub fn focus_initial(&self, window: &mut Window, cx: &mut gpui::App) {
        self.upload_shortcode_input
            .update(cx, |input, cx| input.focus(window, cx));
    }

    pub fn clear_staged_file(&mut self, window: Option<&mut Window>, cx: &mut App) {
        if let Some(staged) = self.staged_file.take() {
            if let Some(preview) = staged.preview {
                cx.drop_image(preview, window);
            }
        }
    }
}

/// Renders the sharp `0px` monochrome MSC2545 Pack Manager modal.
pub fn render_pack_manager_modal(
    shell: &mut RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state();
    let active_room_id = state.active_room_id.clone();
    let active_room_name = state
        .active_room()
        .map(|r| r.name.clone())
        .unwrap_or_else(|| "unselected".to_owned());
    let parent_space = state
        .active_space()
        .filter(|s| !s.is_synthetic_dm_bucket)
        .cloned();
    let resolved = state.resolved_packs_for_active_room();

    let target_is_space = shell.pack_manager_form.target_is_space && parent_space.is_some();
    let target_id = if target_is_space {
        parent_space
            .as_ref()
            .map(|s| s.id.clone())
            .unwrap_or_else(|| active_room_id.clone())
    } else {
        active_room_id.clone()
    };
    let target_label = if target_is_space {
        parent_space
            .as_ref()
            .map(|s| format!("Space: {}", s.name))
            .unwrap_or_else(|| "Space".to_owned())
    } else {
        format!("Room: #{active_room_name}")
    };

    let selected_state_key = shell.pack_manager_form.selected_state_key.clone();
    let new_key_input = shell.pack_manager_form.new_pack_key_input.clone();
    let new_name_input = shell.pack_manager_form.new_pack_name_input.clone();
    let upload_sc_input = shell.pack_manager_form.upload_shortcode_input.clone();
    let upload_sc_text = upload_sc_input.read(cx).text().trim().to_owned();
    let sc_check = if upload_sc_text.is_empty() {
        None
    } else {
        Some(validate_shortcode(&upload_sc_text))
    };
    let upload_use_emoticon = shell.pack_manager_form.upload_use_emoticon;
    let upload_use_sticker = shell.pack_manager_form.upload_use_sticker;
    let staged_file = shell.pack_manager_form.staged_file.clone();
    let editing_sc = shell.pack_manager_form.editing_shortcode.clone();
    let edit_sc_input = shell.pack_manager_form.edit_shortcode_input.clone();
    let edit_use_emoticon = shell.pack_manager_form.edit_use_emoticon;
    let edit_use_sticker = shell.pack_manager_form.edit_use_sticker;
    let validation_error = shell
        .pack_manager_form
        .validation_error
        .clone()
        .or_else(|| state.last_error.clone());

    // Available state keys for the active editable target
    let target_pack_keys: Vec<(String, String)> = state
        .room_image_packs
        .get(&target_id)
        .map(|m| {
            m.iter()
                .map(|(k, p)| (k.clone(), p.effective_title()))
                .collect()
        })
        .unwrap_or_default();

    let mut key_buttons: Vec<AnyElement> = Vec::new();
    let has_default = target_pack_keys.iter().any(|(k, _)| k.is_empty());
    if !has_default {
        let active = selected_state_key.is_empty();
        key_buttons.push(
            mono_toggle_button("pm-key-default", "Default", active)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.pack_manager_form.selected_state_key.clear();
                    this.pack_manager_form.editing_shortcode = None;
                    cx.notify();
                }))
                .into_any_element(),
        );
    }
    for (idx, (k, title)) in target_pack_keys.iter().enumerate() {
        let active = *k == selected_state_key;
        let k_click = k.clone();
        let label = if k.is_empty() {
            format!("Default · {title}")
        } else {
            format!("{k} · {title}")
        };
        key_buttons.push(
            mono_toggle_button(SharedString::from(format!("pm-key-{idx}")), label, active)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.pack_manager_form.selected_state_key = k_click.clone();
                    this.pack_manager_form.editing_shortcode = None;
                    cx.notify();
                }))
                .into_any_element(),
        );
    }

    // Build inherited + local pack entries view
    let mut pack_blocks: Vec<AnyElement> = Vec::new();
    for (p_idx, pack) in resolved.packs.iter().enumerate() {
        let is_editable_target = match &pack.scope {
            PackScope::Room { room_id } => !target_is_space && *room_id == target_id,
            PackScope::Space { space_id, .. } => target_is_space && *space_id == target_id,
            PackScope::AccountDirect | PackScope::AccountReferenced { .. } => false,
        };
        let pack_scope_id = match &pack.scope {
            PackScope::Room { room_id } | PackScope::AccountReferenced { room_id } => {
                room_id.clone()
            }
            PackScope::Space { space_id, .. } => space_id.clone(),
            PackScope::AccountDirect => String::new(),
        };
        let pack_state_key = pack.state_key.clone();

        let mut entry_rows: Vec<AnyElement> = Vec::with_capacity(pack.entries.len());
        for (e_idx, item) in pack.entries.iter().enumerate() {
            let sc = item.entry.shortcode.clone();
            let is_editing = is_editable_target
                && pack_state_key == selected_state_key
                && editing_sc.as_deref() == Some(sc.as_str());

            let thumb = render_mxc_image_box(
                shell,
                SharedString::from(format!("pm-img-{p_idx}-{e_idx}")),
                &item.entry.mxc_uri,
                &sc,
                28.0,
                28.0,
                true,
            );

            let mut tags = Vec::new();
            if item.entry.usage.emoticon {
                tags.push("Emote");
            }
            if item.entry.usage.sticker {
                tags.push("Sticker");
            }
            if item.overridden_for_emoticon || item.overridden_for_sticker {
                tags.push("Overridden");
            }
            let tags_str = tags.join(" · ");

            let sc_for_edit = sc.clone();
            let usage_for_edit = item.entry.usage;
            let scope_for_del = pack_scope_id.clone();
            let key_for_del = pack_state_key.clone();
            let sc_for_del = sc.clone();

            let row = if is_editing {
                let scope_save = pack_scope_id.clone();
                let key_save = pack_state_key.clone();
                let old_sc_save = sc.clone();
                div()
                    .py(px(spacing::SPACE_2))
                    .pr(px(spacing::SPACE_2))
                    .pl(px(spacing::SPACE_2 - 2.0))
                    .bg(mono_rgb(palette::BG_HOVER))
                    .border_b_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .border_l_2()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(spacing::SPACE_2))
                            .child(thumb)
                            .child(div().flex_1().min_w_0().child(edit_sc_input.clone())),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(spacing::SPACE_1))
                                    .child(
                                        mono_toggle_button(
                                            SharedString::from(format!("pm-ed-em-{p_idx}-{e_idx}")),
                                            "Emote",
                                            edit_use_emoticon,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.pack_manager_form.edit_use_emoticon =
                                                    !this.pack_manager_form.edit_use_emoticon;
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                    .child(
                                        mono_toggle_button(
                                            SharedString::from(format!("pm-ed-st-{p_idx}-{e_idx}")),
                                            "Sticker",
                                            edit_use_sticker,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.pack_manager_form.edit_use_sticker =
                                                    !this.pack_manager_form.edit_use_sticker;
                                                cx.notify();
                                            }),
                                        ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(spacing::SPACE_1))
                                    .child(
                                        mono_cta_button(
                                            SharedString::from(format!(
                                                "pm-ed-save-{p_idx}-{e_idx}"
                                            )),
                                            "Save",
                                            true,
                                        )
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                let new_sc = this
                                                    .pack_manager_form
                                                    .edit_shortcode_input
                                                    .read(cx)
                                                    .text()
                                                    .trim()
                                                    .to_owned();
                                                let usage = ImagePackUsage {
                                                    emoticon: this
                                                        .pack_manager_form
                                                        .edit_use_emoticon,
                                                    sticker: this
                                                        .pack_manager_form
                                                        .edit_use_sticker,
                                                };
                                                if let Err(err) = validate_shortcode(&new_sc) {
                                                    this.pack_manager_form.validation_error =
                                                        Some(err);
                                                    cx.notify();
                                                    return;
                                                }
                                                if usage.is_empty() {
                                                    this.pack_manager_form.validation_error = Some(
                                                    "Select at least one usage (Emote or Sticker)."
                                                        .to_owned(),
                                                );
                                                    cx.notify();
                                                    return;
                                                }
                                                this.pack_manager_form.validation_error = None;
                                                this.pack_manager_form.editing_shortcode = None;
                                                this.dispatch(CoreCommand::UpdatePackEntry {
                                                    target_id: scope_save.clone(),
                                                    state_key: key_save.clone(),
                                                    old_shortcode: old_sc_save.clone(),
                                                    new_shortcode: new_sc,
                                                    body: None,
                                                    usage,
                                                });
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                    .child(
                                        mono_ghost_button(
                                            SharedString::from(format!(
                                                "pm-ed-cancel-{p_idx}-{e_idx}"
                                            )),
                                            "Cancel",
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.pack_manager_form.editing_shortcode = None;
                                                cx.notify();
                                            }),
                                        ),
                                    ),
                            ),
                    )
                    .into_any_element()
            } else {
                div()
                    .px(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_1))
                    .border_b_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(spacing::SPACE_2))
                            .min_w_0()
                            .child(thumb)
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_SM))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(mono_rgb(
                                        if item.overridden_for_emoticon
                                            && item.overridden_for_sticker
                                        {
                                            palette::TEXT_MUTED
                                        } else {
                                            palette::PURE_WHITE
                                        },
                                    ))
                                    .child(SharedString::from(format!(":{sc}:"))),
                            )
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                    .child(SharedString::from(tags_str)),
                            ),
                    )
                    .when(is_editable_target, |row| {
                        row.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_1))
                                .child(
                                    mono_ghost_button(
                                        SharedString::from(format!("pm-edit-{p_idx}-{e_idx}")),
                                        "Edit",
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, window, cx| {
                                            this.pack_manager_form.editing_shortcode =
                                                Some(sc_for_edit.clone());
                                            this.pack_manager_form.edit_use_emoticon =
                                                usage_for_edit.emoticon;
                                            this.pack_manager_form.edit_use_sticker =
                                                usage_for_edit.sticker;
                                            this.pack_manager_form.edit_shortcode_input.update(
                                                cx,
                                                |input, cx| {
                                                    input.set_text(sc_for_edit.clone(), cx);
                                                    input.focus(window, cx);
                                                },
                                            );
                                            cx.notify();
                                        },
                                    )),
                                )
                                .child(
                                    mono_ghost_button(
                                        SharedString::from(format!("pm-del-{p_idx}-{e_idx}")),
                                        "Delete",
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, _| {
                                            this.dispatch(CoreCommand::RemovePackEntry {
                                                target_id: scope_for_del.clone(),
                                                state_key: key_for_del.clone(),
                                                shortcode: sc_for_del.clone(),
                                            });
                                        },
                                    )),
                                ),
                        )
                    })
                    .into_any_element()
            };
            entry_rows.push(row);
        }

        let pack_key_tag = if pack.state_key.is_empty() {
            "default".to_owned()
        } else {
            format!("id: {}", pack.state_key)
        };
        let scope_del_pack = pack_scope_id.clone();
        let key_del_pack = pack_state_key.clone();

        pack_blocks.push(
            div()
                .pb(px(spacing::SPACE_3))
                .flex()
                .flex_col()
                .child(
                    div()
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
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child(SharedString::from(format!(
                                    "{} · {}  ({pack_key_tag} · {} items)",
                                    pack.scope.short_origin_tag(),
                                    pack.display_name,
                                    pack.entries.len()
                                ))),
                        )
                        .when(is_editable_target, |hdr| {
                            hdr.child(
                                mono_ghost_button(
                                    SharedString::from(format!("pm-del-pack-{p_idx}")),
                                    "Delete Pack",
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, _| {
                                        this.dispatch(CoreCommand::DeleteImagePack {
                                            target_id: scope_del_pack.clone(),
                                            state_key: key_del_pack.clone(),
                                        });
                                    },
                                )),
                            )
                        }),
                )
                .children(entry_rows)
                .into_any_element(),
        );
    }

    let target_id_for_create = target_id.clone();
    let target_id_for_upload = target_id.clone();
    let selected_key_for_upload = selected_state_key.clone();

    div()
        .id("pack-manager-backdrop")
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
                .id("pack-manager-panel")
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .w(px(700.0))
                .max_h_full()
                .overflow_y_scroll()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .flex_col()
                // Header
                .child(mono_modal_header(
                    "Custom Emoji & Sticker Packs",
                    "pm-close-btn",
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
                        .when_some(validation_error, |body, err| {
                            body.child(
                                div()
                                    .pl(px(spacing::SPACE_3))
                                    .pr(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_2))
                                    .bg(mono_rgb(palette::BG_BASE))
                                    .border_l_2()
                                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .text_color(mono_rgb(palette::PURE_WHITE))
                                            .child(SharedString::from(format!("Error: {err}"))),
                                    )
                                    .child(
                                        mono_ghost_button("pm-dismiss-err", "Dismiss").on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.pack_manager_form.validation_error = None;
                                                this.dispatch(CoreCommand::DismissError);
                                                cx.notify();
                                            }),
                                        ),
                                    ),
                            )
                        })
                        // Section 1: Target Scope & Create Pack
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
                                        .child(mono_section_overline(SharedString::from(format!(
                                            "Target Scope · {target_label}"
                                        ))))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(spacing::SPACE_1))
                                                .child(
                                                    mono_toggle_button(
                                                        "pm-scope-room",
                                                        "This Room",
                                                        !target_is_space,
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.pack_manager_form.target_is_space =
                                                            false;
                                                        this.pack_manager_form
                                                            .selected_state_key
                                                            .clear();
                                                        this.pack_manager_form.editing_shortcode =
                                                            None;
                                                        cx.notify();
                                                    })),
                                                )
                                                .when(parent_space.is_some(), |row| {
                                                    row.child(
                                                        mono_toggle_button(
                                                            "pm-scope-space",
                                                            "Current Space",
                                                            target_is_space,
                                                        )
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.pack_manager_form
                                                                .target_is_space = true;
                                                            this.pack_manager_form
                                                                .selected_state_key
                                                                .clear();
                                                            this.pack_manager_form
                                                                .editing_shortcode = None;
                                                            cx.notify();
                                                        })),
                                                    )
                                                }),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .flex_wrap()
                                        .gap(px(spacing::SPACE_1))
                                        .children(key_buttons),
                                )
                                .child(
                                    div()
                                        .pt(px(spacing::SPACE_2))
                                        .flex()
                                        .items_center()
                                        .gap(px(spacing::SPACE_2))
                                        .child(div().w(px(180.0)).child(new_key_input))
                                        .child(div().flex_1().min_w_0().child(new_name_input))
                                        .child(
                                            mono_cta_button("pm-create-pack-btn", "New Pack", true)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    let key = this
                                                        .pack_manager_form
                                                        .new_pack_key_input
                                                        .read(cx)
                                                        .text()
                                                        .trim()
                                                        .to_owned();
                                                    let name = this
                                                        .pack_manager_form
                                                        .new_pack_name_input
                                                        .read(cx)
                                                        .text()
                                                        .trim()
                                                        .to_owned();
                                                    this.pack_manager_form.selected_state_key =
                                                        key.clone();
                                                    this.dispatch(CoreCommand::CreateImagePack {
                                                        target_id: target_id_for_create.clone(),
                                                        state_key: key,
                                                        display_name: if name.is_empty() {
                                                            None
                                                        } else {
                                                            Some(name)
                                                        },
                                                        usage: ImagePackUsage::BOTH,
                                                    });
                                                    this.pack_manager_form
                                                        .new_pack_key_input
                                                        .update(cx, |i, cx| i.clear(cx));
                                                    this.pack_manager_form
                                                        .new_pack_name_input
                                                        .update(cx, |i, cx| i.clear(cx));
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                        .child(mono_hairline_h())
                        // Section 2: Upload New Custom Emoji / Sticker
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_2))
                                .child(mono_section_overline("Upload Custom Emoji or Sticker"))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(spacing::SPACE_2))
                                        .child(
                                            mono_ghost_button(
                                                "pm-select-image-btn",
                                                "Select Image (PNG/WEBP/GIF/JPG)",
                                            )
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.pick_pack_image_file(cx);
                                                }),
                                            ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(spacing::SPACE_2))
                                                .min_w_0()
                                                .when_some(
                                                    staged_file
                                                        .as_ref()
                                                        .and_then(|f| f.preview.clone()),
                                                    |row, preview_img| {
                                                        row.child(
                                                            div()
                                                                .w(px(36.0))
                                                                .h(px(36.0))
                                                                .flex_shrink_0()
                                                                .bg(mono_rgb(palette::BG_BASE))
                                                                .border_1()
                                                                .border_color(mono_rgb(
                                                                    palette::BORDER_STRONG,
                                                                ))
                                                                .flex()
                                                                .items_center()
                                                                .justify_center()
                                                                .child(
                                                                    img(ImageSource::Render(
                                                                        preview_img,
                                                                    ))
                                                                    .id("pm-staged-preview-img")
                                                                    .w(px(34.0))
                                                                    .h(px(34.0))
                                                                    .object_fit(ObjectFit::Contain),
                                                                ),
                                                        )
                                                    },
                                                )
                                                .child(
                                                    div()
                                                        .font_family(typography::FONT_TABULAR_MONO)
                                                        .text_size(px(typography::TEXT_XS))
                                                        .text_color(mono_rgb(
                                                            palette::TEXT_SECONDARY,
                                                        ))
                                                        .overflow_hidden()
                                                        .child(SharedString::from(
                                                            match &staged_file {
                                                                Some(f) => format!(
                                                                    "{} ({}x{}, {})",
                                                                    f.filename,
                                                                    f.width,
                                                                    f.height,
                                                                    format_byte_size(
                                                                        f.bytes.len() as u64
                                                                    )
                                                                ),
                                                                None => "No file staged".to_owned(),
                                                            },
                                                        )),
                                                ),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(spacing::SPACE_2))
                                        .child(div().flex_1().min_w_0().child(upload_sc_input))
                                        .child(
                                            mono_toggle_button(
                                                "pm-up-emote-toggle",
                                                "Emote",
                                                upload_use_emoticon,
                                            )
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.pack_manager_form.upload_use_emoticon =
                                                        !this.pack_manager_form.upload_use_emoticon;
                                                    cx.notify();
                                                }),
                                            ),
                                        )
                                        .child(
                                            mono_toggle_button(
                                                "pm-up-sticker-toggle",
                                                "Sticker",
                                                upload_use_sticker,
                                            )
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.pack_manager_form.upload_use_sticker =
                                                        !this.pack_manager_form.upload_use_sticker;
                                                    cx.notify();
                                                }),
                                            ),
                                        )
                                        .child(
                                            mono_cta_button(
                                                "pm-upload-submit-btn",
                                                "Upload & Add",
                                                true,
                                            )
                                            .on_click(
                                                cx.listener(move |this, _, _, cx| {
                                                    this.submit_pack_entry_upload(
                                                        target_id_for_upload.clone(),
                                                        selected_key_for_upload.clone(),
                                                        cx,
                                                    );
                                                }),
                                            ),
                                        ),
                                )
                                .when_some(sc_check, |col, res| {
                                    let (tag, color) = match res {
                                        Ok(()) => (
                                            format!("Valid shortcode · :{upload_sc_text}:"),
                                            palette::TEXT_SECONDARY,
                                        ),
                                        Err(e) => (format!("Invalid: {e}"), palette::PURE_WHITE),
                                    };
                                    col.child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_2XS))
                                            .text_color(mono_rgb(color))
                                            .child(SharedString::from(tag)),
                                    )
                                }),
                        )
                        .child(mono_hairline_h())
                        // Section 3: Inherited & Local Packs List
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_2))
                                .child(mono_section_overline("Resolved Packs (Precedence Order)"))
                                .when(pack_blocks.is_empty(), |col| {
                                    col.child(
                                        div()
                                            .py(px(spacing::SPACE_3))
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .text_color(mono_rgb(palette::TEXT_MUTED))
                                            .child(
                                                "No image packs configured for this room or space.",
                                            ),
                                    )
                                })
                                .children(pack_blocks),
                        ),
                ),
        )
        .into_any_element()
}
