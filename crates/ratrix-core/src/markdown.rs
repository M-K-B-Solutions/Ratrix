//! Safe, zero-dependency pure-Rust Markdown AST parser, Matrix reply-fallback
//! stripper, and safe `org.matrix.custom.html` formatter.
//!
//! Supports `**bold**`, `*italic*`, `` `inline code` ``, fenced ```` ``` ````
//! code blocks, clickable `https://` links (bare and `[label](https://...)`),
//! and MSC2545 `:shortcode:` custom emojis with strict `https://`-only scheme
//! enforcement and bounded linear parsing.

use std::collections::BTreeMap;

use crate::{
    domain::validate_matrix_user_id,
    image_pack::{validate_shortcode, ResolvedPackEntry},
};

const MAX_INLINE_DEPTH: usize = 4;

/// Top-level block inside a parsed chat message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownBlock {
    Paragraph(Vec<InlineSpan>),
    CodeBlock {
        language: Option<String>,
        code: String,
    },
}

/// Inline span inside a [`MarkdownBlock::Paragraph`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineSpan {
    Text(String),
    Bold(Vec<InlineSpan>),
    Italic(Vec<InlineSpan>),
    InlineCode(String),
    Link { label: String, url: String },
    CustomEmoji { shortcode: String, mxc_uri: String },
}

/// Parsed chat message representation for monochrome timeline rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMessageBody {
    pub blocks: Vec<MarkdownBlock>,
    pub has_rich_formatting: bool,
    pub is_jumbo_emoji_only: bool,
}

/// Returns `true` iff `url` is a valid, safe `https://` URL without whitespace,
/// control characters, or dangerous schemes.
pub fn is_safe_https_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty() && !host.starts_with('.') && host.contains('.') || host == "localhost"
}

/// Strips legacy Matrix spec plain-text reply fallback lines (`> <@user:hs> ...\n\n`)
/// from incoming reply bodies while preserving normal user-authored blockquotes.
pub fn strip_matrix_reply_fallback(body: &str) -> &str {
    let normalized = body;
    let Some(first_line) = normalized.lines().next() else {
        return body;
    };
    // Matrix spec plain-text reply fallback always begins with `> <@` or `> * <@`.
    if !first_line.starts_with("> <@") && !first_line.starts_with("> * <@") {
        return body;
    }

    let mut offset = 0usize;
    let mut saw_fallback_line = false;
    for chunk in normalized.split_inclusive('\n') {
        let line = chunk.trim_end_matches(['\r', '\n']);
        if line.starts_with("> ") || line == ">" {
            saw_fallback_line = true;
            offset += chunk.len();
            continue;
        }
        if saw_fallback_line && line.is_empty() {
            offset += chunk.len();
            let rest = &normalized[offset..];
            return if rest.is_empty() { body } else { rest };
        }
        break;
    }
    body
}

/// Parses `body` into monochrome Markdown blocks and inline spans.
pub fn parse_message_markdown(
    body: &str,
    inline_emotes: &BTreeMap<String, String>,
    room_emoticons: &BTreeMap<String, ResolvedPackEntry>,
) -> ParsedMessageBody {
    let mut blocks = Vec::new();
    let mut has_rich_formatting = false;
    let mut emoji_count = 0usize;
    let mut has_non_ws_non_emoji = false;

    let lines: Vec<&str> = body.split('\n').collect();
    let mut idx = 0usize;
    let mut para_lines: Vec<&str> = Vec::new();

    while idx < lines.len() {
        let line = lines[idx].strip_suffix('\r').unwrap_or(lines[idx]);
        if let Some(fence_rest) = line.strip_prefix("```") {
            flush_paragraph(
                &mut para_lines,
                inline_emotes,
                room_emoticons,
                &mut blocks,
                &mut has_rich_formatting,
                &mut emoji_count,
                &mut has_non_ws_non_emoji,
            );
            has_rich_formatting = true;
            has_non_ws_non_emoji = true;

            let lang_trimmed = fence_rest.trim();
            let language = if lang_trimmed.is_empty() {
                None
            } else {
                Some(lang_trimmed.to_owned())
            };

            idx += 1;
            let mut code_lines = Vec::new();
            while idx < lines.len() {
                let inner = lines[idx].strip_suffix('\r').unwrap_or(lines[idx]);
                if inner.trim() == "```" {
                    idx += 1;
                    break;
                }
                code_lines.push(inner);
                idx += 1;
            }
            blocks.push(MarkdownBlock::CodeBlock {
                language,
                code: code_lines.join("\n"),
            });
            continue;
        }

        para_lines.push(line);
        idx += 1;
    }

    flush_paragraph(
        &mut para_lines,
        inline_emotes,
        room_emoticons,
        &mut blocks,
        &mut has_rich_formatting,
        &mut emoji_count,
        &mut has_non_ws_non_emoji,
    );

    let is_jumbo_emoji_only =
        !has_non_ws_non_emoji && (1..=6).contains(&emoji_count) && !has_code_blocks(&blocks);

    ParsedMessageBody {
        blocks,
        has_rich_formatting,
        is_jumbo_emoji_only,
    }
}

