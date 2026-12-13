//! Monochrome Login Screen & startup encrypted session restore view (`SPEC.md` §4.1).

use std::{fmt, path::PathBuf, sync::Arc};

use gpui::{
    div, prelude::*, px, AnyElement, App, ClipboardItem, Context, Entity, Focusable, FontWeight,
    SharedString, Window,
};
use ratrix_core::{AuthState, CoreCommand, SecretString};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    components::text_input::{InputEvent, MonoTextInput},
    shell::RatrixShell,
    style::{mono_cta_button, mono_ghost_button, mono_rgb, mono_section_overline},
};

/// Startup session persistence metadata injected by `crates/ratrix` into `ratrix-ui`.
#[derive(Clone)]
pub struct SessionBootstrapInfo {
    pub store_dir: PathBuf,
    pub has_saved_session: bool,
    pub keyring_available: bool,
    pub default_homeserver: String,
    pub resolve_or_create_passphrase: Arc<dyn Fn() -> Result<String, String> + Send + Sync>,
    pub clear_saved_passphrase: Arc<dyn Fn() + Send + Sync>,
}

impl Default for SessionBootstrapInfo {
    fn default() -> Self {
        Self {
            store_dir: PathBuf::from("./ratrix-session"),
            has_saved_session: false,
            keyring_available: false,
            default_homeserver: "https://matrix.org".to_owned(),
            resolve_or_create_passphrase: Arc::new(|| {
                Err("No OS keyring configured in standalone UI mode".to_owned())
            }),
            clear_saved_passphrase: Arc::new(|| {}),
        }
    }
}

/// Monochrome authentication flow selector in Login View.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginAuthMode {
    AutoOAuth,
    Password,
}

impl LoginAuthMode {
    pub fn default_for_homeserver(homeserver: &str) -> Self {
        let trimmed = homeserver.trim();
        if trimmed.starts_with("http://localhost")
            || trimmed.starts_with("http://127.0.0.1")
            || trimmed.starts_with("localhost")
        {
            Self::Password
        } else {
            Self::AutoOAuth
        }
    }
}

/// Validated login submission fields ready for `CoreCommand::Login`.
#[derive(Clone, PartialEq, Eq)]
pub struct ValidatedLogin {
    pub homeserver_url: String,
    pub username: String,
    pub password: SecretString,
    pub store_passphrase: Option<SecretString>,
}

impl fmt::Debug for ValidatedLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ValidatedLogin")
            .field("homeserver_url", &self.homeserver_url)
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field(
                "store_passphrase",
                &self.store_passphrase.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// Validates a bare Matrix domain (`matrix.org`) or explicit URL (`https://...` / `http://localhost:...`).
pub fn validate_homeserver_input(homeserver_input: &str) -> Result<String, String> {
    let hs = homeserver_input.trim().trim_end_matches('/').to_owned();
    if hs.is_empty() {
        return Err("Homeserver domain or URL is required (e.g. matrix.org).".to_owned());
    }
    if hs.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("Homeserver address must not contain whitespace.".to_owned());
    }
    if hs.contains("://") {
        let after_scheme = hs
            .strip_prefix("https://")
            .or_else(|| hs.strip_prefix("http://"))
            .ok_or_else(|| "Homeserver URL must start with http:// or https://.".to_owned())?;
        if after_scheme.is_empty() || after_scheme.starts_with('/') {
            return Err("Homeserver URL must include a valid host.".to_owned());
        }
        return Ok(hs);
    }
    let host_part = hs.split('/').next().unwrap_or("");
    let host_only = host_part.split(':').next().unwrap_or("");
    if host_only.is_empty()
        || host_only.starts_with('.')
        || (!host_only.contains('.') && host_only != "localhost")
    {
        return Err(
            "Enter a valid Matrix server domain (e.g. matrix.org) or http(s):// URL.".to_owned(),
        );
    }
    Ok(hs)
}

