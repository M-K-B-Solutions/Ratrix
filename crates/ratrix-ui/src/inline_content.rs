//! Pure inline `:shortcode:` message tokenizer for mixed text + custom emoji rendering.

use std::collections::BTreeMap;

use gpui::{div, prelude::*, px, AnyElement, ClipboardItem, Context, FontWeight, SharedString};
use ratrix_core::{
    is_safe_https_url, message_mentions_user, mxid_localpart, parse_message_markdown,
    validate_matrix_user_id, validate_shortcode, InlineSpan, MarkdownBlock, ResolvedPackEntry,
    RoomMembersSnapshot,
};
use ratrix_theme::{palette, semantic, spacing, typography};

use crate::{
    layouts::shared::render_mxc_image_box,
    shell::RatrixShell,
    style::{mono_ghost_button, mono_rgb, semantic_rgb},
};

/// Single visual token within a line of a timeline message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineSegment {
    Text(String),
    Emoji { shortcode: String, mxc_uri: String },
}

/// Tokenized multi-line representation of a text message body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenizedMessage {
    pub lines: Vec<Vec<InlineSegment>>,
    pub has_custom_emojis: bool,
    pub is_jumbo_emoji_only: bool,
}

/// Tokenizes `body` into per-line segments, resolving `:shortcode:` tokens against:
/// 1. Explicit per-event `data-mx-emoticon` `inline_emotes` (from remote senders), then
/// 2. The room's inherited MSC2545 `room_emoticons`.
///
/// Preserves `::` sequences (`std::sync::Arc`), timestamps (`12:30:00`), and unknown
/// `:shortcodes:` as plain text. When `has_custom_emojis` is false, callers can take the
/// single-node text fast path.
pub fn tokenize_message_lines(
    body: &str,
    inline_emotes: &BTreeMap<String, String>,
    room_emoticons: &BTreeMap<String, ResolvedPackEntry>,
) -> TokenizedMessage {
    if !body.contains(':') || (inline_emotes.is_empty() && room_emoticons.is_empty()) {
        return TokenizedMessage {
            lines: Vec::new(),
            has_custom_emojis: false,
            is_jumbo_emoji_only: false,
        };
    }

    let mut has_custom_emojis = false;
    let mut emoji_count = 0usize;
    let mut has_non_ws_text = false;
    let mut lines = Vec::new();

    for raw_line in body.split('\n') {
        let mut raw_segments: Vec<InlineSegment> = Vec::new();
        let bytes = raw_line.as_bytes();
        let mut text_start = 0usize;
        let mut cursor = 0usize;

        while cursor < bytes.len() {
            if bytes[cursor] == b':' {
                if cursor + 1 < bytes.len() && bytes[cursor + 1] == b':' {
                    cursor += 2;
                    continue;
                }
                if let Some(rel_close) = bytes[cursor + 1..].iter().position(|&b| b == b':') {
                    let close_idx = cursor + 1 + rel_close;
                    let candidate = &raw_line[cursor + 1..close_idx];
                    if validate_shortcode(candidate).is_ok() {
                        let resolved_uri = inline_emotes.get(candidate).cloned().or_else(|| {
                            room_emoticons
                                .get(candidate)
                                .map(|r| r.entry.mxc_uri.clone())
                        });

                        if let Some(mxc_uri) = resolved_uri {
                            if cursor > text_start {
                                let slice = &raw_line[text_start..cursor];
                                if slice.chars().any(|c| !c.is_whitespace()) {
                                    has_non_ws_text = true;
                                }
                                raw_segments.push(InlineSegment::Text(slice.to_owned()));
                            }
                            has_custom_emojis = true;
                            emoji_count += 1;
                            raw_segments.push(InlineSegment::Emoji {
                                shortcode: candidate.to_owned(),
                                mxc_uri,
                            });
                            cursor = close_idx + 1;
                            text_start = cursor;
                            continue;
                        }
                    }
                }
            }
            let ch_len = raw_line[cursor..].chars().next().map_or(1, char::len_utf8);
            cursor += ch_len;
        }

        if text_start < raw_line.len() {
            let slice = &raw_line[text_start..];
            if slice.chars().any(|c| !c.is_whitespace()) {
                has_non_ws_text = true;
            }
            raw_segments.push(InlineSegment::Text(slice.to_owned()));
        }

        // Split text segments into word-preserving tokens so flex-wrap wraps lines smoothly.
        let mut wrapped_line = Vec::new();
        for seg in raw_segments {
            match seg {
                InlineSegment::Emoji { .. } => wrapped_line.push(seg),
                InlineSegment::Text(t) => push_wrap_tokens(&t, &mut wrapped_line),
            }
        }
        lines.push(wrapped_line);
    }

    if !has_custom_emojis {
        return TokenizedMessage {
            lines: Vec::new(),
            has_custom_emojis: false,
            is_jumbo_emoji_only: false,
        };
    }

    let is_jumbo_emoji_only = !has_non_ws_text && (1..=6).contains(&emoji_count);
    TokenizedMessage {
        lines,
        has_custom_emojis: true,
        is_jumbo_emoji_only,
    }
}

