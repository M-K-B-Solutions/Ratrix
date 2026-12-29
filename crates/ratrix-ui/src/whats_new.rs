//! OS-aware, plain-language "What's New" release notes manifest, launch resolution,
//! and sharp-edged monochrome modal view.
//!
//! Zero network calls: `assets/whats_new.json` is compiled directly into `ratrix-ui`
//! via `include_str!`, and all filtering happens purely in memory on launch or review.

use std::cmp::Ordering;

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, MouseButton, SharedString};
use ratrix_theme::{palette, spacing, typography};
use serde::{Deserialize, Serialize};

use crate::{
    shell::RatrixShell,
    style::{
        modal_scrim_bg, mono_cta_button, mono_hairline_h, mono_modal_header, mono_rgb,
        mono_section_overline,
    },
};

/// Embedded plain-language release notes manifest compiled into the binary.
pub const WHATS_NEW_MANIFEST_JSON: &str = include_str!("../../../assets/whats_new.json");

const DEFAULT_FOR_LINUX_NOTE: &str =
    "Bug fixes and improvements for Windows — no changes needed on Linux.";
const DEFAULT_FOR_WINDOWS_NOTE: &str =
    "Bug fixes and improvements for Linux — no changes needed on Windows.";

/// Supported desktop operating systems for release-note filtering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformTarget {
    Linux,
    Windows,
}

impl PlatformTarget {
    /// Returns the OS target of the current build.
    #[inline]
    pub const fn current() -> Self {
        #[cfg(target_os = "linux")]
        {
            Self::Linux
        }
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
    }
}

/// Concise single-line copy shown when an update only contains changes for the other OS.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtherOsNote {
    #[serde(default)]
    pub for_linux: String,
    #[serde(default)]
    pub for_windows: String,
}

impl OtherOsNote {
    #[inline]
    pub fn for_platform(&self, platform: PlatformTarget) -> &str {
        match platform {
            PlatformTarget::Linux => {
                let s = self.for_linux.trim();
                if s.is_empty() {
                    DEFAULT_FOR_LINUX_NOTE
                } else {
                    s
                }
            }
            PlatformTarget::Windows => {
                let s = self.for_windows.trim();
                if s.is_empty() {
                    DEFAULT_FOR_WINDOWS_NOTE
                } else {
                    s
                }
            }
        }
    }
}

/// Single version entry in `assets/whats_new.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhatsNewEntry {
    pub version: String,
    pub headline: String,
    #[serde(default)]
    pub all: Vec<String>,
    #[serde(default)]
    pub linux: Vec<String>,
    #[serde(default)]
    pub windows: Vec<String>,
    #[serde(default)]
    pub other_os_note: OtherOsNote,
}

/// Filtered release-note body for a specific OS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhatsNewBody {
    Bullets(Vec<String>),
    OtherOsNote(String),
}

/// Ready-to-render, OS-filtered release notes for one version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWhatsNew {
    pub version: String,
    pub headline: String,
    pub body: WhatsNewBody,
}

/// Startup decision for the post-update "What's New" popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhatsNewResolution {
    /// Show the modal automatically; persist the version when the user dismisses it.
    Show(ResolvedWhatsNew),
    /// Do not show the modal, but silently persist this version as already seen.
    SeedOnly(String),
    /// Already seen (or older/equal version); no UI or disk write needed.
    None,
}

/// Parses a `whats_new.json` manifest string.
pub fn parse_whats_new_manifest(raw: &str) -> Result<Vec<WhatsNewEntry>, serde_json::Error> {
    serde_json::from_str(raw)
}

/// Parses the embedded `assets/whats_new.json` manifest compiled into `ratrix-ui`.
pub fn load_embedded_whats_new_manifest() -> Vec<WhatsNewEntry> {
    parse_whats_new_manifest(WHATS_NEW_MANIFEST_JSON).unwrap_or_default()
}

fn normalize_version(raw: &str) -> &str {
    raw.trim().trim_start_matches(['v', 'V'])
}