/// Pure deterministic validator for Login Screen password form fields.
pub fn validate_login_form(
    homeserver_url: &str,
    username: &str,
    password: &str,
    store_passphrase_opt: Option<&str>,
) -> Result<ValidatedLogin, String> {
    let hs = validate_homeserver_input(homeserver_url)?;

    let user = username.trim().to_owned();
    if user.is_empty() {
        return Err("Matrix username or MXID is required.".to_owned());
    }

    if password.is_empty() {
        return Err("Password is required.".to_owned());
    }

    let store_passphrase = match store_passphrase_opt {
        Some(raw) => {
            if raw.is_empty() {
                return Err(
                    "Store passphrase is required when the OS keyring is unavailable.".to_owned(),
                );
            }
            Some(SecretString::new(raw))
        }
        None => None,
    };

    Ok(ValidatedLogin {
        homeserver_url: hs,
        username: user,
        password: SecretString::new(password),
        store_passphrase,
    })
}

/// GPUI entity state for the monochrome login screen.
pub struct LoginFormState {
    pub homeserver_input: Entity<MonoTextInput>,
    pub username_input: Entity<MonoTextInput>,
    pub password_input: Entity<MonoTextInput>,
    pub store_passphrase_input: Entity<MonoTextInput>,
    pub auth_mode: LoginAuthMode,
    pub show_password: bool,
    pub validation_error: Option<String>,
    pub pending_keyring_lookup: bool,
    pub bootstrap: SessionBootstrapInfo,
}

impl LoginFormState {
    pub fn new(bootstrap: SessionBootstrapInfo, cx: &mut Context<RatrixShell>) -> Self {
        let hs_default = bootstrap.default_homeserver.clone();
        let auth_mode = LoginAuthMode::default_for_homeserver(&hs_default);
        let homeserver_input = cx.new(|cx| {
            MonoTextInput::with_initial_text(
                hs_default,
                "matrix.org or https://matrix.org",
                false,
                true,
                cx,
            )
        });
        let username_input =
            cx.new(|cx| MonoTextInput::new("@alice:example.org or alice", false, true, cx));
        let password_input = cx.new(|cx| MonoTextInput::new("Password", true, true, cx));
        let store_passphrase_input =
            cx.new(|cx| MonoTextInput::new("Local SQLite encryption passphrase", true, true, cx));

        Self {
            homeserver_input,
            username_input,
            password_input,
            store_passphrase_input,
            auth_mode,
            show_password: false,
            validation_error: None,
            pending_keyring_lookup: false,
            bootstrap,
        }
    }

    pub fn focus_initial(&self, window: &mut Window, cx: &mut App) {
        let target = if self.bootstrap.has_saved_session && !self.bootstrap.keyring_available {
            self.store_passphrase_input.read(cx).focus_handle(cx)
        } else if self.homeserver_input.read(cx).text().trim().is_empty()
            || self.auth_mode == LoginAuthMode::AutoOAuth
        {
            self.homeserver_input.read(cx).focus_handle(cx)
        } else {
            self.username_input.read(cx).focus_handle(cx)
        };
        window.focus(&target, cx);
    }

    pub fn handle_field_event(
        &mut self,
        field_index: usize,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<RatrixShell>,
    ) -> bool {
        let count = if self.bootstrap.keyring_available {
            3
        } else {
            4
        };
        match event {
            InputEvent::Changed => {
                if self.validation_error.take().is_some() {
                    cx.notify();
                }
                false
            }
            InputEvent::TabNext => {
                let next = (field_index + 1) % count;
                self.focus_field_by_index(next, window, cx);
                false
            }
            InputEvent::TabPrev => {
                let prev = (field_index + count - 1) % count;
                self.focus_field_by_index(prev, window, cx);
                false
            }
            InputEvent::Submit => true,
            InputEvent::ShiftSubmit
            | InputEvent::MoveUp
            | InputEvent::MoveDown
            | InputEvent::CursorMoved
            | InputEvent::PasteImage { .. }
            | InputEvent::PasteFiles(_) => false,
        }
    }