fn push_wrap_tokens(text: &str, out: &mut Vec<InlineSegment>) {
    let mut start = 0usize;
    let mut chars = text.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        let is_ws = ch.is_whitespace();
        let next_differs = chars
            .peek()
            .is_none_or(|(_, next_ch)| next_ch.is_whitespace() != is_ws);
        if next_differs {
            let end = idx + ch.len_utf8();
            out.push(InlineSegment::Text(text[start..end].to_owned()));
            start = end;
        }
    }
}

/// Part of a plain-text span after splitting out `@user:server`, `@localpart`, or `@room` mentions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MentionTextPart {
    Plain(String),
    Mention {
        text: String,
        display_label: String,
        resolved_user_id: Option<String>,
        is_self: bool,
        is_room: bool,
    },
}

#[inline]
fn is_mention_boundary_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

#[inline]
fn is_trailing_mention_punct(c: char) -> bool {
    matches!(c, '.' | ',' | '!' | '?' | ')' | ']' | ';' | ':')
}

fn is_valid_mention_token(candidate: &str) -> bool {
    if validate_matrix_user_id(candidate).is_ok() {
        return true;
    }
    let Some(rest) = candidate.strip_prefix('@') else {
        return false;
    };
    if rest.is_empty() || rest.contains(':') {
        return false;
    }
    let mut has_alnum = false;
    for ch in rest.chars() {
        if ch.is_ascii_alphanumeric() {
            has_alnum = true;
        } else if !matches!(ch, '_' | '-' | '.') {
            return false;
        }
    }
    has_alnum
}