fn has_code_blocks(blocks: &[MarkdownBlock]) -> bool {
    blocks
        .iter()
        .any(|b| matches!(b, MarkdownBlock::CodeBlock { .. }))
}

fn flush_paragraph(
    para_lines: &mut Vec<&str>,
    inline_emotes: &BTreeMap<String, String>,
    room_emoticons: &BTreeMap<String, ResolvedPackEntry>,
    blocks: &mut Vec<MarkdownBlock>,
    has_rich_formatting: &mut bool,
    emoji_count: &mut usize,
    has_non_ws_non_emoji: &mut bool,
) {
    if para_lines.is_empty() {
        return;
    }
    let joined = para_lines.join("\n");
    para_lines.clear();

    let mut parser = InlineParser {
        inline_emotes,
        room_emoticons,
        has_rich_formatting: false,
        emoji_count: 0,
        has_non_ws_non_emoji: false,
    };
    let spans = parser.parse(&joined, 0);
    *has_rich_formatting |= parser.has_rich_formatting;
    *emoji_count += parser.emoji_count;
    *has_non_ws_non_emoji |= parser.has_non_ws_non_emoji;
    blocks.push(MarkdownBlock::Paragraph(spans));
}

struct InlineParser<'a> {
    inline_emotes: &'a BTreeMap<String, String>,
    room_emoticons: &'a BTreeMap<String, ResolvedPackEntry>,
    has_rich_formatting: bool,
    emoji_count: usize,
    has_non_ws_non_emoji: bool,
}

