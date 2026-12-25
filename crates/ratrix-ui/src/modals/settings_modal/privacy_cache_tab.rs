//! Settings modal Privacy & Cache tab: private cache mode, public cache budget, and wipe actions.

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, SharedString};
use ratrix_core::{CacheSettings, CoreCommand, PrivateCacheMode, PUBLIC_CACHE_PRESETS_MB};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    shell::RatrixShell,
    style::{
        mono_ghost_button, mono_hairline_h, mono_rgb, mono_section_overline, mono_toggle_button,
    },
    timeline_state::format_byte_size,
};

use super::*;

pub(super) fn render_privacy_cache_section(
    settings: CacheSettings,
    stats: ratrix_core::CacheStats,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let ram_only_effective = stats.effective_private_mode == PrivateCacheMode::RamOnly;
    let ram_only_requested = settings.private_mode == PrivateCacheMode::RamOnly;
    let keyring_available = stats.keyring_available;
    let forced_ram_only = !keyring_available;

    let toggle_label = if forced_ram_only {
        "On (Forced)"
    } else if ram_only_effective {
        "On"
    } else {
        "Off"
    };

    let keyring_badge = if keyring_available {
        "Keyring Ready"
    } else {
        "Keyring Unavailable — Forced RAM-Only"
    };

    let on_text_color = if ram_only_effective {
        palette::TEXT_PRIMARY
    } else {
        palette::TEXT_MUTED
    };
    let off_text_color = if !ram_only_effective {
        palette::TEXT_PRIMARY
    } else {
        palette::TEXT_MUTED
    };

    let next_mode = if ram_only_requested {
        PrivateCacheMode::EncryptedAtRest
    } else {
        PrivateCacheMode::RamOnly
    };

    let private_usage_text = if ram_only_effective {
        format!(
            "RAM buffer: {}",
            format_byte_size(stats.private_ram_bytes_used)
        )
    } else {
        format!(
            "Encrypted disk: {} · RAM: {}",
            format_byte_size(stats.private_disk_bytes_used),
            format_byte_size(stats.private_ram_bytes_used)
        )
    };

    let public_usage_text = format!(
        "Used: {} / {} MB ({} items)",
        format_byte_size(stats.public_bytes_used),
        settings.public_max_mb,
        stats.public_item_count
    );

    let preset_buttons: Vec<AnyElement> = PUBLIC_CACHE_PRESETS_MB
        .into_iter()
        .map(|mb| {
            let is_active = settings.public_max_mb == mb;
            mono_toggle_button(
                SharedString::from(format!("settings-public-cap-{mb}")),
                SharedString::from(format!("{mb} MB")),
                is_active,
            )
            .on_click(cx.listener(move |this, _, _, _| {
                this.dispatch(CoreCommand::SetPublicCacheMaxMb(mb));
            }))
            .into_any_element()
        })
        .collect();

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_4))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(mono_section_overline("Privacy & Media Cache"))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(if keyring_available {
                            palette::TEXT_SECONDARY
                        } else {
                            palette::PURE_WHITE
                        }))
                        .child(keyring_badge),
                ),
        )
        // Private Room Media Tier Section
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
                        .gap(px(spacing::SPACE_3))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_SM))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child("Private Room Media — RAM-Only Mode"),
                        )
                        .child(
                            mono_toggle_button(
                                "settings-toggle-private-ram-only",
                                toggle_label,
                                ram_only_effective,
                            )
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .when(!forced_ram_only, |btn| {
                                btn.on_click(cx.listener(move |this, _, _, _| {
                                    this.dispatch(CoreCommand::SetPrivateCacheMode(next_mode));
                                }))
                            }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_1))
                        .child(render_on_off_description_row(
                            "On",
                            CacheSettings::PRIVATE_RAM_ONLY_ON_DESCRIPTION,
                            on_text_color,
                        ))
                        .child(render_on_off_description_row(
                            "Off",
                            CacheSettings::PRIVATE_RAM_ONLY_OFF_DESCRIPTION,
                            off_text_color,
                        )),
                )
                .child(
                    div()
                        .pt(px(spacing::SPACE_1))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing::SPACE_3))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(SharedString::from(private_usage_text)),
                        )
                        .child(
                            mono_ghost_button("settings-wipe-private-cache", "Wipe Private Cache")
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.wipe_private_cache(window, cx);
                                })),
                        ),
                ),
        )
        .child(mono_hairline_h())
        // Public Asset LRU Disk Cache Section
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
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_SM))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child("Public Asset LRU Disk Cache (Emojis / Stickers / Audio)"),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child(SharedString::from(public_usage_text)),
                        ),
                )
                .child(
                    div()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_SM))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child(CacheSettings::PUBLIC_CACHE_DESCRIPTION),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .flex_wrap()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .flex_wrap()
                                .gap(px(spacing::SPACE_1))
                                .children(preset_buttons),
                        )
                        .child(
                            mono_ghost_button("settings-clear-public-cache", "Clear Public Cache")
                                .on_click(cx.listener(|this, _, _, _| {
                                    this.dispatch(CoreCommand::ClearPublicCache);
                                })),
                        ),
                ),
        )
        .into_any_element()
}