fn parse_version_tuple(raw: &str) -> Option<(u64, u64, u64)> {
    let clean = normalize_version(raw);
    let core = clean.split('-').next().unwrap_or(clean);
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn compare_versions(a: &str, b: &str) -> Ordering {
    match (parse_version_tuple(a), parse_version_tuple(b)) {
        (Some(ta), Some(tb)) => ta.cmp(&tb),
        _ => normalize_version(a).cmp(normalize_version(b)),
    }
}

fn clean_bullets(items: &[String]) -> Vec<String> {
    items
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn filter_entry_for_platform(
    entry: &WhatsNewEntry,
    platform: PlatformTarget,
) -> Option<ResolvedWhatsNew> {
    let mut bullets = clean_bullets(&entry.all);
    let (os_items, other_os_items) = match platform {
        PlatformTarget::Linux => (&entry.linux, &entry.windows),
        PlatformTarget::Windows => (&entry.windows, &entry.linux),
    };
    bullets.extend(clean_bullets(os_items));

    let body = if !bullets.is_empty() {
        WhatsNewBody::Bullets(bullets)
    } else if other_os_items.iter().any(|s| !s.trim().is_empty()) {
        WhatsNewBody::OtherOsNote(entry.other_os_note.for_platform(platform).to_owned())
    } else {
        return None;
    };

    Some(ResolvedWhatsNew {
        version: normalize_version(&entry.version).to_owned(),
        headline: entry.headline.trim().to_owned(),
        body,
    })
}

/// Resolves whether to show, silently seed, or suppress the "What's New" popup on app launch.
///
/// - Fresh install (`last_seen_version.is_none() && !had_existing_install_state`):
///   never shows popup; returns [`WhatsNewResolution::SeedOnly`].
/// - Already seen (`current_version <= last_seen_version`):
///   returns [`WhatsNewResolution::None`].
/// - Upgraded (`last_seen_version < current_version`, or `None` with existing install state):
///   filters `entry.all` + current OS bullets; falls back to the concise `other_os_note` if only
///   the other OS has entries; suppresses and seeds if neither OS has any bullets.
pub fn resolve_whats_new_for_launch(
    manifest: &[WhatsNewEntry],
    current_version: &str,
    last_seen_version: Option<&str>,
    had_existing_install_state: bool,
    platform: PlatformTarget,
) -> WhatsNewResolution {
    let current = normalize_version(current_version);
    if current.is_empty() {
        return WhatsNewResolution::None;
    }

    match last_seen_version
        .map(normalize_version)
        .filter(|s| !s.is_empty())
    {
        None if !had_existing_install_state => {
            return WhatsNewResolution::SeedOnly(current.to_owned());
        }
        Some(seen) if compare_versions(current, seen) != Ordering::Greater => {
            return WhatsNewResolution::None;
        }
        _ => {}
    }

    let Some(entry) = manifest
        .iter()
        .find(|e| normalize_version(&e.version) == current)
    else {
        return WhatsNewResolution::SeedOnly(current.to_owned());
    };

    match filter_entry_for_platform(entry, platform) {
        Some(resolved) => WhatsNewResolution::Show(resolved),
        None => WhatsNewResolution::SeedOnly(current.to_owned()),
    }
}

/// Resolves the current version's OS-filtered notes for manual review (`Settings -> General`).
pub fn resolve_whats_new_for_review(
    manifest: &[WhatsNewEntry],
    current_version: &str,
    platform: PlatformTarget,
) -> Option<ResolvedWhatsNew> {
    let current = normalize_version(current_version);
    let entry = manifest
        .iter()
        .find(|e| normalize_version(&e.version) == current)?;
    filter_entry_for_platform(entry, platform)
}

/// Renders the sharp-edged (`0px` radius) monochrome "What's New" modal overlay.
pub fn render_whats_new_modal(
    content: &ResolvedWhatsNew,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let title = format!("WHAT'S NEW IN RATRIX v{}", content.version);
    let body_el = match &content.body {
        WhatsNewBody::Bullets(bullets) => div()
            .flex()
            .flex_col()
            .gap(px(spacing::SPACE_2))
            .children(bullets.iter().map(|text| {
                div()
                    .flex()
                    .items_start()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .mt(px(7.0))
                            .w(px(4.0))
                            .h(px(4.0))
                            .flex_shrink_0()
                            .bg(mono_rgb(palette::PURE_WHITE)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(typography::FONT_UI_SANS)
                            .text_size(px(typography::TEXT_SM))
                            .text_color(mono_rgb(palette::TEXT_PRIMARY))
                            .child(SharedString::from(text.clone())),
                    )
            }))
            .into_any_element(),
        WhatsNewBody::OtherOsNote(note) => div()
            .p(px(spacing::SPACE_3))
            .bg(mono_rgb(palette::BG_BASE))
            .border_1()
            .border_color(mono_rgb(palette::BORDER_SUBTLE))
            .font_family(typography::FONT_UI_SANS)
            .text_size(px(typography::TEXT_SM))
            .text_color(mono_rgb(palette::TEXT_SECONDARY))
            .child(SharedString::from(note.clone()))
            .into_any_element(),
    };

    div()
        .id("whats-new-modal-backdrop")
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
                .id("whats-new-modal-panel")
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .w(px(500.0))
                .max_w_full()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .flex_col()
                .child(mono_modal_header(
                    title,
                    "whats-new-modal-close-btn",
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
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_1))
                                .child(mono_section_overline("Release Highlights"))
                                .child(
                                    div()
                                        .font_family(typography::FONT_UI_SANS)
                                        .text_size(px(typography::TEXT_BASE))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .child(SharedString::from(content.headline.clone())),
                                ),
                        )
                        .child(mono_hairline_h())
                        .child(body_el)
                        .child(
                            div()
                                .pt(px(spacing::SPACE_2))
                                .border_t_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .flex()
                                .items_center()
                                .justify_end()
                                .child(
                                    mono_cta_button("whats-new-got-it-btn", "[GOT IT]", true)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.close_modal(window, cx);
                                        })),
                                ),
                        ),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entry(all: &[&str], linux: &[&str], windows: &[&str]) -> WhatsNewEntry {
        WhatsNewEntry {
            version: "0.4.16".to_owned(),
            headline: "Smoother calls".to_owned(),
            all: all.iter().map(|s| (*s).to_owned()).collect(),
            linux: linux.iter().map(|s| (*s).to_owned()).collect(),
            windows: windows.iter().map(|s| (*s).to_owned()).collect(),
            other_os_note: OtherOsNote {
                for_linux: "Windows-only stability fixes — nothing needed on Linux.".to_owned(),
                for_windows: "Linux-only stability fixes — nothing needed on Windows.".to_owned(),
            },
        }
    }

    #[test]
    fn embedded_manifest_parses_and_contains_current_version() {
        let entries = parse_whats_new_manifest(WHATS_NEW_MANIFEST_JSON)
            .expect("assets/whats_new.json must parse cleanly");
        assert!(!entries.is_empty());
        let current = env!("CARGO_PKG_VERSION");
        assert!(
            entries
                .iter()
                .any(|e| normalize_version(&e.version) == current),
            "assets/whats_new.json must include an entry for {current}"
        );
    }

    #[test]
    fn fresh_install_suppresses_popup_and_seeds_version() {
        let manifest = vec![sample_entry(&["Fixed call audio drops."], &[], &[])];
        let res =
            resolve_whats_new_for_launch(&manifest, "0.4.16", None, false, PlatformTarget::Linux);
        assert_eq!(res, WhatsNewResolution::SeedOnly("0.4.16".to_owned()));
    }

    #[test]
    fn existing_user_upgrade_shows_once_then_suppresses_next_launch() {
        let manifest = vec![sample_entry(&["Fixed call audio drops."], &[], &[])];

        // Case 1: upgrading from older recorded version
        let first = resolve_whats_new_for_launch(
            &manifest,
            "0.4.16",
            Some("0.4.15"),
            true,
            PlatformTarget::Linux,
        );
        assert!(matches!(first, WhatsNewResolution::Show(_)));

        // Next launch after persisting 0.4.16
        let second = resolve_whats_new_for_launch(
            &manifest,
            "0.4.16",
            Some("0.4.16"),
            true,
            PlatformTarget::Linux,
        );
        assert_eq!(second, WhatsNewResolution::None);

        // Case 2: legacy install with no last_seen version yet but existing state on disk
        let legacy =
            resolve_whats_new_for_launch(&manifest, "0.4.16", None, true, PlatformTarget::Windows);
        assert!(matches!(legacy, WhatsNewResolution::Show(_)));
    }

    #[test]
    fn windows_only_update_hides_windows_bullets_on_linux() {
        let manifest = vec![sample_entry(
            &[],
            &[],
            &["Fixed screen sharing on Windows 11."],
        )];

        let win = resolve_whats_new_for_launch(
            &manifest,
            "0.4.16",
            Some("0.4.15"),
            true,
            PlatformTarget::Windows,
        );
        assert_eq!(
            win,
            WhatsNewResolution::Show(ResolvedWhatsNew {
                version: "0.4.16".to_owned(),
                headline: "Smoother calls".to_owned(),
                body: WhatsNewBody::Bullets(vec!["Fixed screen sharing on Windows 11.".to_owned()]),
            })
        );

        let linux = resolve_whats_new_for_launch(
            &manifest,
            "0.4.16",
            Some("0.4.15"),
            true,
            PlatformTarget::Linux,
        );
        assert_eq!(
            linux,
            WhatsNewResolution::Show(ResolvedWhatsNew {
                version: "0.4.16".to_owned(),
                headline: "Smoother calls".to_owned(),
                body: WhatsNewBody::OtherOsNote(
                    "Windows-only stability fixes — nothing needed on Linux.".to_owned()
                ),
            })
        );
    }

    #[test]
    fn linux_only_update_hides_linux_bullets_on_windows() {
        let manifest = vec![sample_entry(
            &[],
            &["Fixed audio crackling on PipeWire."],
            &[],
        )];

        let linux = resolve_whats_new_for_launch(
            &manifest,
            "0.4.16",
            Some("0.4.15"),
            true,
            PlatformTarget::Linux,
        );
        assert_eq!(
            linux,
            WhatsNewResolution::Show(ResolvedWhatsNew {
                version: "0.4.16".to_owned(),
                headline: "Smoother calls".to_owned(),
                body: WhatsNewBody::Bullets(vec!["Fixed audio crackling on PipeWire.".to_owned()]),
            })
        );

        let win = resolve_whats_new_for_launch(
            &manifest,
            "0.4.16",
            Some("0.4.15"),
            true,
            PlatformTarget::Windows,
        );
        assert_eq!(
            win,
            WhatsNewResolution::Show(ResolvedWhatsNew {
                version: "0.4.16".to_owned(),
                headline: "Smoother calls".to_owned(),
                body: WhatsNewBody::OtherOsNote(
                    "Linux-only stability fixes — nothing needed on Windows.".to_owned()
                ),
            })
        );
    }

    #[test]
    fn cross_platform_update_filters_to_all_plus_current_os() {
        let manifest = vec![sample_entry(
            &["Faster app startup."],
            &["Fixed Linux tray icon click."],
            &["Fixed Windows installer shortcut."],
        )];

        let linux = resolve_whats_new_for_launch(
            &manifest,
            "0.4.16",
            Some("0.4.15"),
            true,
            PlatformTarget::Linux,
        );
        assert_eq!(
            linux,
            WhatsNewResolution::Show(ResolvedWhatsNew {
                version: "0.4.16".to_owned(),
                headline: "Smoother calls".to_owned(),
                body: WhatsNewBody::Bullets(vec![
                    "Faster app startup.".to_owned(),
                    "Fixed Linux tray icon click.".to_owned(),
                ]),
            })
        );

        let win = resolve_whats_new_for_launch(
            &manifest,
            "0.4.16",
            Some("0.4.15"),
            true,
            PlatformTarget::Windows,
        );
        assert_eq!(
            win,
            WhatsNewResolution::Show(ResolvedWhatsNew {
                version: "0.4.16".to_owned(),
                headline: "Smoother calls".to_owned(),
                body: WhatsNewBody::Bullets(vec![
                    "Faster app startup.".to_owned(),
                    "Fixed Windows installer shortcut.".to_owned(),
                ]),
            })
        );
    }

    #[test]
    fn empty_entry_suppresses_and_seeds_version() {
        let manifest = vec![sample_entry(&[], &[], &[])];
        let res = resolve_whats_new_for_launch(
            &manifest,
            "0.4.16",
            Some("0.4.15"),
            true,
            PlatformTarget::Linux,
        );
        assert_eq!(res, WhatsNewResolution::SeedOnly("0.4.16".to_owned()));
    }
}