impl<'a> InlineParser<'a> {
    fn parse(&mut self, input: &str, depth: usize) -> Vec<InlineSpan> {
        let mut out = Vec::new();
        let bytes = input.as_bytes();
        let mut text_start = 0usize;
        let mut cursor = 0usize;

        while cursor < bytes.len() {
            // 1. Inline code: `...`
            if bytes[cursor] == b'`' {
                if let Some((code_content, end_pos)) = parse_inline_code(input, cursor) {
                    self.push_plain(&input[text_start..cursor], &mut out);
                    self.has_rich_formatting = true;
                    self.has_non_ws_non_emoji = true;
                    out.push(InlineSpan::InlineCode(code_content.to_owned()));
                    cursor = end_pos;
                    text_start = cursor;
                    continue;
                }
            }

            // 2. Markdown link: [label](https://...)
            if bytes[cursor] == b'[' {
                if let Some((label, url, end_pos)) = parse_markdown_link(input, cursor) {
                    self.push_plain(&input[text_start..cursor], &mut out);
                    self.has_rich_formatting = true;
                    self.has_non_ws_non_emoji = true;
                    out.push(InlineSpan::Link {
                        label: label.to_owned(),
                        url: url.to_owned(),
                    });
                    cursor = end_pos;
                    text_start = cursor;
                    continue;
                }
            }

            // 3. Bare https:// URL
            if input[cursor..].starts_with("https://")
                && (cursor == 0 || is_url_boundary_before(input[..cursor].chars().next_back()))
            {
                if let Some((url, end_pos)) = parse_bare_https_url(input, cursor) {
                    self.push_plain(&input[text_start..cursor], &mut out);
                    self.has_rich_formatting = true;
                    self.has_non_ws_non_emoji = true;
                    out.push(InlineSpan::Link {
                        label: url.to_owned(),
                        url: url.to_owned(),
                    });
                    cursor = end_pos;
                    text_start = cursor;
                    continue;
                }
            }

            // 4. Bold **...** (before single *)
            if depth < MAX_INLINE_DEPTH && input[cursor..].starts_with("**") {
                if let Some((inner, end_pos)) = parse_delimited_bold(input, cursor) {
                    self.push_plain(&input[text_start..cursor], &mut out);
                    self.has_rich_formatting = true;
                    self.has_non_ws_non_emoji = true;
                    let children = self.parse(inner, depth + 1);
                    out.push(InlineSpan::Bold(children));
                    cursor = end_pos;
                    text_start = cursor;
                    continue;
                }
            }

            // 5. Italic *...* (only when not ** and respects whitespace boundaries)
            if depth < MAX_INLINE_DEPTH
                && bytes[cursor] == b'*'
                && !input[cursor..].starts_with("**")
            {
                if let Some((inner, end_pos)) = parse_delimited_italic(input, cursor) {
                    self.push_plain(&input[text_start..cursor], &mut out);
                    self.has_rich_formatting = true;
                    self.has_non_ws_non_emoji = true;
                    let children = self.parse(inner, depth + 1);
                    out.push(InlineSpan::Italic(children));
                    cursor = end_pos;
                    text_start = cursor;
                    continue;
                }
            }

            // 6. MSC2545 custom emoji :shortcode:
            if bytes[cursor] == b':' {
                if cursor + 1 < bytes.len() && bytes[cursor + 1] == b':' {
                    cursor += 2;
                    continue;
                }
                if let Some(rel_close) = bytes[cursor + 1..].iter().position(|&b| b == b':') {
                    let close_idx = cursor + 1 + rel_close;
                    let candidate = &input[cursor + 1..close_idx];
                    if validate_shortcode(candidate).is_ok() {
                        let resolved_uri =
                            self.inline_emotes.get(candidate).cloned().or_else(|| {
                                self.room_emoticons
                                    .get(candidate)
                                    .map(|r| r.entry.mxc_uri.clone())
                            });
                        if let Some(mxc_uri) = resolved_uri {
                            self.push_plain(&input[text_start..cursor], &mut out);
                            self.has_rich_formatting = true;
                            self.emoji_count += 1;
                            out.push(InlineSpan::CustomEmoji {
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

            let ch_len = input[cursor..].chars().next().map_or(1, char::len_utf8);
            cursor += ch_len;
        }

        if text_start < input.len() {
            self.push_plain(&input[text_start..], &mut out);
        }

        out
    }

    fn push_plain(&mut self, slice: &str, out: &mut Vec<InlineSpan>) {
        if slice.is_empty() {
            return;
        }
        if slice.chars().any(|c| !c.is_whitespace()) {
            self.has_non_ws_non_emoji = true;
        }
        if let Some(InlineSpan::Text(last)) = out.last_mut() {
            last.push_str(slice);
        } else {
            out.push(InlineSpan::Text(slice.to_owned()));
        }
    }
}

fn is_url_boundary_before(prev: Option<char>) -> bool {
    match prev {
        None => true,
        Some(c) => c.is_whitespace() || matches!(c, '(' | '[' | '<' | '"' | '\''),
    }
}

fn parse_inline_code(input: &str, start: usize) -> Option<(&str, usize)> {
    let rest = &input[start + 1..];
    let rel_end = rest.find('`')?;
    if rel_end == 0 {
        return None;
    }
    let inner = &rest[..rel_end];
    if inner.contains('\n') {
        return None;
    }
    Some((inner, start + 1 + rel_end + 1))
}

fn parse_markdown_link(input: &str, start: usize) -> Option<(&str, &str, usize)> {
    let after_open = &input[start + 1..];
    let close_bracket = after_open.find(']')?;
    let label = &after_open[..close_bracket];
    if label.is_empty() || label.contains('\n') || label.contains('[') {
        return None;
    }
    let after_bracket = &after_open[close_bracket + 1..];
    let after_paren = after_bracket.strip_prefix('(')?;
    let close_paren = after_paren.find(')')?;
    let raw_url = after_paren[..close_paren].trim();
    if !is_safe_https_url(raw_url) {
        return None;
    }
    let total_len = 1 + close_bracket + 1 + 1 + close_paren + 1;
    Some((label, raw_url, start + total_len))
}

fn parse_bare_https_url(input: &str, start: usize) -> Option<(&str, usize)> {
    let rest = &input[start..];
    let raw_end = rest
        .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\''))
        .unwrap_or(rest.len());
    let mut url = &rest[..raw_end];

    // Strip trailing sentence punctuation and unmatched closing parens.
    loop {
        if let Some(trimmed) = url.strip_suffix(['.', ',', ';', ':', '!', '?']) {
            url = trimmed;
            continue;
        }
        if url.ends_with(')') {
            let opens = url.bytes().filter(|&b| b == b'(').count();
            let closes = url.bytes().filter(|&b| b == b')').count();
            if closes > opens {
                url = &url[..url.len() - 1];
                continue;
            }
        }
        break;
    }

    if !is_safe_https_url(url) {
        return None;
    }
    Some((url, start + url.len()))
}

fn parse_delimited_bold(input: &str, start: usize) -> Option<(&str, usize)> {
    let rest = &input[start + 2..];
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        return None;
    }
    let mut search = 0usize;
    while let Some(rel) = rest[search..].find("**") {
        let candidate_end = search + rel;
        if candidate_end > 0 {
            let inner = &rest[..candidate_end];
            if !inner.ends_with(char::is_whitespace) && !inner.contains('\n') {
                return Some((inner, start + 2 + candidate_end + 2));
            }
        }
        search = candidate_end + 2;
    }
    None
}

fn parse_delimited_italic(input: &str, start: usize) -> Option<(&str, usize)> {
    let rest = &input[start + 1..];
    if rest.is_empty() || rest.starts_with(char::is_whitespace) || rest.starts_with('*') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            return None;
        }
        if bytes[i] == b'*' {
            let next_is_star = i + 1 < bytes.len() && bytes[i + 1] == b'*';
            let prev_is_star = i > 0 && bytes[i - 1] == b'*';
            if !next_is_star && !prev_is_star && i > 0 {
                let inner = &rest[..i];
                if !inner.ends_with(char::is_whitespace) {
                    return Some((inner, start + 1 + i + 1));
                }
            }
        }
        i += 1;
    }
    None
}

/// Renders safe HTML (`org.matrix.custom.html`) for outbound messages containing
/// supported Markdown formatting, MSC2545 custom emojis, or `@user:server` mentions.
/// Returns `None` for plain text with no rich formatting or user mentions.
pub fn render_safe_matrix_html(
    body: &str,
    room_emoticons: &BTreeMap<String, ResolvedPackEntry>,
) -> Option<String> {
    let empty_mentions = BTreeMap::new();
    render_safe_matrix_html_with_mentions(body, room_emoticons, &empty_mentions)
}

/// Renders safe HTML (`org.matrix.custom.html`) for outbound messages, converting valid
/// `@user:server` tokens outside code/links into standard Matrix mention pills:
/// `<a href="https://matrix.to/#/@user:server">Display Name</a>` (HTML-escaped).
///
/// Returns `None` when the message has neither rich formatting/emotes nor user mentions.
pub fn render_safe_matrix_html_with_mentions(
    body: &str,
    room_emoticons: &BTreeMap<String, ResolvedPackEntry>,
    mention_display_names: &BTreeMap<String, String>,
) -> Option<String> {
    let empty = BTreeMap::new();
    let parsed = parse_message_markdown(body, &empty, room_emoticons);
    let has_mention_pill = blocks_contain_user_mention(&parsed.blocks);
    if !parsed.has_rich_formatting && !has_mention_pill {
        return None;
    }

    let mut html = String::with_capacity(body.len() + 64);
    for (idx, block) in parsed.blocks.iter().enumerate() {
        if idx > 0 {
            html.push('\n');
        }
        match block {
            MarkdownBlock::CodeBlock { language, code } => {
                html.push_str("<pre><code");
                if let Some(lang) = language {
                    let safe_lang: String = lang
                        .chars()
                        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                        .collect();
                    if !safe_lang.is_empty() {
                        html.push_str(" class=\"language-");
                        html.push_str(&safe_lang);
                        html.push('"');
                    }
                }
                html.push('>');
                push_escaped_html(&mut html, code);
                html.push_str("</code></pre>");
            }
            MarkdownBlock::Paragraph(spans) => {
                if parsed.blocks.len() > 1 {
                    html.push_str("<p>");
                }
                render_spans_html(&mut html, spans, mention_display_names);
                if parsed.blocks.len() > 1 {
                    html.push_str("</p>");
                }
            }
        }
    }
    Some(html)
}

#[inline]
fn is_html_mention_boundary_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

#[inline]
fn is_html_trailing_mention_punct(c: char) -> bool {
    matches!(c, '.' | ',' | '!' | '?' | ')' | ']' | ';' | ':')
}

fn find_next_mxid_mention(text: &str, from: usize) -> Option<(usize, usize, String)> {
    let mut cursor = from;
    while cursor < text.len() {
        let rel_at = text[cursor..].find('@')?;
        let idx = cursor + rel_at;
        let prev_char = text[..idx].chars().next_back();
        if !prev_char.is_some_and(is_html_mention_boundary_word_char) {
            let rest = &text[idx..];
            let end_offset = rest
                .char_indices()
                .find(|&(_, c)| {
                    c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | '"' | '\'' | '`')
                })
                .map(|(i, _)| i)
                .unwrap_or(rest.len());
            let mut candidate = &rest[..end_offset];
            while let Some(last) = candidate.chars().next_back() {
                if !is_html_trailing_mention_punct(last) {
                    break;
                }
                if last == ']' && candidate.matches(']').count() <= candidate.matches('[').count() {
                    break;
                }
                candidate = &candidate[..candidate.len() - last.len_utf8()];
            }
            if let Ok(valid) = validate_matrix_user_id(candidate) {
                return Some((idx, idx + candidate.len(), valid));
            }
        }
        cursor = idx + '@'.len_utf8();
    }
    None
}

