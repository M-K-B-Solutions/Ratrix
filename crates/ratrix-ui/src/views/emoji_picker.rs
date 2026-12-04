//! Sharp 0px pure-monochrome Emoji & Sticker Picker popover (`SPEC.md` §4.5 & §5.3).

use gpui::{div, prelude::*, px, AnyElement, Context, Entity, MouseButton, SharedString};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    components::text_input::MonoTextInput,
    layouts::shared::render_mxc_image_box,
    shell::RatrixShell,
    style::{
        mono_ghost_button, mono_rgb, mono_section_overline, mono_toggle_button, tactile_hard_shadow,
    },
};

const COMPOSER_POPOVER_WIDTH: f32 = 360.0;

/// Single curated Standard Unicode Emoji entry with searchable keywords.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StandardEmojiEntry {
    pub emoji: &'static str,
    pub keywords: &'static str,
}

/// Curated Standard Unicode Emoji category displayed inside the `Emojis` tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StandardEmojiCategory {
    pub label: &'static str,
    pub emojis: &'static [StandardEmojiEntry],
}

const SMILEYS_EMOJIS: &[StandardEmojiEntry] = &[
    StandardEmojiEntry {
        emoji: "😀",
        keywords: "grin smile happy",
    },
    StandardEmojiEntry {
        emoji: "😂",
        keywords: "joy laugh lol tears",
    },
    StandardEmojiEntry {
        emoji: "🥹",
        keywords: "touched tears happy",
    },
    StandardEmojiEntry {
        emoji: "😊",
        keywords: "blush smile warm",
    },
    StandardEmojiEntry {
        emoji: "😍",
        keywords: "love heart eyes",
    },
    StandardEmojiEntry {
        emoji: "😎",
        keywords: "cool sunglasses",
    },
    StandardEmojiEntry {
        emoji: "🤔",
        keywords: "think thinking hmm",
    },
    StandardEmojiEntry {
        emoji: "😅",
        keywords: "sweat grin relief",
    },
    StandardEmojiEntry {
        emoji: "😭",
        keywords: "cry sob sad",
    },
    StandardEmojiEntry {
        emoji: "😡",
        keywords: "angry mad rage",
    },
    StandardEmojiEntry {
        emoji: "🤯",
        keywords: "mind blown shock",
    },
    StandardEmojiEntry {
        emoji: "🥳",
        keywords: "party celebrate",
    },
    StandardEmojiEntry {
        emoji: "😴",
        keywords: "sleep tired zzz",
    },
    StandardEmojiEntry {
        emoji: "🫡",
        keywords: "salute respect",
    },
    StandardEmojiEntry {
        emoji: "🫠",
        keywords: "melt melting",
    },
    StandardEmojiEntry {
        emoji: "🙃",
        keywords: "upside down sarcasm",
    },
];

const GESTURES_EMOJIS: &[StandardEmojiEntry] = &[
    StandardEmojiEntry {
        emoji: "👍",
        keywords: "thumbs up yes ok good",
    },
    StandardEmojiEntry {
        emoji: "👎",
        keywords: "thumbs down no bad",
    },
    StandardEmojiEntry {
        emoji: "👋",
        keywords: "wave hello bye",
    },
    StandardEmojiEntry {
        emoji: "👏",
        keywords: "clap applause bravo",
    },
    StandardEmojiEntry {
        emoji: "🙌",
        keywords: "raised hands hooray",
    },
    StandardEmojiEntry {
        emoji: "🙏",
        keywords: "pray please thanks",
    },
    StandardEmojiEntry {
        emoji: "🤝",
        keywords: "handshake deal agree",
    },
    StandardEmojiEntry {
        emoji: "✌️",
        keywords: "peace victory two",
    },
    StandardEmojiEntry {
        emoji: "🤞",
        keywords: "crossed fingers luck",
    },
    StandardEmojiEntry {
        emoji: "💪",
        keywords: "muscle strong flex",
    },
    StandardEmojiEntry {
        emoji: "👀",
        keywords: "eyes look watch",
    },
    StandardEmojiEntry {
        emoji: "🧠",
        keywords: "brain smart think",
    },
    StandardEmojiEntry {
        emoji: "💀",
        keywords: "skull dead rip",
    },
    StandardEmojiEntry {
        emoji: "👻",
        keywords: "ghost boo",
    },
];