    fn focus_field_by_index(&self, idx: usize, window: &mut Window, cx: &mut App) {
        let handle = match idx {
            0 => self.homeserver_input.read(cx).focus_handle(cx),
            1 => self.username_input.read(cx).focus_handle(cx),
            2 => self.password_input.read(cx).focus_handle(cx),
            _ => self.store_passphrase_input.read(cx).focus_handle(cx),
        };
        window.focus(&handle, cx);
    }

    pub fn clear_sensitive(&mut self, cx: &mut Context<RatrixShell>) {
        self.password_input.update(cx, |input, cx| input.clear(cx));
        self.store_passphrase_input
            .update(cx, |input, cx| input.clear(cx));
    }
}

pub fn render_login_screen(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let state = shell.state();
    let form = &shell.login_form;
    let current_hs = form.homeserver_input.read(cx).text().trim().to_owned();
    let matching_discovery = state
        .auth_discovery
        .as_ref()
        .filter(|d| d.input == current_hs)
        .cloned();

    let is_discovering = matches!(state.auth, AuthState::Discovering { .. });
    let awaiting_oauth = match &state.auth {
        AuthState::AwaitingOAuthBrowser {
            homeserver_url,
            authorization_url,
            redirect_uri,
        } => Some((
            homeserver_url.clone(),
            authorization_url.clone(),
            redirect_uri.clone(),
        )),
        _ => None,
    };
    let is_authenticating =
        matches!(state.auth, AuthState::Authenticating { .. }) || form.pending_keyring_lookup;
    let is_restoring = matches!(
        &state.auth,
        AuthState::Authenticating { homeserver_url, .. } if homeserver_url.is_empty()
    );
    let busy = is_discovering || awaiting_oauth.is_some() || is_authenticating;

    let auth_error: Option<String> = form
        .validation_error
        .clone()
        .or_else(|| match &state.auth {
            AuthState::Failed { reason, .. } => Some(reason.clone()),
            _ => None,
        })
        .or_else(|| state.last_error.clone());

    let keyring_badge = if form.bootstrap.keyring_available {
        "OS Keyring Ready"
    } else {
        "No OS Keyring"
    };

    let show_pw_label = if form.show_password { "Hide" } else { "Show" };

    let can_unlock_saved =
        form.bootstrap.has_saved_session && !form.bootstrap.keyring_available && !busy;

    let show_password_fields = match form.auth_mode {
        LoginAuthMode::Password => true,
        LoginAuthMode::AutoOAuth => matching_discovery
            .as_ref()
            .is_some_and(|d| !d.oauth_supported),
    };
    let show_oauth_launch = form.auth_mode == LoginAuthMode::AutoOAuth
        && awaiting_oauth.is_none()
        && matching_discovery
            .as_ref()
            .is_some_and(|d| d.oauth_supported);
    let show_discover_step = form.auth_mode == LoginAuthMode::AutoOAuth
        && awaiting_oauth.is_none()
        && matching_discovery.is_none();

    div()
        .id("ratrix-login-screen")
        .flex_1()
        .min_h_0()
        .w_full()
        .bg(mono_rgb(palette::BG_VOID))
        .flex()
        .items_center()
        .justify_center()
        .p(px(spacing::SPACE_6))
        .child(
            div()
                .w(px(500.0))
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .flex_col()
                // Header strip
                .child(
                    div()
                        .px(px(spacing::SPACE_4))
                        .py(px(spacing::SPACE_3))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_b_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_MD))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .child("RATRIX"),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_UI_SANS)
                                        .text_size(px(typography::TEXT_XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child("· Matrix Authentication"),
                                ),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child(keyring_badge),
                        ),
                )
                // Hairline auth flow tab bar
                .child(
                    div()
                        .px(px(spacing::SPACE_4))
                        .border_b_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .bg(mono_rgb(palette::BG_BASE))
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_4))
                        .child(render_auth_mode_tab(
                            "login-mode-oauth-btn",
                            "Auto / OAuth 2.0",
                            form.auth_mode == LoginAuthMode::AutoOAuth,
                            cx.listener(|this, _, _, cx| {
                                this.login_form.auth_mode = LoginAuthMode::AutoOAuth;
                                this.login_form.validation_error = None;
                                cx.notify();
                            }),
                        ))
                        .child(render_auth_mode_tab(
                            "login-mode-pw-btn",
                            "Password Login",
                            form.auth_mode == LoginAuthMode::Password,
                            cx.listener(|this, _, _, cx| {
                                this.login_form.auth_mode = LoginAuthMode::Password;
                                this.login_form.validation_error = None;
                                cx.notify();
                            }),
                        )),
                )
                // Body
                .child(
                    div()
                        .p(px(spacing::SPACE_4))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_3))
                        // Explicit monochrome error banner
                        .when_some(auth_error, |this, err_msg| {
                            this.child(
                                div()
                                    .pl(px(spacing::SPACE_3))
                                    .pr(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_2))
                                    .bg(mono_rgb(palette::BG_BASE))
                                    .border_l_2()
                                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                    .flex()
                                    .items_start()
                                    .justify_between()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(spacing::SPACE_MICRO))
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                                    .child("Authentication Error"),
                                            )
                                            .child(
                                                div()
                                                    .font_family(typography::FONT_UI_SANS)
                                                    .text_size(px(typography::TEXT_SM))
                                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                                    .child(SharedString::from(err_msg)),
                                            ),
                                    )
                                    .child(
                                        mono_ghost_button("login-dismiss-err-btn", "Dismiss")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.login_form.validation_error = None;
                                                this.dispatch(CoreCommand::DismissError);
                                                cx.notify();
                                            })),
                                    ),
                            )
                        })
                        // Active status banner during discovery, restore, or password login
                        .when(is_discovering || is_authenticating, |this| {
                            let label = if is_restoring {
                                "Restoring encrypted session..."
                            } else if is_discovering {
                                "Discovering homeserver authentication..."
                            } else {
                                "Authenticating with homeserver..."
                            };
                            this.child(
                                div()
                                    .px(px(spacing::SPACE_3))
                                    .py(px(spacing::SPACE_2))
                                    .bg(mono_rgb(palette::PURE_WHITE))
                                    .text_color(mono_rgb(palette::INVERT_FG))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .font_weight(FontWeight::BOLD)
                                    .child(label),
                            )
                        })
                        // OAuth 2.0 browser waiting state
                        .when_some(awaiting_oauth, |this, (hs_url, auth_url, redirect_uri)| {
                            let auth_for_open = auth_url.clone();
                            let auth_for_copy = auth_url;
                            this.child(
                                div()
                                    .pl(px(spacing::SPACE_3))
                                    .pr(px(spacing::SPACE_3))
                                    .py(px(spacing::SPACE_2))
                                    .bg(mono_rgb(palette::BG_BASE))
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
                                            .child("Waiting for Browser Authorization"),
                                    )
                                    .child(
                                        div()
                                            .font_family(typography::FONT_UI_SANS)
                                            .text_size(px(typography::TEXT_XS))
                                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                            .child(SharedString::from(format!(
                                                "Complete sign-in for {hs_url} in your browser. Loopback callback listening on {redirect_uri}."
                                            ))),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(spacing::SPACE_2))
                                            .child(
                                                mono_cta_button(
                                                    "oauth-open-browser-btn",
                                                    "Open in Browser",
                                                    true,
                                                )
                                                .on_click(cx.listener(move |_, _, _, cx| {
                                                    cx.open_url(&auth_for_open);
                                                })),
                                            )
                                            .child(
                                                mono_ghost_button(
                                                    "oauth-copy-url-btn",
                                                    "Copy Auth URL",
                                                )
                                                .on_click(cx.listener(move |_, _, _, cx| {
                                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                                        auth_for_copy.clone(),
                                                    ));
                                                })),
                                            )
                                            .child(
                                                mono_ghost_button("oauth-cancel-btn", "Cancel")
                                                    .on_click(cx.listener(|this, _, _, _| {
                                                        this.dispatch(CoreCommand::CancelOAuthLogin);
                                                    })),
                                            ),
                                    ),
                            )
                        })
                        // Discovered auth capabilities notice
                        .when_some(matching_discovery.filter(|_| !busy), |this, disc| {
                            let badge = if disc.oauth_supported {
                                format!(
                                    "OAuth 2.0 / MAS detected{}",
                                    disc.oauth_issuer
                                        .as_deref()
                                        .map(|i| format!(" · {i}"))
                                        .unwrap_or_default()
                                )
                            } else {
                                format!("Legacy Password Auth · {}", disc.resolved_homeserver_url)
                            };
                            this.child(
                                div()
                                    .pl(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BG_BASE))
                                    .border_l_2()
                                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                    .child(SharedString::from(badge)),
                            )
                        })
                        // Field 1: Homeserver Domain or URL
                        .child(render_labeled_input(
                            "Homeserver Domain or URL",
                            form.homeserver_input.clone(),
                            None,
                        ))
                        // Username + Password fields (shown in Password mode or legacy fallback)
                        .when(show_password_fields, |this| {
                            this.child(render_labeled_input(
                                "Matrix Username or MXID",
                                form.username_input.clone(),
                                None,
                            ))
                            .child(render_labeled_input(
                                "Password",
                                form.password_input.clone(),
                                Some(
                                    mono_ghost_button("login-toggle-pw-btn", show_pw_label)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.login_form.show_password =
                                                !this.login_form.show_password;
                                            let masked = !this.login_form.show_password;
                                            this.login_form
                                                .password_input
                                                .update(cx, |input, cx| {
                                                    input.set_masked(masked, cx)
                                                });
                                            cx.notify();
                                        }))
                                        .into_any_element(),
                                ),
                            ))
                        })
                        // Fallback ONLY when OS keyring daemon is unavailable
                        .when(!form.bootstrap.keyring_available, |this| {
                            this.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(spacing::SPACE_1))
                                    .child(render_labeled_input(
                                        "Local Store Passphrase (No OS Keyring)",
                                        form.store_passphrase_input.clone(),
                                        None,
                                    ))
                                    .child(
                                        div()
                                            .font_family(typography::FONT_UI_SANS)
                                            .text_size(px(typography::TEXT_XS))
                                            .text_color(mono_rgb(palette::TEXT_MUTED))
                                            .child(
                                                "No Secret Service / Credential Manager daemon was found. Ratrix requires an explicit passphrase to encrypt SQLite.",
                                            ),
                                    ),
                            )
                        })
                        // Store path footer & submit buttons
                        .child(
                            div()
                                .pt(px(spacing::SPACE_3))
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
                                        .overflow_hidden()
                                        .child(SharedString::from(format!(
                                            "Store: {}",
                                            form.bootstrap.store_dir.display()
                                        ))),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(spacing::SPACE_2))
                                        .when(can_unlock_saved, |row| {
                                            row.child(
                                                mono_ghost_button(
                                                    "login-unlock-saved-btn",
                                                    "Unlock Saved",
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.submit_restore_with_passphrase(cx);
                                                })),
                                            )
                                        })
                                        .when(show_discover_step, |row| {
                                            row.child(
                                                mono_cta_button(
                                                    "login-discover-btn",
                                                    if is_discovering {
                                                        "Checking..."
                                                    } else {
                                                        "Continue"
                                                    },
                                                    !is_discovering,
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if !matches!(
                                                        this.state().auth,
                                                        AuthState::Discovering { .. }
                                                            | AuthState::Authenticating { .. }
                                                    ) {
                                                        this.discover_homeserver_auth(cx);
                                                    }
                                                })),
                                            )
                                        })
                                        .when(show_oauth_launch, |row| {
                                            row.child(
                                                mono_cta_button(
                                                    "login-oauth-browser-btn",
                                                    if busy {
                                                        "Starting..."
                                                    } else {
                                                        "Sign in with Browser"
                                                    },
                                                    !busy,
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if !matches!(
                                                        this.state().auth,
                                                        AuthState::Authenticating { .. }
                                                            | AuthState::AwaitingOAuthBrowser { .. }
                                                    ) && !this.login_form.pending_keyring_lookup
                                                    {
                                                        this.start_oauth_login(cx);
                                                    }
                                                })),
                                            )
                                        })
                                        .when(show_password_fields, |row| {
                                            row.child(
                                                mono_cta_button(
                                                    "login-submit-btn",
                                                    if is_authenticating {
                                                        "Connecting..."
                                                    } else {
                                                        "Sign In"
                                                    },
                                                    !is_authenticating,
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if !matches!(
                                                        this.state().auth,
                                                        AuthState::Authenticating { .. }
                                                    ) && !this.login_form.pending_keyring_lookup
                                                    {
                                                        this.submit_login_form(cx);
                                                    }
                                                })),
                                            )
                                        }),
                                ),
                        ),
                ),
        )
        .into_any_element()
}

