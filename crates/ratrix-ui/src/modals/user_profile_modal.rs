//! Compact sharp monochrome User Profile Card modal (`SPEC.md` §5.3).
//!
//! Opens when clicking any user's avatar or display name in the timeline, thread drawer,
//! DM header, or bottom-left local user bar.

use gpui::{
    div, prelude::*, px, AnyElement, ClipboardItem, Context, FontWeight, MouseButton, SharedString,
};
use ratrix_core::{mxid_localpart, AppState, E2eeBannerState};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    shell::RatrixShell,
    style::{
        modal_scrim_bg, mono_avatar_tile, mono_cta_button, mono_ghost_button, mono_hairline_h,
        mono_modal_header, mono_rgb, mono_section_overline,
    },
    timeline_state::derive_monogram_initials,
};

/// Resolved target metadata displayed inside the monochrome User Profile card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserProfileTarget {
    pub user_id: String,
    pub display_name: String,
    pub room_role: String,
    pub is_self: bool,
    pub is_room_encrypted: bool,
    pub verification_status_tag: String,
    pub verification_detail: String,
    pub mxid_copied: bool,
}

impl UserProfileTarget {
    /// Builds an honest, state-backed [`UserProfileTarget`] from current [`AppState`] context.
    pub fn from_state(
        state: &AppState,
        user_id: String,
        preferred_display_name: Option<String>,
    ) -> Self {
        let own_user_id = state.auth.user_id();
        let is_self = own_user_id == Some(user_id.as_str());

        let localpart = mxid_localpart(&user_id);
        let state_known = state.known_display_name_for_sender(&state.active_room_id, &user_id);
        let preferred_clean = preferred_display_name
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty());
        let resolved_name = match (preferred_clean, state_known) {
            (Some(pref), Some(known)) if pref == localpart && known != localpart => known,
            (Some(pref), _) => pref,
            (None, Some(known)) => known,
            (None, None) => localpart.to_owned(),
        };

        let active_room = state.active_room();
        let is_room_encrypted = active_room.is_some_and(|r| r.is_encrypted);
        let is_direct_peer = active_room
            .is_some_and(|r| r.is_direct && r.dm_peer_mxid.as_deref() == Some(user_id.as_str()));

        let room_role = if is_self {
            "Local Session · You".to_owned()
        } else if is_direct_peer {
            "Direct Message Peer".to_owned()
        } else if active_room.is_some() {
            "Room Member".to_owned()
        } else {
            "Matrix User".to_owned()
        };

        let (verification_status_tag, verification_detail) = if is_self {
            let cross_ready = state.auth.session().is_some_and(|s| s.cross_signing_ready);
            match (state.e2ee, cross_ready) {
                (E2eeBannerState::Verified, true) => (
                    "VERIFIED".to_owned(),
                    "This device is cross-signed and trusted by your account identity.".to_owned(),
                ),
                (E2eeBannerState::Unverified, _) | (_, false) => (
                    "UNVERIFIED".to_owned(),
                    "Verify this session or restore your Recovery Key to complete cross-signing."
                        .to_owned(),
                ),
                (E2eeBannerState::Unencrypted, _) => (
                    "ROOM UNENCRYPTED".to_owned(),
                    "Current room is unencrypted; session cross-signing is available via verification."
                        .to_owned(),
                ),
                (E2eeBannerState::Offline, _) => (
                    "OFFLINE".to_owned(),
                    "Connect to homeserver to check cross-signing verification status.".to_owned(),
                ),
            }
        } else if is_room_encrypted {
            (
                "E2EE ACTIVE".to_owned(),
                "Messages in this room are end-to-end encrypted. Start SAS verification to confirm identity."
                    .to_owned(),
            )
        } else {
            (
                "UNENCRYPTED ROOM".to_owned(),
                "This room is not end-to-end encrypted. You can still verify this user's Matrix identity."
                    .to_owned(),
            )
        };

        Self {
            user_id,
            display_name: resolved_name,
            room_role,
            is_self,
            is_room_encrypted,
            verification_status_tag,
            verification_detail,
            mxid_copied: false,
        }
    }
}