const HEARTS_EMOJIS: &[StandardEmojiEntry] = &[
    StandardEmojiEntry {
        emoji: "❤️",
        keywords: "red heart love",
    },
    StandardEmojiEntry {
        emoji: "🧡",
        keywords: "orange heart",
    },
    StandardEmojiEntry {
        emoji: "💛",
        keywords: "yellow heart",
    },
    StandardEmojiEntry {
        emoji: "💚",
        keywords: "green heart",
    },
    StandardEmojiEntry {
        emoji: "💙",
        keywords: "blue heart",
    },
    StandardEmojiEntry {
        emoji: "💜",
        keywords: "purple heart",
    },
    StandardEmojiEntry {
        emoji: "🖤",
        keywords: "black heart",
    },
    StandardEmojiEntry {
        emoji: "🤍",
        keywords: "white heart",
    },
    StandardEmojiEntry {
        emoji: "💔",
        keywords: "broken heart",
    },
    StandardEmojiEntry {
        emoji: "💯",
        keywords: "100 hundred perfect",
    },
    StandardEmojiEntry {
        emoji: "💢",
        keywords: "anger symbol",
    },
    StandardEmojiEntry {
        emoji: "💥",
        keywords: "boom collision",
    },
    StandardEmojiEntry {
        emoji: "✨",
        keywords: "sparkles magic shiny",
    },
    StandardEmojiEntry {
        emoji: "💫",
        keywords: "dizzy star",
    },
];

const SYMBOLS_EMOJIS: &[StandardEmojiEntry] = &[
    StandardEmojiEntry {
        emoji: "✅",
        keywords: "check done pass yes",
    },
    StandardEmojiEntry {
        emoji: "❌",
        keywords: "cross x no fail",
    },
    StandardEmojiEntry {
        emoji: "⚠️",
        keywords: "warning alert caution",
    },
    StandardEmojiEntry {
        emoji: "❓",
        keywords: "question what",
    },
    StandardEmojiEntry {
        emoji: "❗",
        keywords: "exclamation bang",
    },
    StandardEmojiEntry {
        emoji: "🔥",
        keywords: "fire flame lit hot",
    },
    StandardEmojiEntry {
        emoji: "⚡",
        keywords: "lightning zap fast",
    },
    StandardEmojiEntry {
        emoji: "⭐",
        keywords: "star favorite",
    },
    StandardEmojiEntry {
        emoji: "🎉",
        keywords: "party tada celebrate",
    },
    StandardEmojiEntry {
        emoji: "🚀",
        keywords: "rocket launch ship",
    },
    StandardEmojiEntry {
        emoji: "🔔",
        keywords: "bell notify ping",
    },
    StandardEmojiEntry {
        emoji: "🔒",
        keywords: "lock encrypted secure",
    },
    StandardEmojiEntry {
        emoji: "🔓",
        keywords: "unlock open",
    },
    StandardEmojiEntry {
        emoji: "🏷️",
        keywords: "tag label",
    },
];

const OBJECTS_EMOJIS: &[StandardEmojiEntry] = &[
    StandardEmojiEntry {
        emoji: "💻",
        keywords: "laptop computer dev",
    },
    StandardEmojiEntry {
        emoji: "⌨️",
        keywords: "keyboard type",
    },
    StandardEmojiEntry {
        emoji: "🎧",
        keywords: "headphones audio music",
    },
    StandardEmojiEntry {
        emoji: "🎙️",
        keywords: "microphone voice studio",
    },
    StandardEmojiEntry {
        emoji: "📷",
        keywords: "camera photo",
    },
    StandardEmojiEntry {
        emoji: "🖥️",
        keywords: "desktop monitor screen",
    },
    StandardEmojiEntry {
        emoji: "🐛",
        keywords: "bug issue insect",
    },
    StandardEmojiEntry {
        emoji: "🔧",
        keywords: "wrench tool fix",
    },
    StandardEmojiEntry {
        emoji: "⚙️",
        keywords: "gear settings config",
    },
    StandardEmojiEntry {
        emoji: "📦",
        keywords: "package box crate",
    },
    StandardEmojiEntry {
        emoji: "📝",
        keywords: "memo note edit",
    },
    StandardEmojiEntry {
        emoji: "📌",
        keywords: "pushpin pin",
    },
    StandardEmojiEntry {
        emoji: "☕",
        keywords: "coffee tea break",
    },
    StandardEmojiEntry {
        emoji: "🍕",
        keywords: "pizza food",
    },
];

