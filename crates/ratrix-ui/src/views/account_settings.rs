//! Settings → Account sections: Profile Editor, Active Sessions/Devices, and Ignored Users.

use gpui::{
    div, prelude::*, px, AnyElement, App, Context, Entity, FontWeight, SharedString, Window,
};
use ratrix_core::{
    validate_matrix_user_id, AccountDeviceItem, AccountProfileSnapshot, CoreCommand,
    RoomNotificationMode, SecretString,
};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    components::{
        avatar_converter::{render_avatar_converter_panel, AvatarConverterState, AvatarTarget},
        text_input::MonoTextInput,
    },
    layouts::shared::render_avatar_or_monogram,
    shell::RatrixShell,
    style::{
        mono_cta_button, mono_framed_action_button, mono_ghost_button, mono_rgb,
        mono_section_overline,
    },
    timeline_state::{civil_from_days, derive_monogram_initials},
};

/// Short uppercase monochrome label for [`RoomNotificationMode`] (used in compact context menus).
#[inline]
pub const fn format_room_notification_mode_short(mode: RoomNotificationMode) -> &'static str {
    match mode {
        RoomNotificationMode::All => "ALL",
        RoomNotificationMode::MentionsOnly => "MENTIONS",
        RoomNotificationMode::Muted => "MUTED",
    }
}

/// Descriptive uppercase monochrome label for [`RoomNotificationMode`] (used in Room Settings).
#[inline]
pub const fn format_room_notification_mode_long(mode: RoomNotificationMode) -> &'static str {
    match mode {
        RoomNotificationMode::All => "ALL MESSAGES",
        RoomNotificationMode::MentionsOnly => "MENTIONS ONLY",
        RoomNotificationMode::Muted => "MUTED",
    }
}

/// Formats an optional `last_seen_ts_ms` into `"Last seen YYYY-MM-DD HH:MM UTC"` or `"Never seen"`.
pub fn format_device_last_seen_utc(ts_ms: Option<i64>) -> String {
    let Some(ms) = ts_ms else {
        return "Never seen".to_owned();
    };
    if ms <= 0 {
        return "Never seen".to_owned();
    }
    let secs = ms / 1000;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hours = rem / 3_600;
    let mins = (rem % 3_600) / 60;
    let (year, month, day) = civil_from_days(days);
    format!("Last seen {year:04}-{month:02}-{day:02} {hours:02}:{mins:02} UTC")
}

/// Validates and normalizes an MXID for ignoring, rejecting malformed, self, or already-ignored IDs.
pub fn validate_ignore_user_input(
    raw: &str,
    own_user_id: Option<&str>,
    already_ignored: &[String],
) -> Result<String, String> {
    let normalized = validate_matrix_user_id(raw)?;
    if own_user_id == Some(normalized.as_str()) {
        return Err("You cannot ignore your own Matrix account.".to_owned());
    }
    if already_ignored.iter().any(|u| u == &normalized) {
        return Err("User is already ignored.".to_owned());
    }
    Ok(normalized)
}

/// Pure verification action eligibility for an [`AccountDeviceItem`] row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceVerifyAction {
    VerifyOtherDevice { device_id: String },
    VerifyCurrentSession,
}

impl DeviceVerifyAction {
    #[inline]
    pub const fn button_label(&self) -> &'static str {
        match self {
            Self::VerifyOtherDevice { .. } => "[VERIFY]",
            Self::VerifyCurrentSession => "[VERIFY THIS SESSION]",
        }
    }

    pub fn into_command(self, own_user_id: &str) -> Option<CoreCommand> {
        let user_id = own_user_id.trim();
        if user_id.is_empty() {
            return None;
        }
        let device_id = match self {
            Self::VerifyOtherDevice { device_id } => device_id,
            Self::VerifyCurrentSession => String::new(),
        };
        Some(CoreCommand::RequestDeviceVerification {
            user_id: user_id.to_owned(),
            device_id,
        })
    }
}