fn spans_contain_user_mention(spans: &[InlineSpan]) -> bool {
    spans.iter().any(|span| match span {
        InlineSpan::Text(t) => find_next_mxid_mention(t, 0).is_some(),
        InlineSpan::Bold(children) | InlineSpan::Italic(children) => {
            spans_contain_user_mention(children)
        }
        InlineSpan::InlineCode(_) | InlineSpan::Link { .. } | InlineSpan::CustomEmoji { .. } => {
            false
        }
    })
}

fn blocks_contain_user_mention(blocks: &[MarkdownBlock]) -> bool {
    blocks.iter().any(|block| match block {
        MarkdownBlock::Paragraph(spans) => spans_contain_user_mention(spans),
        MarkdownBlock::CodeBlock { .. } => false,
    })
}

fn push_text_with_mention_pills(
    out: &mut String,
    line: &str,
    mention_display_names: &BTreeMap<String, String>,
) {
    let mut cursor = 0usize;
    while let Some((start, end, user_id)) = find_next_mxid_mention(line, cursor) {
        if start > cursor {
            push_escaped_html(out, &line[cursor..start]);
        }
        let label = mention_display_names
            .get(&user_id)
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(user_id.as_str());
        out.push_str("<a href=\"https://matrix.to/#/");
        push_escaped_html(out, &user_id);
        out.push_str("\">");
        push_escaped_html(out, label);
        out.push_str("</a>");
        cursor = end;
    }
    if cursor < line.len() {
        push_escaped_html(out, &line[cursor..]);
    }
}