fn resolve_mention_target(
    candidate: &str,
    own_user_id: Option<&str>,
    own_display_name: Option<&str>,
    room_members: Option<&RoomMembersSnapshot>,
    sender_can_notify_room: bool,
) -> (String, Option<String>, bool, bool) {
    if candidate.eq_ignore_ascii_case("@room") {
        return ("@room".to_owned(), None, sender_can_notify_room, true);
    }

    if let Ok(valid_uid) = validate_matrix_user_id(candidate) {
        let display_label = room_members
            .and_then(|snap| {
                snap.members
                    .iter()
                    .find(|m| m.user_id.eq_ignore_ascii_case(&valid_uid))
            })
            .map(|m| m.display_name.trim())
            .filter(|dn| !dn.is_empty())
            .map(|dn| format!("@{dn}"))
            .unwrap_or_else(|| valid_uid.clone());
        let is_self =
            own_user_id.is_some_and(|uid| message_mentions_user(candidate, uid, own_display_name));
        return (display_label, Some(valid_uid), is_self, false);
    }

    let bare = candidate.trim_start_matches('@');
    if let Some(member) = room_members.and_then(|snap| {
        snap.members.iter().find(|m| {
            mxid_localpart(&m.user_id).eq_ignore_ascii_case(bare)
                || m.display_name.trim().eq_ignore_ascii_case(bare)
        })
    }) {
        let display_label = if member.display_name.trim().is_empty() {
            candidate.to_owned()
        } else {
            format!("@{}", member.display_name.trim())
        };
        let is_self = own_user_id.is_some_and(|uid| uid.eq_ignore_ascii_case(&member.user_id))
            || own_user_id
                .is_some_and(|uid| message_mentions_user(candidate, uid, own_display_name));
        return (display_label, Some(member.user_id.clone()), is_self, false);
    }

    let is_self =
        own_user_id.is_some_and(|uid| message_mentions_user(candidate, uid, own_display_name));
    let resolved_uid = if is_self {
        own_user_id.map(str::to_owned)
    } else {
        None
    };
    (candidate.to_owned(), resolved_uid, is_self, false)
}

/// Splits `text` into plain runs and `@mention` tokens, rejecting email addresses like `user@example.com`
/// and preserving trailing sentence punctuation (`@alice:hs,`).
pub fn split_text_with_mentions(
    text: &str,
    own_user_id: Option<&str>,
    own_display_name: Option<&str>,
) -> Vec<MentionTextPart> {
    split_text_with_mentions_for_room(text, own_user_id, own_display_name, None, false)
}

/// Splits `text` into plain runs and resolved `@mention` pills using room membership metadata
/// (for clickable user profile links and display-name labels) and `@room` permission context.
pub fn split_text_with_mentions_for_room(
    text: &str,
    own_user_id: Option<&str>,
    own_display_name: Option<&str>,
    room_members: Option<&RoomMembersSnapshot>,
    sender_can_notify_room: bool,
) -> Vec<MentionTextPart> {
    if !text.contains('@') {
        return if text.is_empty() {
            Vec::new()
        } else {
            vec![MentionTextPart::Plain(text.to_owned())]
        };
    }

    let mut out = Vec::new();
    let mut plain_start = 0usize;
    let mut cursor = 0usize;

    while cursor < text.len() {
        let ch = match text[cursor..].chars().next() {
            Some(c) => c,
            None => break,
        };
        if ch == '@' {
            let prev_char = text[..cursor].chars().next_back();
            if !prev_char.is_some_and(is_mention_boundary_word_char) {
                let rest = &text[cursor..];
                let end_offset = rest
                    .char_indices()
                    .find(|&(_, c)| {
                        c.is_whitespace()
                            || c.is_control()
                            || matches!(c, '<' | '>' | '"' | '\'' | '`')
                    })
                    .map(|(i, _)| i)
                    .unwrap_or(rest.len());
                let mut candidate = &rest[..end_offset];
                while let Some(last) = candidate.chars().next_back() {
                    if !is_trailing_mention_punct(last) {
                        break;
                    }
                    if last == ']'
                        && candidate.matches(']').count() <= candidate.matches('[').count()
                    {
                        break;
                    }
                    candidate = &candidate[..candidate.len() - last.len_utf8()];
                }
                if is_valid_mention_token(candidate) {
                    if cursor > plain_start {
                        out.push(MentionTextPart::Plain(text[plain_start..cursor].to_owned()));
                    }
                    let (display_label, resolved_user_id, is_self, is_room) =
                        resolve_mention_target(
                            candidate,
                            own_user_id,
                            own_display_name,
                            room_members,
                            sender_can_notify_room,
                        );
                    out.push(MentionTextPart::Mention {
                        text: candidate.to_owned(),
                        display_label,
                        resolved_user_id,
                        is_self,
                        is_room,
                    });
                    cursor += candidate.len();
                    plain_start = cursor;
                    continue;
                }
            }
        }
        cursor += ch.len_utf8();
    }

    if plain_start < text.len() {
        out.push(MentionTextPart::Plain(text[plain_start..].to_owned()));
    }

    out
}