/// Returns the verification action for `device`, or `None` if already verified or invalid.
pub fn device_verify_action(device: &AccountDeviceItem) -> Option<DeviceVerifyAction> {
    let trimmed_id = device.device_id.trim();
    if device.is_verified || trimmed_id.is_empty() {
        return None;
    }
    if device.is_current {
        Some(DeviceVerifyAction::VerifyCurrentSession)
    } else {
        Some(DeviceVerifyAction::VerifyOtherDevice {
            device_id: trimmed_id.to_owned(),
        })
    }
}

/// Pure form, hydration, and validation state for the Account Profile editor.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AccountProfileFormState {
    pub hydrated: bool,
    pub initial_display_name: String,
    pub display_name_dirty: bool,
    pub display_name_error: Option<String>,
    pub display_name_notice: Option<String>,
    pub avatar_notice: Option<String>,
}

impl AccountProfileFormState {
    /// Hydrates the display name from an arriving [`AccountProfileSnapshot`] on first arrival
    /// or when the user has no unsaved edits (`!display_name_dirty`).
    pub fn hydrate_from_profile(&mut self, profile: &AccountProfileSnapshot) -> Option<String> {
        if !self.hydrated || !self.display_name_dirty {
            self.hydrated = true;
            self.initial_display_name = profile.display_name.trim().to_owned();
            Some(self.initial_display_name.clone())
        } else {
            None
        }
    }

    /// Marks the display name input as user-edited and clears stale errors/notices.
    pub fn on_display_name_changed(&mut self) {
        self.display_name_dirty = true;
        self.display_name_error = None;
        self.display_name_notice = None;
    }

    /// Validates the trimmed display name and produces `CoreCommand::UpdateOwnDisplayName`.
    pub fn prepare_save_display_name(&mut self, raw: &str) -> Result<CoreCommand, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            let err = "Display name cannot be empty.".to_owned();
            self.display_name_error = Some(err.clone());
            self.display_name_notice = None;
            return Err(err);
        }
        self.initial_display_name = trimmed.to_owned();
        self.display_name_dirty = false;
        self.display_name_error = None;
        self.display_name_notice = Some("Display name update sent.".to_owned());
        Ok(CoreCommand::UpdateOwnDisplayName {
            display_name: trimmed.to_owned(),
        })
    }

    /// Resets all profile form flags, notices, and errors.
    pub fn reset(&mut self) {
        self.hydrated = false;
        self.initial_display_name.clear();
        self.display_name_dirty = false;
        self.display_name_error = None;
        self.display_name_notice = None;
        self.avatar_notice = None;
    }
}

/// Pure two-step confirmation state for revoking an active Matrix session/device.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DeviceRevokeState {
    pub pending_device_id: Option<String>,
    pub error: Option<String>,
}

impl DeviceRevokeState {
    #[inline]
    pub fn is_armed(&self) -> bool {
        self.pending_device_id.is_some()
    }

    #[inline]
    pub fn is_armed_for(&self, device_id: &str) -> bool {
        self.pending_device_id.as_deref() == Some(device_id)
    }

    /// Arms two-step revocation for `device`, refusing if `device.is_current` is true.
    pub fn arm(&mut self, device: &AccountDeviceItem) -> Result<(), String> {
        if device.is_current {
            let err = "Cannot revoke the current session. Use Log Out instead.".to_owned();
            self.error = Some(err.clone());
            return Err(err);
        }
        if device.device_id.trim().is_empty() {
            let err = "Invalid device ID.".to_owned();
            self.error = Some(err.clone());
            return Err(err);
        }
        self.pending_device_id = Some(device.device_id.clone());
        self.error = None;
        Ok(())
    }

    /// Cancels any armed device revocation.
    pub fn cancel(&mut self) {
        self.pending_device_id = None;
        self.error = None;
    }

    /// Resets all device revocation state.
    pub fn reset(&mut self) {
        self.cancel();
    }