/// Complete curated Standard Unicode Emoji catalog grouped by category.
pub const STANDARD_EMOJI_CATEGORIES: &[StandardEmojiCategory] = &[
    StandardEmojiCategory {
        label: "Smileys",
        emojis: SMILEYS_EMOJIS,
    },
    StandardEmojiCategory {
        label: "Gestures",
        emojis: GESTURES_EMOJIS,
    },
    StandardEmojiCategory {
        label: "Hearts",
        emojis: HEARTS_EMOJIS,
    },
    StandardEmojiCategory {
        label: "Symbols",
        emojis: SYMBOLS_EMOJIS,
    },
    StandardEmojiCategory {
        label: "Objects",
        emojis: OBJECTS_EMOJIS,
    },
];

/// Filters curated standard Unicode emojis by emoji literal, keyword, or category label.
pub fn filter_standard_emojis(
    query: &str,
) -> Vec<(&'static str, Vec<&'static StandardEmojiEntry>)> {
    let q = query.trim().to_ascii_lowercase();
    STANDARD_EMOJI_CATEGORIES
        .iter()
        .filter_map(|cat| {
            let cat_matches = !q.is_empty() && cat.label.to_ascii_lowercase().contains(&q);
            let entries: Vec<&'static StandardEmojiEntry> = cat
                .emojis
                .iter()
                .filter(|item| {
                    q.is_empty()
                        || cat_matches
                        || item.emoji.contains(&q)
                        || item.keywords.to_ascii_lowercase().contains(&q)
                })
                .collect();
            if entries.is_empty() {
                None
            } else {
                Some((cat.label, entries))
            }
        })
        .collect()
}

/// Composer target that opened the Emoji/Sticker Picker popover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerTarget {
    Main,
    Thread,
}

/// Active tab inside the Emoji/Sticker Picker popover.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum PickerTab {
    #[default]
    Emojis,
    Stickers,
}

/// Interactive state for the monochrome Emoji/Sticker Picker popover.
pub struct EmojiPickerState {
    pub open_target: Option<PickerTarget>,
    pub tab: PickerTab,
    pub filter_input: Entity<MonoTextInput>,
}

impl EmojiPickerState {
    pub fn new(cx: &mut Context<RatrixShell>) -> Self {
        let filter_input =
            cx.new(|cx| MonoTextInput::new("Filter emojis or :shortcode:...", false, true, cx));
        Self {
            open_target: None,
            tab: PickerTab::Emojis,
            filter_input,
        }
    }
}