fn render_spans_html(
    out: &mut String,
    spans: &[InlineSpan],
    mention_display_names: &BTreeMap<String, String>,
) {
    for span in spans {
        match span {
            InlineSpan::Text(t) => {
                for (line_idx, line) in t.split('\n').enumerate() {
                    if line_idx > 0 {
                        out.push_str("<br />");
                    }
                    push_text_with_mention_pills(out, line, mention_display_names);
                }
            }
            InlineSpan::Bold(children) => {
                out.push_str("<strong>");
                render_spans_html(out, children, mention_display_names);
                out.push_str("</strong>");
            }
            InlineSpan::Italic(children) => {
                out.push_str("<em>");
                render_spans_html(out, children, mention_display_names);
                out.push_str("</em>");
            }
            InlineSpan::InlineCode(code) => {
                out.push_str("<code>");
                push_escaped_html(out, code);
                out.push_str("</code>");
            }
            InlineSpan::Link { label, url } => {
                out.push_str("<a href=\"");
                push_escaped_html(out, url);
                out.push_str("\">");
                push_escaped_html(out, label);
                out.push_str("</a>");
            }
            InlineSpan::CustomEmoji { shortcode, mxc_uri } => {
                out.push_str("<img data-mx-emoticon src=\"");
                push_escaped_html(out, mxc_uri);
                out.push_str("\" alt=\":");
                push_escaped_html(out, shortcode);
                out.push_str(":\" title=\":");
                push_escaped_html(out, shortcode);
                out.push_str(":\" height=\"32\" />");
            }
        }
    }
}