    /// Consumes the armed device ID and constructs `CoreCommand::DeleteAccountDevice`
    /// with an optional [`SecretString`] password.
    pub fn confirm_command(&mut self, raw_password: &str) -> Result<CoreCommand, String> {
        let Some(device_id) = self.pending_device_id.take() else {
            let err = "No session selected for revocation.".to_owned();
            self.error = Some(err.clone());
            return Err(err);
        };
        self.error = None;
        let password = (!raw_password.is_empty()).then(|| SecretString::new(raw_password));
        Ok(CoreCommand::DeleteAccountDevice {
            device_id,
            password,
        })
    }
}

/// Interactive GPUI state for the Settings → Account sections (Profile, Devices, Ignored Users).
pub struct AccountSettingsState {
    pub profile: AccountProfileFormState,
    pub avatar_converter: AvatarConverterState,
    pub device_revoke: DeviceRevokeState,
    pub ignore_user_error: Option<String>,
    pub ignore_user_notice: Option<String>,
    pub display_name_input: Entity<MonoTextInput>,
    pub revoke_password_input: Entity<MonoTextInput>,
    pub ignore_user_input: Entity<MonoTextInput>,
}

impl AccountSettingsState {
    pub fn new(cx: &mut Context<RatrixShell>) -> Self {
        Self {
            profile: AccountProfileFormState::default(),
            avatar_converter: AvatarConverterState::new(),
            device_revoke: DeviceRevokeState::default(),
            ignore_user_error: None,
            ignore_user_notice: None,
            display_name_input: cx.new(|cx| MonoTextInput::new("Display name", false, false, cx)),
            revoke_password_input: cx.new(|cx| {
                MonoTextInput::new("Account password (if required by server)", true, true, cx)
            }),
            ignore_user_input: cx.new(|cx| MonoTextInput::new("@user:matrix.org", false, true, cx)),
        }
    }

    /// Hydrates `display_name_input` when appropriate without clobbering dirty edits.
    pub fn hydrate_from_profile(
        &mut self,
        profile: &AccountProfileSnapshot,
        cx: &mut Context<RatrixShell>,
    ) {
        if let Some(name) = self.profile.hydrate_from_profile(profile) {
            self.display_name_input
                .update(cx, |inp, cx| inp.set_text(name, cx));
        }
    }

    /// Clears and zeroizes the masked UIAA device-revoke password input.
    pub fn clear_revoke_password(&mut self, cx: &mut App) {
        self.revoke_password_input
            .update(cx, |inp, cx| inp.clear(cx));
    }

    /// Cancels pending device revocation and zeroizes the masked password input.
    pub fn cancel_device_revoke(&mut self, cx: &mut App) {
        self.device_revoke.cancel();
        self.clear_revoke_password(cx);
    }

    /// Resets all Account Settings form state and clears/zeroizes all inputs.
    pub fn reset(&mut self, cx: &mut App) {
        self.reset_with_window(None, cx);
    }

    /// Resets all Account Settings form state, freeing any converter GPU preview handles.
    pub fn reset_with_window(&mut self, window: Option<&mut Window>, cx: &mut App) {
        self.profile.reset();
        self.avatar_converter.clear(window, cx);
        self.device_revoke.reset();
        self.ignore_user_error = None;
        self.ignore_user_notice = None;
        self.display_name_input.update(cx, |inp, cx| inp.clear(cx));
        self.revoke_password_input
            .update(cx, |inp, cx| inp.clear(cx));
        self.ignore_user_input.update(cx, |inp, cx| inp.clear(cx));
    }
}