/// Returns `true` when `text` contains at least one `@mention` token.
#[inline]
pub fn text_contains_mention(text: &str) -> bool {
    text.contains('@')
        && split_text_with_mentions(text, None, None)
            .iter()
            .any(|p| matches!(p, MentionTextPart::Mention { .. }))
}

enum FlatInlineToken {
    Word {
        text: String,
        bold: bool,
        italic: bool,
    },
    Mention {
        display_label: String,
        resolved_user_id: Option<String>,
        is_self: bool,
        is_room: bool,
        italic: bool,
    },
    InlineCode(String),
    Link {
        label: String,
        url: String,
    },
    Emoji {
        shortcode: String,
        mxc_uri: String,
    },
}

fn push_plain_word_chunks(
    part: &str,
    bold: bool,
    italic: bool,
    line_tokens: &mut Vec<FlatInlineToken>,
) {
    // Split into word chunks preserving trailing/leading single spaces so flex-wrap lines flow cleanly.
    let mut start = 0usize;
    for (idx, ch) in part.char_indices() {
        if ch == ' ' {
            let end = idx + 1;
            if end > start {
                line_tokens.push(FlatInlineToken::Word {
                    text: part[start..end].to_owned(),
                    bold,
                    italic,
                });
            }
            start = end;
        }
    }
    if start < part.len() {
        line_tokens.push(FlatInlineToken::Word {
            text: part[start..].to_owned(),
            bold,
            italic,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn push_text_with_newlines(
    s: &str,
    bold: bool,
    italic: bool,
    own_user_id: Option<&str>,
    own_display_name: Option<&str>,
    room_members: Option<&RoomMembersSnapshot>,
    sender_can_notify_room: bool,
    lines: &mut Vec<Vec<FlatInlineToken>>,
) {
    let mut parts = s.split('\n').peekable();
    while let Some(part) = parts.next() {
        if !part.is_empty() {
            let line_tokens = lines.last_mut().unwrap();
            for seg in split_text_with_mentions_for_room(
                part,
                own_user_id,
                own_display_name,
                room_members,
                sender_can_notify_room,
            ) {
                match seg {
                    MentionTextPart::Plain(plain) => {
                        push_plain_word_chunks(&plain, bold, italic, line_tokens);
                    }
                    MentionTextPart::Mention {
                        display_label,
                        resolved_user_id,
                        is_self,
                        is_room,
                        ..
                    } => {
                        line_tokens.push(FlatInlineToken::Mention {
                            display_label,
                            resolved_user_id,
                            is_self,
                            is_room,
                            italic,
                        });
                    }
                }
            }
        }
        if parts.peek().is_some() {
            lines.push(Vec::new());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn flatten_inline_spans(
    spans: &[InlineSpan],
    bold: bool,
    italic: bool,
    own_user_id: Option<&str>,
    own_display_name: Option<&str>,
    room_members: Option<&RoomMembersSnapshot>,
    sender_can_notify_room: bool,
    lines: &mut Vec<Vec<FlatInlineToken>>,
) {
    for span in spans {
        match span {
            InlineSpan::Text(t) => push_text_with_newlines(
                t,
                bold,
                italic,
                own_user_id,
                own_display_name,
                room_members,
                sender_can_notify_room,
                lines,
            ),
            InlineSpan::Bold(inner) => flatten_inline_spans(
                inner,
                true,
                italic,
                own_user_id,
                own_display_name,
                room_members,
                sender_can_notify_room,
                lines,
            ),
            InlineSpan::Italic(inner) => flatten_inline_spans(
                inner,
                bold,
                true,
                own_user_id,
                own_display_name,
                room_members,
                sender_can_notify_room,
                lines,
            ),
            InlineSpan::InlineCode(code) => {
                lines
                    .last_mut()
                    .unwrap()
                    .push(FlatInlineToken::InlineCode(code.clone()));
            }
            InlineSpan::Link { label, url } => {
                lines.last_mut().unwrap().push(FlatInlineToken::Link {
                    label: label.clone(),
                    url: url.clone(),
                });
            }
            InlineSpan::CustomEmoji { shortcode, mxc_uri } => {
                lines.last_mut().unwrap().push(FlatInlineToken::Emoji {
                    shortcode: shortcode.clone(),
                    mxc_uri: mxc_uri.clone(),
                });
            }
        }
    }
}

/// Renders a Matrix message body with safe monochrome Markdown, clickable `https://` links,
/// fenced code blocks (`[COPY]`), inline / jumbo MSC2545 custom emojis, and `@mention` highlights.
#[allow(clippy::too_many_arguments)]
pub fn render_markdown_message(
    shell: &mut RatrixShell,
    event_id: &str,
    scope_prefix: &str,
    body: &str,
    inline_emotes: &BTreeMap<String, String>,
    room_emoticons: &BTreeMap<String, ResolvedPackEntry>,
    own_user_id: Option<&str>,
    own_display_name: Option<&str>,
    room_members: Option<&RoomMembersSnapshot>,
    sender_can_notify_room: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let parsed = parse_message_markdown(body, inline_emotes, room_emoticons);
    let has_mentions = text_contains_mention(body);
    if !parsed.has_rich_formatting && !has_mentions {
        return div()
            .font_family(typography::FONT_UI_SANS)
            .text_size(px(typography::TEXT_BASE))
            .line_height(px(typography::LINE_HEIGHT_BODY))
            .text_color(mono_rgb(palette::TEXT_PRIMARY))
            .child(SharedString::from(body.to_owned()))
            .into_any_element();
    }

    let emoji_px = if parsed.is_jumbo_emoji_only {
        36.0
    } else {
        20.0
    };

    let mut block_els: Vec<AnyElement> = Vec::with_capacity(parsed.blocks.len());
    for (block_idx, block) in parsed.blocks.into_iter().enumerate() {
        match block {
            MarkdownBlock::CodeBlock { language, code } => {
                let header_tag = language
                    .as_deref()
                    .filter(|l| !l.trim().is_empty())
                    .map(|l| l.trim().to_ascii_lowercase())
                    .unwrap_or_else(|| "code".to_owned());
                let code_for_copy = code.clone();
                block_els.push(
                    div()
                        .my(px(spacing::SPACE_MICRO))
                        .bg(mono_rgb(palette::BG_VOID))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_MICRO))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .border_b_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child(SharedString::from(header_tag)),
                                )
                                .child(
                                    mono_ghost_button(
                                        SharedString::from(format!(
                                            "copy-code-{scope_prefix}-{event_id}-{block_idx}"
                                        )),
                                        "[COPY]",
                                    )
                                    .on_click(cx.listener(
                                        move |_, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                code_for_copy.clone(),
                                            ));
                                        },
                                    )),
                                ),
                        )
                        .child(
                            div()
                                .p(px(spacing::SPACE_2))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .line_height(px(typography::LINE_HEIGHT_COMPACT))
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .child(SharedString::from(code)),
                        )
                        .into_any_element(),
                );
            }
            MarkdownBlock::Paragraph(spans) => {
                let mut lines = vec![Vec::new()];
                flatten_inline_spans(
                    &spans,
                    false,
                    false,
                    own_user_id,
                    own_display_name,
                    room_members,
                    sender_can_notify_room,
                    &mut lines,
                );
                for (line_idx, tokens) in lines.into_iter().enumerate() {
                    if tokens.is_empty() {
                        block_els.push(div().h(px(spacing::SPACE_1)).into_any_element());
                        continue;
                    }
                    let mut row_els = Vec::with_capacity(tokens.len());
                    for (tok_idx, tok) in tokens.into_iter().enumerate() {
                        match tok {
                            FlatInlineToken::Word { text, bold, italic } => {
                                row_els.push(
                                    div()
                                        .font_family(typography::FONT_UI_SANS)
                                        .text_size(px(typography::TEXT_BASE))
                                        .line_height(px(typography::LINE_HEIGHT_BODY))
                                        .text_color(mono_rgb(if bold {
                                            palette::PURE_WHITE
                                        } else {
                                            palette::TEXT_PRIMARY
                                        }))
                                        .when(bold, |d| d.font_weight(FontWeight::BOLD))
                                        .when(italic, |d| d.italic())
                                        .child(SharedString::from(text))
                                        .into_any_element(),
                                );
                            }
                            FlatInlineToken::Mention {
                                display_label,
                                resolved_user_id,
                                is_self,
                                is_room,
                                italic,
                            } => {
                                let base_pill = if is_room && is_self {
                                    div()
                                        .px(px(spacing::SPACE_1))
                                        .rounded(px(2.0))
                                        .bg(semantic_rgb(semantic::WARN_BG))
                                        .border_1()
                                        .border_color(semantic_rgb(semantic::WARN_BORDER))
                                        .text_color(semantic_rgb(semantic::WARN_FG))
                                } else if is_self {
                                    div()
                                        .px(px(spacing::SPACE_1))
                                        .rounded(px(2.0))
                                        .bg(mono_rgb(palette::PURE_WHITE))
                                        .border_1()
                                        .border_color(mono_rgb(palette::PURE_WHITE))
                                        .text_color(mono_rgb(palette::INVERT_FG))
                                } else {
                                    div()
                                        .px(px(spacing::SPACE_1))
                                        .rounded(px(2.0))
                                        .bg(mono_rgb(palette::BG_ELEVATED))
                                        .border_1()
                                        .border_color(mono_rgb(palette::BORDER_STRONG))
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                };
                                let styled = base_pill
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_SM))
                                    .font_weight(FontWeight::BOLD)
                                    .when(italic, |d| d.italic())
                                    .child(SharedString::from(display_label.clone()));

                                if let Some(target_uid) = resolved_user_id {
                                    let target_display = display_label
                                        .strip_prefix('@')
                                        .filter(|s| !s.is_empty() && *s != target_uid.as_str())
                                        .map(str::to_owned);
                                    row_els.push(
                                        styled
                                            .id(SharedString::from(format!(
                                                "mnt-{scope_prefix}-{event_id}-{block_idx}-{line_idx}-{tok_idx}"
                                            )))
                                            .cursor_pointer()
                                            .hover(|s| {
                                                s.border_color(mono_rgb(palette::BORDER_BRIGHT))
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.open_user_profile(
                                                    target_uid.clone(),
                                                    target_display.clone(),
                                                    window,
                                                    cx,
                                                );
                                            }))
                                            .into_any_element(),
                                    );
                                } else {
                                    row_els.push(styled.into_any_element());
                                }
                            }
                            FlatInlineToken::InlineCode(code) => {
                                row_els.push(
                                    div()
                                        .px(px(spacing::SPACE_1))
                                        .bg(mono_rgb(palette::BG_ELEVATED))
                                        .border_1()
                                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .child(SharedString::from(code))
                                        .into_any_element(),
                                );
                            }
                            FlatInlineToken::Link { label, url } => {
                                let safe_url = url.clone();
                                row_els.push(
                                    div()
                                        .id(SharedString::from(format!(
                                            "lnk-{scope_prefix}-{event_id}-{block_idx}-{line_idx}-{tok_idx}"
                                        )))
                                        .cursor_pointer()
                                        .font_family(typography::FONT_UI_SANS)
                                        .text_size(px(typography::TEXT_BASE))
                                        .line_height(px(typography::LINE_HEIGHT_BODY))
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .underline()
                                        .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            if is_safe_https_url(&safe_url) {
                                                cx.open_url(&safe_url);
                                            }
                                        }))
                                        .child(SharedString::from(label))
                                        .into_any_element(),
                                );
                            }
                            FlatInlineToken::Emoji { shortcode, mxc_uri } => {
                                let el_id = SharedString::from(format!(
                                    "em-{scope_prefix}-{event_id}-{block_idx}-{line_idx}-{tok_idx}"
                                ));
                                row_els.push(render_mxc_image_box(
                                    shell, el_id, &mxc_uri, &shortcode, emoji_px, emoji_px, false,
                                ));
                            }
                        }
                    }
                    block_els.push(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_y(px(spacing::SPACE_MICRO))
                            .children(row_els)
                            .into_any_element(),
                    );
                }
            }
        }
    }

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_1))
        .children(block_els)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ratrix_core::{ImagePackEntry, ImagePackUsage, PackScope, ResolvedPackEntry};

    use super::{
        split_text_with_mentions, text_contains_mention, tokenize_message_lines, InlineSegment,
        MentionTextPart,
    };

    fn room_emote(sc: &str, mxc: &str) -> (String, ResolvedPackEntry) {
        (
            sc.to_owned(),
            ResolvedPackEntry {
                entry: ImagePackEntry {
                    shortcode: sc.to_owned(),
                    mxc_uri: mxc.to_owned(),
                    body: None,
                    mime_type: Some("image/png".to_owned()),
                    width: Some(32),
                    height: Some(32),
                    size_bytes: None,
                    usage: ImagePackUsage::EMOTICON_ONLY,
                },
                scope: PackScope::Room {
                    room_id: "!r:hs".to_owned(),
                },
                state_key: String::new(),
                pack_name: "Default".to_owned(),
                overridden_for_emoticon: false,
                overridden_for_sticker: false,
            },
        )
    }

    #[test]
    fn inline_tokenizer_preserves_plain_fast_path_and_detects_jumbo_emojis() {
        let room_emotes = BTreeMap::from([
            room_emote("ferris", "mxc://hs/ferris"),
            room_emote("wave", "mxc://hs/wave"),
        ]);
        let empty = BTreeMap::new();

        // Plain message with Rust path and timestamp takes fast path.
        let plain =
            tokenize_message_lines("std::sync::Arc at 12:30:00 :unknown:", &empty, &room_emotes);
        assert!(!plain.has_custom_emojis);
        assert!(!plain.is_jumbo_emoji_only);

        // Adjacent custom emojis + only whitespace -> jumbo emoji mode!
        let jumbo = tokenize_message_lines(":ferris::wave:  :ferris:", &empty, &room_emotes);
        assert!(jumbo.has_custom_emojis);
        assert!(jumbo.is_jumbo_emoji_only);
        assert_eq!(jumbo.lines.len(), 1);
        assert!(jumbo.lines[0].iter().any(|s| matches!(
            s,
            InlineSegment::Emoji { shortcode, mxc_uri } if shortcode == "ferris" && mxc_uri == "mxc://hs/ferris"
        )));

        // Mixed text & event inline_emotes overrides room emote
        let event_emotes =
            BTreeMap::from([("ferris".to_owned(), "mxc://hs/remote_ferris".to_owned())]);
        let mixed = tokenize_message_lines("hello :ferris:\nstd::io", &event_emotes, &room_emotes);
        assert!(mixed.has_custom_emojis);
        assert!(!mixed.is_jumbo_emoji_only);
        assert_eq!(mixed.lines.len(), 2);
        assert!(mixed.lines[0].contains(&InlineSegment::Emoji {
            shortcode: "ferris".to_owned(),
            mxc_uri: "mxc://hs/remote_ferris".to_owned(),
        }));
        assert_eq!(
            mixed.lines[1],
            vec![InlineSegment::Text("std::io".to_owned())]
        );
    }

    #[test]
    fn split_text_with_mentions_highlights_mxids_and_localparts_and_ignores_emails() {
        assert!(!text_contains_mention("mail user@example.com please"));
        assert!(text_contains_mention("hey @alice:hs, check @bob!"));

        let parts = split_text_with_mentions(
            "hi @alice:hs, ping @bob and user@example.com!",
            Some("@alice:hs"),
            Some("Alice"),
        );
        assert_eq!(
            parts,
            vec![
                MentionTextPart::Plain("hi ".to_owned()),
                MentionTextPart::Mention {
                    text: "@alice:hs".to_owned(),
                    display_label: "@alice:hs".to_owned(),
                    resolved_user_id: Some("@alice:hs".to_owned()),
                    is_self: true,
                    is_room: false,
                },
                MentionTextPart::Plain(", ping ".to_owned()),
                MentionTextPart::Mention {
                    text: "@bob".to_owned(),
                    display_label: "@bob".to_owned(),
                    resolved_user_id: None,
                    is_self: false,
                    is_room: false,
                },
                MentionTextPart::Plain(" and user@example.com!".to_owned()),
            ]
        );

        let local_self =
            split_text_with_mentions("hello @alice!", Some("@alice:hs"), Some("Alice"));
        assert_eq!(
            local_self,
            vec![
                MentionTextPart::Plain("hello ".to_owned()),
                MentionTextPart::Mention {
                    text: "@alice".to_owned(),
                    display_label: "@alice".to_owned(),
                    resolved_user_id: Some("@alice:hs".to_owned()),
                    is_self: true,
                    is_room: false,
                },
                MentionTextPart::Plain("!".to_owned()),
            ]
        );
    }

    #[test]
    fn split_text_with_mentions_for_room_resolves_clickable_profiles_and_room_broadcast() {
        use ratrix_core::{
            RoomMemberItem, RoomMemberMembership, RoomMemberRole, RoomMembersSnapshot,
        };

        let members = RoomMembersSnapshot {
            members: vec![
                RoomMemberItem {
                    user_id: "@alice:hs".to_owned(),
                    display_name: "Alice".to_owned(),
                    avatar_url: None,
                    membership: RoomMemberMembership::Joined,
                    power_level: 0,
                    role: RoomMemberRole::Member,
                },
                RoomMemberItem {
                    user_id: "@bob:hs".to_owned(),
                    display_name: "Bob".to_owned(),
                    avatar_url: None,
                    membership: RoomMemberMembership::Joined,
                    power_level: 50,
                    role: RoomMemberRole::Moderator,
                },
            ],
            ..RoomMembersSnapshot::default()
        };

        let parts = super::split_text_with_mentions_for_room(
            "@room cc @alice:hs and @bob",
            Some("@alice:hs"),
            Some("Alice"),
            Some(&members),
            true,
        );
        assert_eq!(
            parts,
            vec![
                MentionTextPart::Mention {
                    text: "@room".to_owned(),
                    display_label: "@room".to_owned(),
                    resolved_user_id: None,
                    is_self: true,
                    is_room: true,
                },
                MentionTextPart::Plain(" cc ".to_owned()),
                MentionTextPart::Mention {
                    text: "@alice:hs".to_owned(),
                    display_label: "@Alice".to_owned(),
                    resolved_user_id: Some("@alice:hs".to_owned()),
                    is_self: true,
                    is_room: false,
                },
                MentionTextPart::Plain(" and ".to_owned()),
                MentionTextPart::Mention {
                    text: "@bob".to_owned(),
                    display_label: "@Bob".to_owned(),
                    resolved_user_id: Some("@bob:hs".to_owned()),
                    is_self: false,
                    is_room: false,
                },
            ]
        );
    }
}
