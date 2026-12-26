//! Shared pure-monochrome debounced fuzzy people picker combining local known users
//! (DMs, shared rooms, Spaces) with live homeserver `/user_directory/search` results.

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, SharedString};
use ratrix_core::{normalize_user_search_query, PeopleCandidateSource, PeopleSearchCandidate};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    shell::RatrixShell,
    style::{mono_avatar_tile, mono_rgb, mono_section_overline},
    timeline_state::derive_monogram_initials,
};

/// Debounce delay (ms) before dispatching live homeserver `/user_directory/search`.
pub const PEOPLE_SEARCH_DEBOUNCE_MS: u64 = 220;

/// Minimum trimmed character count before triggering a remote `/user_directory/search` request.
pub const PEOPLE_SEARCH_MIN_REMOTE_CHARS: usize = 2;

/// Returns the normalized remote directory search query when `raw` meets the minimum length
/// threshold for `/user_directory/search`, or `None` when only local fuzzy filtering should run.
pub fn should_dispatch_remote_people_search(raw: &str) -> Option<String> {
    let normalized = normalize_user_search_query(raw)?;
    if normalized.chars().count() < PEOPLE_SEARCH_MIN_REMOTE_CHARS {
        return None;
    }
    Some(normalized)
}

/// Configuration for rendering the shared monochrome people picker list inside a modal.
pub struct PeoplePickerViewConfig<'a> {
    pub id_prefix: &'a str,
    pub section_title: &'a str,
    pub query: &'a str,
    pub is_directory_loading: bool,
    pub max_list_height_px: f32,
    pub direct_mxid_subtitle: &'a str,
    pub empty_no_query_text: &'a str,
    pub empty_with_query_text: &'a str,
}

/// Renders the unified monochrome people picker results section:
/// - Direct `@user:server` exact-MXID card when `direct_mxid` is `Some`
/// - Section header with count / live directory loading status
/// - Deduplicated fuzzy-ranked local + homeserver directory candidate rows
pub fn render_people_picker_results<FDirect, FRow>(
    config: &PeoplePickerViewConfig<'_>,
    candidates: &[PeopleSearchCandidate],
    direct_mxid: Option<String>,
    render_direct_action: FDirect,
    render_row_action: FRow,
    cx: &mut Context<RatrixShell>,
) -> AnyElement
where
    FDirect: FnOnce(&str, &mut Context<RatrixShell>) -> AnyElement,
    FRow: Fn(&PeopleSearchCandidate, usize, &mut Context<RatrixShell>) -> AnyElement,
{
    let has_query = !config.query.trim().is_empty();
    let status_tag = if config.is_directory_loading && has_query {
        if candidates.is_empty() {
            "Searching directory...".to_owned()
        } else {
            format!("{} local · Searching...", candidates.len())
        }
    } else if !candidates.is_empty() {
        format!("{} found", candidates.len())
    } else if has_query {
        "0 found".to_owned()
    } else {
        String::new()
    };

    let direct_card = direct_mxid.map(|mxid| {
        let action_el = render_direct_action(&mxid, cx);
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
                    .child(mono_avatar_tile(derive_monogram_initials(&mxid), 28.0))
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
                                    .truncate()
                                    .child(SharedString::from(mxid)),
                            )
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child(SharedString::from(
                                        config.direct_mxid_subtitle.to_owned(),
                                    )),
                            ),
                    ),
            )
            .child(action_el)
    });

    let rows: Vec<AnyElement> = candidates
        .iter()
        .enumerate()
        .map(|(idx, cand)| {
            let action = render_row_action(cand, idx, cx);
            render_people_candidate_row(config.id_prefix, idx, cand, action)
        })
        .collect();
    let has_rows = !rows.is_empty();

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_2))
        .children(direct_card)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(mono_section_overline(config.section_title))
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
                .id(SharedString::from(format!(
                    "{}-people-results-scroll",
                    config.id_prefix
                )))
                .max_h(px(config.max_list_height_px))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .when(has_rows, |list| list.children(rows))
                .when(
                    !has_rows && config.is_directory_loading && has_query,
                    |list| list.child(render_picker_empty_note("Searching user directory...")),
                )
                .when(
                    !has_rows && (!config.is_directory_loading || !has_query),
                    |list| {
                        let msg = if has_query {
                            config.empty_with_query_text
                        } else {
                            config.empty_no_query_text
                        };
                        list.child(render_picker_empty_note(msg))
                    },
                ),
        )
        .into_any_element()
}

fn render_people_candidate_row(
    id_prefix: &str,
    idx: usize,
    cand: &PeopleSearchCandidate,
    action: AnyElement,
) -> AnyElement {
    let initials = derive_monogram_initials(&cand.display_name);
    let source_border = match cand.source {
        PeopleCandidateSource::DmFriend => palette::BORDER_STRONG,
        PeopleCandidateSource::SharedRoom | PeopleCandidateSource::Directory => {
            palette::BORDER_SUBTLE
        }
    };

    div()
        .id(SharedString::from(format!("{id_prefix}-people-row-{idx}")))
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(palette::BG_BASE))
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
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .child(mono_avatar_tile(initials, 28.0))
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_MICRO))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_1))
                                .min_w_0()
                                .child(
                                    div()
                                        .font_family(typography::FONT_UI_SANS)
                                        .text_size(px(typography::TEXT_SM))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .truncate()
                                        .child(SharedString::from(cand.display_name.clone())),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .px(px(spacing::SPACE_1))
                                        .border_1()
                                        .border_color(mono_rgb(source_border))
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child(cand.source.tag()),
                                ),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .truncate()
                                .child(SharedString::from(cand.user_id.clone())),
                        ),
                ),
        )
        .child(action)
        .into_any_element()
}

fn render_picker_empty_note(msg: &str) -> AnyElement {
    div()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_3))
        .bg(mono_rgb(palette::BG_BASE))
        .border_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .font_family(typography::FONT_UI_SANS)
        .text_size(px(typography::TEXT_XS))
        .text_color(mono_rgb(palette::TEXT_MUTED))
        .child(SharedString::from(msg.to_owned()))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::should_dispatch_remote_people_search;

    #[test]
    fn remote_dispatch_threshold_skips_blank_and_single_char_queries() {
        assert_eq!(should_dispatch_remote_people_search(""), None);
        assert_eq!(should_dispatch_remote_people_search("   "), None);
        assert_eq!(should_dispatch_remote_people_search("a"), None);
        assert_eq!(
            should_dispatch_remote_people_search("  al ").as_deref(),
            Some("al")
        );
        assert_eq!(
            should_dispatch_remote_people_search("@alice:hs").as_deref(),
            Some("@alice:hs")
        );
    }
}