/// Renders Settings → Account Section A: Profile (Avatar + Display Name).
pub fn render_account_profile_section(
    shell: &mut RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let Some(meta) = shell.state().auth.session().cloned() else {
        return div().into_any_element();
    };
    let profile = shell.state().account_profile.clone();
    let initial_display_name = shell
        .account_settings_form
        .profile
        .initial_display_name
        .clone();
    let avatar_notice = shell.account_settings_form.profile.avatar_notice.clone();
    let display_name_error = shell
        .account_settings_form
        .profile
        .display_name_error
        .clone();
    let display_name_notice = shell
        .account_settings_form
        .profile
        .display_name_notice
        .clone();
    let display_name_input = shell.account_settings_form.display_name_input.clone();

    let display_name = profile
        .as_ref()
        .map(|p| p.display_name.as_str())
        .filter(|n| !n.trim().is_empty())
        .or_else(|| {
            (!initial_display_name.trim().is_empty()).then_some(initial_display_name.as_str())
        })
        .unwrap_or(meta.user_id.as_str())
        .to_owned();
    let avatar_url = profile.as_ref().and_then(|p| p.avatar_url.clone());
    let avatar_subtitle = if let Some(ref url) = avatar_url {
        format!("Avatar: {url}")
    } else {
        "PNG, JPEG, GIF, WebP, BMP, ICO, TGA, PNM, QOI, or SVG".to_owned()
    };
    let monogram = derive_monogram_initials(&display_name);
    let avatar_el = render_avatar_or_monogram(
        shell,
        SharedString::from("account-settings-avatar-img"),
        avatar_url.as_deref(),
        &monogram,
        40.0,
    );
    let converter_panel = render_avatar_converter_panel(
        AvatarTarget::Account,
        &shell.account_settings_form.avatar_converter,
        true,
        false,
        cx,
    );

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_2))
        .child(mono_section_overline("ACCOUNT PROFILE"))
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
                        .child(avatar_el)
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_MICRO))
                                .child(
                                    div()
                                        .font_family(typography::FONT_UI_SANS)
                                        .text_size(px(typography::TEXT_SM))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .truncate()
                                        .child(SharedString::from(display_name)),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                        .truncate()
                                        .child(SharedString::from(meta.user_id.clone())),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .truncate()
                                        .child(SharedString::from(avatar_subtitle)),
                                ),
                        ),
                )
                .child(
                    mono_framed_action_button("account-change-avatar-btn", "[CHANGE AVATAR]")
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.pick_own_avatar(cx);
                        })),
                ),
        )
        .when_some(converter_panel, |col, panel| col.child(panel))
        .when_some(avatar_notice, |col, notice| {
            col.child(render_inline_status_banner(notice, false))
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .child(div().flex_1().min_w_0().child(display_name_input))
                .child(
                    mono_cta_button("account-save-display-name-btn", "[SAVE DISPLAY NAME]", true)
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.submit_own_display_name(cx);
                        })),
                ),
        )
        .when_some(display_name_error, |col, err| {
            col.child(render_inline_status_banner(err, true))
        })
        .when_some(display_name_notice, |col, notice| {
            col.child(render_inline_status_banner(notice, false))
        })
        .into_any_element()
}