/// Renders the sharp monochrome User Profile Card overlay.
pub fn render_user_profile_modal(
    shell: &RatrixShell,
    profile: &UserProfileTarget,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let initials = derive_monogram_initials(&profile.display_name);
    let mxid_for_copy = profile.user_id.clone();
    let user_for_verify = profile.user_id.clone();
    let copy_label = if profile.mxid_copied {
        "Copied"
    } else {
        "Copy MXID"
    };
    let room_enc_label = if profile.is_room_encrypted {
        "End-to-End Encrypted"
    } else {
        "Unencrypted Room"
    };
    let can_verify = shell.state().auth.user_id().is_some();

    div()
        .id("user-profile-modal-backdrop")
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
                this.close_user_profile(window, cx);
            }),
        )
        .child(
            div()
                .id("user-profile-modal-card")
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .w(px(420.0))
                .max_h_full()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .flex_col()
                .child(mono_modal_header(
                    "User Profile",
                    "user-profile-close-esc",
                    cx.listener(|this, _, window, cx| {
                        this.close_user_profile(window, cx);
                    }),
                ))
                // Identity hero row
                .child(
                    div()
                        .p(px(spacing::SPACE_4))
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_3))
                        .child(
                            mono_avatar_tile(initials, 48.0)
                                .border_color(mono_rgb(palette::BORDER_STRONG)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_MICRO))
                                .child(
                                    div()
                                        .truncate()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_LG))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .child(SharedString::from(profile.display_name.clone())),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child(SharedString::from(profile.room_role.clone())),
                                ),
                        ),
                )
                .child(mono_hairline_h())
                // Matrix ID row + Copy MXID button
                .child(
                    div()
                        .px(px(spacing::SPACE_4))
                        .py(px(spacing::SPACE_3))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_1))
                        .child(mono_section_overline("Matrix ID"))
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
                                        .truncate()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                        .child(SharedString::from(profile.user_id.clone())),
                                )
                                .child(
                                    mono_ghost_button("user-profile-copy-mxid", copy_label)
                                        .flex_shrink_0()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                mxid_for_copy.clone(),
                                            ));
                                            if let Some(ref mut target) = this.user_profile_target {
                                                target.mxid_copied = true;
                                            }
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
                .child(mono_hairline_h())
                // Room Role & Encryption Verification Status
                .child(
                    div()
                        .px(px(spacing::SPACE_4))
                        .py(px(spacing::SPACE_3))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(spacing::SPACE_2))
                                .child(mono_section_overline("Encryption & Verification"))
                                .child(
                                    div()
                                        .px(px(spacing::SPACE_1))
                                        .bg(mono_rgb(palette::BG_BASE))
                                        .border_1()
                                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                        .child(SharedString::from(
                                            profile.verification_status_tag.clone(),
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(SharedString::from(format!(
                                    "Role: {} · {room_enc_label}",
                                    profile.room_role
                                ))),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_UI_SANS)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child(SharedString::from(profile.verification_detail.clone())),
                        ),
                )
                .child(mono_hairline_h())
                // Quick Actions Footer
                .child(
                    div()
                        .px(px(spacing::SPACE_4))
                        .py(px(spacing::SPACE_3))
                        .bg(mono_rgb(palette::BG_VOID))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            mono_cta_button(
                                "user-profile-start-verify",
                                "Start Verification",
                                can_verify,
                            )
                            .when(can_verify, |btn| {
                                btn.on_click(cx.listener(move |this, _, window, cx| {
                                    this.start_verification_for_user(
                                        user_for_verify.clone(),
                                        window,
                                        cx,
                                    );
                                }))
                            }),
                        )
                        .child(
                            mono_ghost_button("user-profile-close-btn", "Close").on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.close_user_profile(window, cx);
                                }),
                            ),
                        ),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use ratrix_core::{AppState, AuthState, E2eeBannerState, RoomItem, RoomKind, SessionMeta};

    use super::UserProfileTarget;

    #[test]
    fn user_profile_target_resolves_self_and_dm_peer_context() {
        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(SessionMeta {
            homeserver_url: "https://matrix-client.matrix.org".to_owned(),
            user_id: "@alice_demo:example.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        });
        state.e2ee = E2eeBannerState::Verified;
        state.active_room_id = "!dm:matrix.org".to_owned();
        std::sync::Arc::make_mut(&mut state.rooms).push(RoomItem {
            id: "!dm:matrix.org".to_owned(),
            space_id: "dm".to_owned(),
            name: "Sam".to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_direct: true,
            dm_peer_mxid: Some("@sam_demo:example.org".to_owned()),
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
        });

        let peer = UserProfileTarget::from_state(&state, "@sam_demo:example.org".to_owned(), None);
        assert_eq!(peer.display_name, "Sam");
        assert_eq!(peer.room_role, "Direct Message Peer");
        assert!(!peer.is_self);
        assert!(peer.is_room_encrypted);
        assert_eq!(peer.verification_status_tag, "E2EE ACTIVE");

        let peer_from_localpart = UserProfileTarget::from_state(
            &state,
            "@sam_demo:example.org".to_owned(),
            Some("sam_demo".to_owned()),
        );
        assert_eq!(peer_from_localpart.display_name, "Sam");

        let me = UserProfileTarget::from_state(
            &state,
            "@alice_demo:example.org".to_owned(),
            Some("Alice".to_owned()),
        );
        assert_eq!(me.display_name, "Alice");
        assert!(me.is_self);
        assert_eq!(me.verification_status_tag, "VERIFIED");
    }
}