fn push_escaped_html(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            other => out.push(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::image_pack::{ImagePackEntry, ImagePackUsage, PackScope, ResolvedPackEntry};

    use super::{
        is_safe_https_url, parse_message_markdown, render_safe_matrix_html,
        strip_matrix_reply_fallback, InlineSpan, MarkdownBlock,
    };

    fn emote(sc: &str, mxc: &str) -> (String, ResolvedPackEntry) {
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
                pack_name: "Pack".to_owned(),
                overridden_for_emoticon: false,
                overridden_for_sticker: false,
            },
        )
    }

    #[test]
    fn parses_bold_italic_inline_code_and_blocks_without_math_false_positives() {
        let empty = BTreeMap::new();
        let empty_room = BTreeMap::new();
        let parsed = parse_message_markdown(
            "Hello **bold** and *italic* and `**not bold**` and 2 * 3 * 4",
            &empty,
            &empty_room,
        );
        assert!(parsed.has_rich_formatting);
        assert!(!parsed.is_jumbo_emoji_only);
        assert_eq!(parsed.blocks.len(), 1);
        let MarkdownBlock::Paragraph(spans) = &parsed.blocks[0] else {
            panic!("expected paragraph");
        };
        assert_eq!(
            spans,
            &vec![
                InlineSpan::Text("Hello ".to_owned()),
                InlineSpan::Bold(vec![InlineSpan::Text("bold".to_owned())]),
                InlineSpan::Text(" and ".to_owned()),
                InlineSpan::Italic(vec![InlineSpan::Text("italic".to_owned())]),
                InlineSpan::Text(" and ".to_owned()),
                InlineSpan::InlineCode("**not bold**".to_owned()),
                InlineSpan::Text(" and 2 * 3 * 4".to_owned()),
            ]
        );
    }

    #[test]
    fn parses_fenced_code_blocks_including_unclosed_fence() {
        let empty = BTreeMap::new();
        let empty_room = BTreeMap::new();
        let msg = "Before\n```rust\nlet x = **1**;\n```\nAfter\n```\nunclosed";
        let parsed = parse_message_markdown(msg, &empty, &empty_room);
        assert_eq!(parsed.blocks.len(), 4);
        assert_eq!(
            parsed.blocks[1],
            MarkdownBlock::CodeBlock {
                language: Some("rust".to_owned()),
                code: "let x = **1**;".to_owned(),
            }
        );
        assert_eq!(
            parsed.blocks[3],
            MarkdownBlock::CodeBlock {
                language: None,
                code: "unclosed".to_owned(),
            }
        );
    }

    #[test]
    fn enforces_https_only_links_and_preserves_balanced_parens() {
        let empty = BTreeMap::new();
        let empty_room = BTreeMap::new();
        assert!(is_safe_https_url("https://matrix.org/docs"));
        assert!(!is_safe_https_url("http://matrix.org"));
        assert!(!is_safe_https_url("javascript:alert(1)"));
        assert!(!is_safe_https_url("file:///etc/passwd"));
        assert!(!is_safe_https_url("data:text/html,hi"));

        let parsed = parse_message_markdown(
            "Check (https://en.wikipedia.org/wiki/Rust_(programming_language)). Also [bad](javascript:alert(1)) and [good](https://ratrix.dev).",
            &empty,
            &empty_room,
        );
        let MarkdownBlock::Paragraph(spans) = &parsed.blocks[0] else {
            panic!("expected paragraph");
        };
        assert!(spans.contains(&InlineSpan::Link {
            label: "https://en.wikipedia.org/wiki/Rust_(programming_language)".to_owned(),
            url: "https://en.wikipedia.org/wiki/Rust_(programming_language)".to_owned(),
        }));
        assert!(spans.contains(&InlineSpan::Link {
            label: "good".to_owned(),
            url: "https://ratrix.dev".to_owned(),
        }));
        assert!(spans
            .iter()
            .any(|s| matches!(s, InlineSpan::Text(t) if t.contains("[bad](javascript:alert(1))"))));
    }

    #[test]
    fn handles_custom_emojis_jumbo_mode_and_adversarial_stars() {
        let room_emotes = BTreeMap::from([emote("ferris", "mxc://hs/ferris")]);
        let empty = BTreeMap::new();
        let empty_room = BTreeMap::new();

        let jumbo = parse_message_markdown(":ferris:  :ferris:", &empty, &room_emotes);
        assert!(jumbo.is_jumbo_emoji_only);
        assert!(jumbo.has_rich_formatting);

        let plain = parse_message_markdown("std::sync::Arc 12:30:00", &empty, &room_emotes);
        assert!(!plain.has_rich_formatting);

        let stars = "*".repeat(256);
        let adv = parse_message_markdown(&stars, &empty, &empty_room);
        assert!(!adv.blocks.is_empty());

        let html = render_safe_matrix_html("Hello **<world>** :ferris:", &room_emotes)
            .expect("formatted html");
        assert!(html.contains("<strong>&lt;world&gt;</strong>"));
        assert!(html.contains("data-mx-emoticon"));
    }

    #[test]
    fn strips_matrix_reply_fallback_only_when_matching_spec_prefix() {
        let with_fallback = "> <@alice:matrix.org> original\n> line 2\n\nActual reply";
        assert_eq!(strip_matrix_reply_fallback(with_fallback), "Actual reply");

        let normal_quote = "> user-authored quote\n\nStill kept";
        assert_eq!(strip_matrix_reply_fallback(normal_quote), normal_quote);
    }

    #[test]
    fn outbound_mention_html_pills_escape_display_names_and_skip_code_and_emails() {
        let empty_emotes = BTreeMap::new();
        let names = BTreeMap::from([
            ("@alice:hs".to_owned(), "Alice <Admin> & \"Co\"".to_owned()),
            ("@bob:hs".to_owned(), "Bob".to_owned()),
        ]);

        let html = super::render_safe_matrix_html_with_mentions(
            "Hey @alice:hs, check `@bob:hs` and email user@example.com; cc @carol:hs!",
            &empty_emotes,
            &names,
        )
        .expect("mentions should produce HTML");

        assert_eq!(
            html,
            "Hey <a href=\"https://matrix.to/#/@alice:hs\">Alice &lt;Admin&gt; &amp; &quot;Co&quot;</a>, check <code>@bob:hs</code> and email user@example.com; cc <a href=\"https://matrix.to/#/@carol:hs\">@carol:hs</a>!"
        );

        // Plain text without mentions or markdown stays None.
        assert_eq!(
            super::render_safe_matrix_html_with_mentions(
                "No mentions here user@example.com",
                &empty_emotes,
                &names
            ),
            None
        );

        // Fenced code blocks must not convert MXIDs into pills.
        let fenced = super::render_safe_matrix_html_with_mentions(
            "```\n@alice:hs\n```",
            &empty_emotes,
            &names,
        )
        .expect("fenced code produces html");
        assert!(!fenced.contains("matrix.to"));
    }
}