/// Renders Settings → Account Section B: Active Sessions / Devices Manager.
pub fn render_account_devices_section(
    shell: &RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state();
    let devices = &state.account_devices;
    let is_loading = state.loading_account_devices;
    let own_user_id = state.auth.user_id().unwrap_or("");
    let form = &shell.account_settings_form;
    let header = format!("ACTIVE SESSIONS ({})", devices.len());

    let mut device_rows: Vec<AnyElement> = Vec::with_capacity(devices.len());
    for (idx, device) in devices.iter().enumerate() {
        let name = device
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Unnamed session");
        let last_seen = format_device_last_seen_utc(device.last_seen_ts_ms);
        let meta_line = match device
            .last_seen_ip
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(ip) => format!("{ip} · {last_seen}"),
            None => last_seen,
        };
        let is_armed = form.device_revoke.is_armed_for(&device.device_id);
        let device_for_arm = device.clone();
        let verify_trigger = device_verify_action(device).and_then(|action| {
            let label = action.button_label();
            action.into_command(own_user_id).map(|cmd| (label, cmd))
        });

        device_rows.push(
            div()
                .id(SharedString::from(format!(
                    "account-device-row-{idx}-{}",
                    device.device_id
                )))
                .p(px(spacing::SPACE_2))
                .bg(mono_rgb(palette::BG_BASE))
                .border_1()
                .border_color(mono_rgb(if is_armed {
                    palette::BORDER_BRIGHT
                } else {
                    palette::BORDER_SUBTLE
                }))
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
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_MICRO))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .flex_wrap()
                                        .gap(px(spacing::SPACE_1))
                                        .child(
                                            div()
                                                .font_family(typography::FONT_UI_SANS)
                                                .text_size(px(typography::TEXT_SM))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(mono_rgb(palette::PURE_WHITE))
                                                .child(SharedString::from(name.to_owned())),
                                        )
                                        .child(
                                            div()
                                                .font_family(typography::FONT_TABULAR_MONO)
                                                .text_size(px(typography::TEXT_2XS))
                                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                                .child(SharedString::from(
                                                    device.device_id.clone(),
                                                )),
                                        )
                                        .when(device.is_current, |row| {
                                            row.child(render_device_badge("[CURRENT]", true))
                                        })
                                        .child(render_device_badge(
                                            if device.is_verified {
                                                "[VERIFIED]"
                                            } else {
                                                "[UNVERIFIED]"
                                            },
                                            false,
                                        )),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .truncate()
                                        .child(SharedString::from(meta_line)),
                                ),
                        )
                        .when(verify_trigger.is_some() || !device.is_current, |row| {
                            row.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(spacing::SPACE_1))
                                    .flex_shrink_0()
                                    .when_some(verify_trigger, |actions, (label, cmd)| {
                                        actions.child(
                                            mono_framed_action_button(
                                                SharedString::from(format!(
                                                    "account-device-verify-btn-{idx}"
                                                )),
                                                label,
                                            )
                                            .on_click(
                                                cx.listener(move |this, _, window, cx| {
                                                    this.request_device_verification_and_open_modal(
                                                    cmd.clone(),
                                                    window,
                                                    cx,
                                                );
                                                }),
                                            ),
                                        )
                                    })
                                    .when(!device.is_current, |actions| {
                                        actions.child(
                                            mono_ghost_button(
                                                SharedString::from(format!(
                                                    "account-device-revoke-btn-{idx}"
                                                )),
                                                "[REVOKE]",
                                            )
                                            .on_click(
                                                cx.listener(move |this, _, window, cx| {
                                                    this.arm_device_revoke(
                                                        device_for_arm.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                }),
                                            ),
                                        )
                                    }),
                            )
                        }),
                )
                .when(is_armed, |card| {
                    card.child(
                        div()
                            .pl(px(spacing::SPACE_3))
                            .pr(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_2))
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .border_l_2()
                            .border_color(mono_rgb(palette::BORDER_BRIGHT))
                            .flex()
                            .flex_col()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                    .child(SharedString::from(format!(
                                        "Revoke session {}?",
                                        device.device_id
                                    ))),
                            )
                            .child(form.revoke_password_input.clone())
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_end()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        mono_ghost_button(
                                            "account-device-revoke-cancel-btn",
                                            "[CANCEL]",
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.cancel_device_revoke(cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        mono_cta_button(
                                            "account-device-revoke-confirm-btn",
                                            "[CONFIRM REVOKE]",
                                            true,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.confirm_device_revoke(cx);
                                            }),
                                        ),
                                    ),
                            ),
                    )
                })
                .into_any_element(),
        );
    }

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
                .child(mono_section_overline(header))
                .child(
                    mono_ghost_button("account-devices-refresh-btn", "↻").on_click(cx.listener(
                        |this, _, _, _| {
                            this.dispatch(CoreCommand::FetchAccountDevices);
                        },
                    )),
                ),
        )
        .when_some(form.device_revoke.error.clone(), |col, err| {
            col.child(render_inline_status_banner(err, true))
        })
        .when(is_loading && devices.is_empty(), |col| {
            col.child(
                div()
                    .py(px(spacing::SPACE_2))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child("Loading active sessions..."),
            )
        })
        .when(!is_loading && devices.is_empty(), |col| {
            col.child(
                div()
                    .py(px(spacing::SPACE_2))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child("No active sessions reported."),
            )
        })
        .children(device_rows)
        .into_any_element()
}