/// Renders the sharp `0px` monochrome Emoji/Sticker Picker popover anchored above the composer.
pub fn render_emoji_picker_popover(
    shell: &mut RatrixShell,
    target: PickerTarget,
    compact_width: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let tab = shell.emoji_picker.tab;
    let query = shell
        .emoji_picker
        .filter_input
        .read(cx)
        .text()
        .trim()
        .to_ascii_lowercase();
    let filter_entity = shell.emoji_picker.filter_input.clone();
    let resolved = shell.state().resolved_packs_for_active_room();
    let scope_id = match target {
        PickerTarget::Main => "main",
        PickerTarget::Thread => "thread",
    };

    let mut standard_sections: Vec<AnyElement> = Vec::new();
    if tab == PickerTab::Emojis {
        for (c_idx, (cat_label, entries)) in filter_standard_emojis(&query).into_iter().enumerate()
        {
            let tiles: Vec<AnyElement> = entries
                .into_iter()
                .enumerate()
                .map(|(u_idx, item)| {
                    let emoji_str = item.emoji;
                    div()
                        .id(SharedString::from(format!(
                            "std-em-{scope_id}-{c_idx}-{u_idx}"
                        )))
                        .cursor_pointer()
                        .w(px(32.0))
                        .h(px(32.0))
                        .bg(mono_rgb(palette::BG_ELEVATED))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .hover(|s| {
                            s.bg(mono_rgb(palette::BG_HOVER))
                                .border_color(mono_rgb(palette::BORDER_STRONG))
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(17.0))
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.insert_unicode_emoji_into_composer(target, emoji_str, window, cx);
                        }))
                        .child(emoji_str)
                        .into_any_element()
                })
                .collect();

            standard_sections.push(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_1))
                    .child(mono_section_overline(cat_label))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(spacing::SPACE_1))
                            .children(tiles),
                    )
                    .into_any_element(),
            );
        }
    }

    let mut pack_sections: Vec<AnyElement> = Vec::new();
    for (p_idx, pack) in resolved.packs.iter().enumerate() {
        let matching_entries: Vec<_> = pack
            .entries
            .iter()
            .filter(|e| match tab {
                PickerTab::Emojis => e.entry.usage.emoticon && !e.overridden_for_emoticon,
                PickerTab::Stickers => e.entry.usage.sticker && !e.overridden_for_sticker,
            })
            .filter(|e| {
                if query.is_empty() {
                    true
                } else {
                    e.entry.shortcode.to_ascii_lowercase().contains(&query)
                        || e.pack_name.to_ascii_lowercase().contains(&query)
                        || e.entry
                            .body
                            .as_deref()
                            .is_some_and(|b| b.to_ascii_lowercase().contains(&query))
                }
            })
            .cloned()
            .collect();

        if matching_entries.is_empty() {
            continue;
        }

        let mut tiles: Vec<AnyElement> = Vec::with_capacity(matching_entries.len());
        for (e_idx, item) in matching_entries.into_iter().enumerate() {
            let sc = item.entry.shortcode.clone();
            let mxc = item.entry.mxc_uri.clone();
            match tab {
                PickerTab::Emojis => {
                    let img_el = render_mxc_image_box(
                        shell,
                        SharedString::from(format!("pk-em-{p_idx}-{e_idx}")),
                        &mxc,
                        &sc,
                        24.0,
                        24.0,
                        false,
                    );
                    let sc_click = sc.clone();
                    tiles.push(
                        div()
                            .id(SharedString::from(format!("pk-em-btn-{p_idx}-{e_idx}")))
                            .cursor_pointer()
                            .w(px(34.0))
                            .h(px(34.0))
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .border_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .hover(|s| {
                                s.bg(mono_rgb(palette::BG_HOVER))
                                    .border_color(mono_rgb(palette::BORDER_STRONG))
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.insert_emoji_into_composer(target, &sc_click, window, cx);
                            }))
                            .child(img_el)
                            .into_any_element(),
                    );
                }
                PickerTab::Stickers => {
                    let img_el = render_mxc_image_box(
                        shell,
                        SharedString::from(format!("pk-st-{p_idx}-{e_idx}")),
                        &mxc,
                        &sc,
                        56.0,
                        56.0,
                        false,
                    );
                    let body = item.entry.body.clone().unwrap_or_else(|| sc.clone());
                    let mime = item
                        .entry
                        .mime_type
                        .clone()
                        .unwrap_or_else(|| "image/png".to_owned());
                    let w = item.entry.width;
                    let h = item.entry.height;
                    let sc_click = sc.clone();
                    let mxc_click = mxc.clone();

                    tiles.push(
                        div()
                            .id(SharedString::from(format!("pk-st-btn-{p_idx}-{e_idx}")))
                            .cursor_pointer()
                            .w(px(88.0))
                            .p(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(spacing::SPACE_MICRO))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.send_sticker_from_picker(
                                    target,
                                    sc_click.clone(),
                                    body.clone(),
                                    mxc_click.clone(),
                                    mime.clone(),
                                    w,
                                    h,
                                    window,
                                    cx,
                                );
                            }))
                            .child(img_el)
                            .child(
                                div()
                                    .w_full()
                                    .overflow_hidden()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                    .child(SharedString::from(format!(":{sc}:"))),
                            )
                            .into_any_element(),
                    );
                }
            }
        }

        pack_sections.push(
            div()
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_1))
                .child(mono_section_overline(SharedString::from(format!(
                    "{} · {}",
                    pack.scope.short_origin_tag(),
                    pack.display_name
                ))))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(spacing::SPACE_1))
                        .children(tiles),
                )
                .into_any_element(),
        );
    }

    let has_any_custom_emoticons = !resolved.emoticons.is_empty();
    let is_empty = match tab {
        PickerTab::Emojis => standard_sections.is_empty() && pack_sections.is_empty(),
        PickerTab::Stickers => pack_sections.is_empty(),
    };
    let packs_btn_label = if compact_width {
        "Packs"
    } else {
        "Manage Packs"
    };

    let scroll_base = div()
        .id(SharedString::from(format!("picker-scroll-{scope_id}")))
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .p(px(spacing::SPACE_2))
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_3));

    let scroll_populated = match tab {
        PickerTab::Emojis => scroll_base
            .children(standard_sections)
            .when(!pack_sections.is_empty(), |col| {
                col.child(
                    div()
                        .pt(px(spacing::SPACE_2))
                        .border_t_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_2))
                        .child(mono_section_overline("Custom Packs"))
                        .children(pack_sections),
                )
            })
            .when(!has_any_custom_emoticons && query.is_empty(), |col| {
                col.child(
                    div()
                        .pt(px(spacing::SPACE_2))
                        .border_t_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child("Custom Packs · None in this room"),
                        )
                        .child(
                            mono_ghost_button(
                                SharedString::from(format!("picker-inline-manage-{scope_id}")),
                                "Manage Packs",
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.emoji_picker.open_target = None;
                                    this.open_pack_manager(window, cx);
                                },
                            )),
                        ),
                )
            }),
        PickerTab::Stickers => scroll_base.children(pack_sections),
    };

    let scroll_body = scroll_populated.when(is_empty, |col| {
        col.child(
            div()
                .py(px(spacing::SPACE_3))
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_XS))
                .text_color(mono_rgb(palette::TEXT_MUTED))
                .child(if !query.is_empty() {
                    "No matching emojis or shortcodes"
                } else {
                    "No stickers in this room or space — open Manage Packs to add one."
                }),
        )
    });

    let panel = div()
        .id(SharedString::from(format!("emoji-picker-{scope_id}")))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .when(!compact_width, |el| el.w(px(COMPOSER_POPOVER_WIDTH)))
        .when(compact_width, |el| el.w_full())
        .h(px(360.0))
        .max_h(px(360.0))
        .bg(mono_rgb(palette::BG_ELEVATED))
        .border_2()
        .border_color(mono_rgb(palette::BORDER_BRIGHT))
        .shadow(tactile_hard_shadow(palette::BORDER_STRONG))
        .flex()
        .flex_col()
        // Header Bar
        .child(
            div()
                .flex_shrink_0()
                .px(px(spacing::SPACE_2))
                .py(px(spacing::SPACE_1))
                .bg(mono_rgb(palette::BG_BASE))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_1))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .child(
                            mono_toggle_button(
                                SharedString::from(format!("picker-tab-em-{scope_id}")),
                                "Emojis",
                                tab == PickerTab::Emojis,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.emoji_picker.tab = PickerTab::Emojis;
                                cx.notify();
                            })),
                        )
                        .child(
                            mono_toggle_button(
                                SharedString::from(format!("picker-tab-st-{scope_id}")),
                                "Stickers",
                                tab == PickerTab::Stickers,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.emoji_picker.tab = PickerTab::Stickers;
                                cx.notify();
                            })),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .child(
                            mono_ghost_button(
                                SharedString::from(format!("picker-open-packs-{scope_id}")),
                                packs_btn_label,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.emoji_picker.open_target = None;
                                    this.open_pack_manager(window, cx);
                                },
                            )),
                        )
                        .child(
                            mono_ghost_button(
                                SharedString::from(format!("picker-close-{scope_id}")),
                                "Esc",
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.close_emoji_picker(window, cx);
                                },
                            )),
                        ),
                ),
        )
        // Filter Input
        .child(
            div()
                .flex_shrink_0()
                .p(px(spacing::SPACE_2))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .child(filter_entity),
        )
        // Scrollable Grid
        .child(scroll_body);

    panel.into_any_element()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn standard_unicode_catalog_has_expected_categories_and_unique_emojis() {
        assert_eq!(STANDARD_EMOJI_CATEGORIES.len(), 5);
        let labels: Vec<&str> = STANDARD_EMOJI_CATEGORIES.iter().map(|c| c.label).collect();
        assert_eq!(
            labels,
            vec!["Smileys", "Gestures", "Hearts", "Symbols", "Objects"]
        );

        let mut seen = HashSet::new();
        for cat in STANDARD_EMOJI_CATEGORIES {
            assert!(!cat.emojis.is_empty());
            for entry in cat.emojis {
                assert!(!entry.emoji.is_empty());
                assert!(!entry.keywords.is_empty());
                assert!(
                    seen.insert(entry.emoji),
                    "Duplicate standard emoji in catalog: {}",
                    entry.emoji
                );
            }
        }
    }

    #[test]
    fn standard_emoji_filter_matches_keywords_categories_and_literals() {
        let all = filter_standard_emojis("");
        assert_eq!(all.len(), 5);

        let fire = filter_standard_emojis("fire");
        assert!(fire
            .iter()
            .any(|(_, items)| items.iter().any(|e| e.emoji == "🔥")));

        let thumbs = filter_standard_emojis("👍");
        assert_eq!(thumbs.len(), 1);
        assert_eq!(thumbs[0].1[0].emoji, "👍");

        let hearts = filter_standard_emojis("hearts");
        assert_eq!(hearts.len(), 1);
        assert_eq!(hearts[0].0, "Hearts");

        assert!(filter_standard_emojis("zzzz_nonexistent_emoji").is_empty());
    }
}