fn render_auth_mode_tab(
    id: &'static str,
    label: &'static str,
    active: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .cursor_pointer()
        .py(px(spacing::SPACE_2))
        .when(active, |el| {
            el.border_b_2()
                .border_color(mono_rgb(palette::BORDER_BRIGHT))
        })
        .when(!active, |el| {
            el.pb(px(spacing::SPACE_2))
                .hover(|s| s.text_color(mono_rgb(palette::PURE_WHITE)))
        })
        .text_color(mono_rgb(if active {
            palette::PURE_WHITE
        } else {
            palette::TEXT_MUTED
        }))
        .on_click(on_click)
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_XS))
                .font_weight(if active {
                    FontWeight::BOLD
                } else {
                    FontWeight::MEDIUM
                })
                .child(label),
        )
        .into_any_element()
}

fn render_labeled_input(
    label: &'static str,
    input: Entity<MonoTextInput>,
    right_accessory: Option<AnyElement>,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_1))
        .child(mono_section_overline(label))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .child(div().flex_1().min_w_0().child(input))
                .children(right_accessory),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{validate_homeserver_input, validate_login_form, LoginAuthMode};

    #[test]
    fn validates_homeserver_username_password_and_optional_passphrase() {
        assert!(validate_login_form("", "alice", "pw", None).is_err());
        assert!(validate_login_form("ftp://matrix.org", "alice", "pw", None).is_err());
        assert!(validate_login_form("https://", "alice", "pw", None).is_err());
        assert!(validate_login_form("https://matrix.org", "  ", "pw", None).is_err());
        assert!(validate_login_form("https://matrix.org", "alice", "", None).is_err());
        assert!(validate_login_form("https://matrix.org", "alice", "pw", Some("")).is_err());

        assert_eq!(
            validate_homeserver_input("  matrix.org/ ").expect("bare domain valid"),
            "matrix.org"
        );
        assert_eq!(
            LoginAuthMode::default_for_homeserver("matrix.org"),
            LoginAuthMode::AutoOAuth
        );
        assert_eq!(
            LoginAuthMode::default_for_homeserver("http://localhost:8008"),
            LoginAuthMode::Password
        );

        let ok = validate_login_form("  http://localhost:8008/ ", " alice ", "p w", Some("key"))
            .expect("valid form");
        assert_eq!(ok.homeserver_url, "http://localhost:8008");
        assert_eq!(ok.username, "alice");
        assert_eq!(ok.password.expose(), "p w");
        assert_eq!(
            ok.store_passphrase.as_ref().map(|s| s.expose()),
            Some("key")
        );

        let dbg = format!("{ok:?}");
        assert!(!dbg.contains("p w"));
        assert!(!dbg.contains("key"));
        assert!(dbg.contains("[REDACTED]"));
    }
}