/// Renders Settings → Account Section C: Ignored / Blocked Users.
pub fn render_ignored_users_section(
    shell: &RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state();
    let ignored = &state.ignored_users;
    let form = &shell.account_settings_form;
    let header = format!("IGNORED USERS ({})", ignored.len());

    let mut rows: Vec<AnyElement> = Vec::with_capacity(ignored.len());
    for (idx, user_id) in ignored.iter().enumerate() {
        let user_for_unignore = user_id.clone();
        rows.push(
            div()
                .id(SharedString::from(format!("account-ignored-row-{idx}")))
                .px(px(spacing::SPACE_2))
                .py(px(spacing::SPACE_1))
                .bg(mono_rgb(palette::BG_BASE))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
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
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .child(SharedString::from(user_id.clone())),
                )
                .child(
                    mono_ghost_button(
                        SharedString::from(format!("account-unignore-btn-{idx}")),
                        "[UNIGNORE]",
                    )
                    .flex_shrink_0()
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.dispatch(CoreCommand::UnignoreUser {
                            user_id: user_for_unignore.clone(),
                        });
                    })),
                )
                .into_any_element(),
        );
    }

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
                .child(mono_section_overline(header))
                .child(
                    mono_ghost_button("account-ignored-refresh-btn", "↻").on_click(cx.listener(
                        |this, _, _, _| {
                            this.dispatch(CoreCommand::FetchIgnoredUsers);
                        },
                    )),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(form.ignore_user_input.clone()),
                )
                .child(
                    mono_cta_button("account-ignore-user-btn", "[IGNORE USER]", true)
                        .flex_shrink_0()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.submit_ignore_user(cx);
                        })),
                ),
        )
        .when_some(form.ignore_user_error.clone(), |col, err| {
            col.child(render_inline_status_banner(err, true))
        })
        .when_some(form.ignore_user_notice.clone(), |col, notice| {
            col.child(render_inline_status_banner(notice, false))
        })
        .when(ignored.is_empty(), |col| {
            col.child(
                div()
                    .py(px(spacing::SPACE_2))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child("No ignored users."),
            )
        })
        .children(rows)
        .into_any_element()
}

fn render_device_badge(label: &'static str, inverted: bool) -> AnyElement {
    div()
        .px(px(spacing::SPACE_1))
        .bg(mono_rgb(if inverted {
            palette::PURE_WHITE
        } else {
            palette::BG_ELEVATED
        }))
        .border_1()
        .border_color(mono_rgb(if inverted {
            palette::PURE_WHITE
        } else {
            palette::BORDER_SUBTLE
        }))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_2XS))
        .font_weight(FontWeight::BOLD)
        .text_color(mono_rgb(if inverted {
            palette::INVERT_FG
        } else {
            palette::TEXT_SECONDARY
        }))
        .child(label)
        .into_any_element()
}

fn render_inline_status_banner(message: String, is_error: bool) -> AnyElement {
    div()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .bg(mono_rgb(palette::BG_BASE))
        .border_l_2()
        .border_color(mono_rgb(if is_error {
            palette::BORDER_BRIGHT
        } else {
            palette::BORDER_STRONG
        }))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_2XS))
        .text_color(mono_rgb(if is_error {
            palette::PURE_WHITE
        } else {
            palette::TEXT_SECONDARY
        }))
        .child(SharedString::from(message))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_profile(name: &str) -> AccountProfileSnapshot {
        AccountProfileSnapshot {
            user_id: "@alice:example.org".to_owned(),
            display_name: name.to_owned(),
            avatar_url: Some("mxc://example.org/avatar1".to_owned()),
        }
    }

    fn sample_device(device_id: &str, is_current: bool) -> AccountDeviceItem {
        AccountDeviceItem {
            device_id: device_id.to_owned(),
            display_name: Some("Ratrix Linux".to_owned()),
            last_seen_ip: Some("127.0.0.1".to_owned()),
            last_seen_ts_ms: Some(1_796_649_300_000),
            is_current,
            is_verified: true,
        }
    }

    #[test]
    fn account_profile_form_hydrates_preserves_dirty_edits_and_rejects_blank() {
        let mut form = AccountProfileFormState::default();

        // First hydration populates cleanly.
        assert_eq!(
            form.hydrate_from_profile(&sample_profile("  Alice  ")),
            Some("Alice".to_owned())
        );
        assert!(form.hydrated);
        assert_eq!(form.initial_display_name, "Alice");

        // Dirty edit is preserved when another snapshot arrives.
        form.on_display_name_changed();
        assert!(form.display_name_dirty);
        assert_eq!(
            form.hydrate_from_profile(&sample_profile("Server Name")),
            None
        );

        // Blank display name is rejected.
        let err = form.prepare_save_display_name("   ").unwrap_err();
        assert!(err.contains("empty"));
        assert!(form.display_name_error.is_some());

        // Valid display name trims, clears dirty flag, and emits CoreCommand.
        let cmd = form.prepare_save_display_name("  Alice Prime  ").unwrap();
        assert_eq!(
            cmd,
            CoreCommand::UpdateOwnDisplayName {
                display_name: "Alice Prime".to_owned(),
            }
        );
        assert!(!form.display_name_dirty);
        assert!(form.display_name_error.is_none());
        assert!(form.display_name_notice.is_some());

        // Reset clears everything.
        form.reset();
        assert_eq!(form, AccountProfileFormState::default());
    }

    #[test]
    fn device_revoke_state_guards_current_device_and_handles_arm_cancel_confirm() {
        let mut revoke = DeviceRevokeState::default();

        // Refuses to arm on current device.
        let current = sample_device("DEV_CUR", true);
        let err = revoke.arm(&current).unwrap_err();
        assert!(err.contains("current session"));
        assert!(!revoke.is_armed());

        // Arms on non-current device.
        let other = sample_device("DEV_OLD", false);
        revoke.arm(&other).unwrap();
        assert!(revoke.is_armed());
        assert!(revoke.is_armed_for("DEV_OLD"));
        assert!(!revoke.is_armed_for("DEV_CUR"));

        // Cancel clears pending state.
        revoke.cancel();
        assert!(!revoke.is_armed());

        // Re-arm and confirm with blank password -> None.
        revoke.arm(&other).unwrap();
        let cmd_no_pw = revoke.confirm_command("").unwrap();
        assert_eq!(
            cmd_no_pw,
            CoreCommand::DeleteAccountDevice {
                device_id: "DEV_OLD".to_owned(),
                password: None,
            }
        );
        assert!(!revoke.is_armed());

        // Re-arm and confirm with non-empty password -> Some(SecretString).
        revoke.arm(&other).unwrap();
        let cmd_with_pw = revoke.confirm_command("hunter2").unwrap();
        assert_eq!(
            cmd_with_pw,
            CoreCommand::DeleteAccountDevice {
                device_id: "DEV_OLD".to_owned(),
                password: Some(SecretString::new("hunter2")),
            }
        );
    }

    #[test]
    fn format_device_last_seen_utc_formats_valid_and_missing_timestamps() {
        assert_eq!(format_device_last_seen_utc(None), "Never seen");
        assert_eq!(format_device_last_seen_utc(Some(0)), "Never seen");
        assert_eq!(format_device_last_seen_utc(Some(-500)), "Never seen");
        // 2026-12-07 13:15:00 UTC -> days=20794, 13*3600+15*60 = 47700
        let ts_ms = (20_794_i64 * 86_400 + 47_700) * 1000;
        assert_eq!(
            format_device_last_seen_utc(Some(ts_ms)),
            "Last seen 2026-12-07 13:15 UTC"
        );
    }

    #[test]
    fn validate_ignore_user_input_validates_trims_and_rejects_self_or_duplicate() {
        let already = vec!["@mallory:example.org".to_owned()];

        // Valid MXID trims whitespace.
        assert_eq!(
            validate_ignore_user_input(
                "  @bob:example.org  ",
                Some("@alice:example.org"),
                &already
            ),
            Ok("@bob:example.org".to_owned())
        );

        // Malformed MXID rejected.
        assert!(
            validate_ignore_user_input("not-an-mxid", Some("@alice:example.org"), &already)
                .is_err()
        );

        // Self-ignore rejected.
        let self_err =
            validate_ignore_user_input("@alice:example.org", Some("@alice:example.org"), &already)
                .unwrap_err();
        assert!(self_err.contains("own"));

        // Duplicate ignore rejected.
        let dup_err = validate_ignore_user_input(
            "@mallory:example.org",
            Some("@alice:example.org"),
            &already,
        )
        .unwrap_err();
        assert!(dup_err.contains("already"));
    }

    #[test]
    fn notification_mode_label_helpers_cover_all_variants() {
        assert_eq!(
            format_room_notification_mode_short(RoomNotificationMode::All),
            "ALL"
        );
        assert_eq!(
            format_room_notification_mode_short(RoomNotificationMode::MentionsOnly),
            "MENTIONS"
        );
        assert_eq!(
            format_room_notification_mode_short(RoomNotificationMode::Muted),
            "MUTED"
        );

        assert_eq!(
            format_room_notification_mode_long(RoomNotificationMode::All),
            "ALL MESSAGES"
        );
        assert_eq!(
            format_room_notification_mode_long(RoomNotificationMode::MentionsOnly),
            "MENTIONS ONLY"
        );
        assert_eq!(
            format_room_notification_mode_long(RoomNotificationMode::Muted),
            "MUTED"
        );
    }

    #[test]
    fn device_verify_action_eligibility_and_command_generation() {
        let mut verified_other = sample_device("DEV_VER", false);
        verified_other.is_verified = true;
        assert_eq!(device_verify_action(&verified_other), None);

        let mut verified_current = sample_device("DEV_CURR_VER", true);
        verified_current.is_verified = true;
        assert_eq!(device_verify_action(&verified_current), None);

        let mut blank_id = sample_device("   ", false);
        blank_id.is_verified = false;
        assert_eq!(device_verify_action(&blank_id), None);

        let mut unverified_other = sample_device("DEV_OTHER", false);
        unverified_other.is_verified = false;
        let action_other = device_verify_action(&unverified_other).expect("eligible");
        assert_eq!(
            action_other,
            DeviceVerifyAction::VerifyOtherDevice {
                device_id: "DEV_OTHER".to_owned(),
            }
        );
        assert_eq!(action_other.button_label(), "[VERIFY]");
        assert_eq!(
            action_other.clone().into_command("  "),
            None,
            "empty user_id must not produce command"
        );
        assert_eq!(
            action_other.into_command("@alice:example.org"),
            Some(CoreCommand::RequestDeviceVerification {
                user_id: "@alice:example.org".to_owned(),
                device_id: "DEV_OTHER".to_owned(),
            })
        );

        let mut unverified_current = sample_device("DEV_CURR", true);
        unverified_current.is_verified = false;
        let action_curr = device_verify_action(&unverified_current).expect("eligible");
        assert_eq!(action_curr, DeviceVerifyAction::VerifyCurrentSession);
        assert_eq!(action_curr.button_label(), "[VERIFY THIS SESSION]");
        assert_eq!(
            action_curr.into_command("@alice:example.org"),
            Some(CoreCommand::RequestDeviceVerification {
                user_id: "@alice:example.org".to_owned(),
                device_id: String::new(),
            })
        );
    }
}
