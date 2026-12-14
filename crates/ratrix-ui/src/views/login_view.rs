//! Monochrome Login Screen & startup encrypted session restore view (`SPEC.md` §4.1).

use std::{fmt, path::PathBuf, sync::Arc};

use gpui::{
    div, prelude::*, px, AnyElement, App, ClipboardItem, Context, Entity, Focusable, FontWeight,
    SharedString, Window,
};
use ratrix_core::{
    format_user_facing_error, AuthState, CoreCommand, HomeserverAuthDiscovery, SecretString,
};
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
    pub clear_local_session_store: Arc<dyn Fn() + Send + Sync>,
}

impl SessionBootstrapInfo {
    /// Transitions cleanly to manual passphrase mode after a runtime OS keyring failure
    /// without losing saved-session detection.
    pub fn apply_runtime_keyring_failure(&mut self) {
        self.keyring_available = false;
    }

    /// Synchronizes saved-session state immediately after explicit logout or local store reset.
    pub fn mark_session_cleared(&mut self) {
        self.has_saved_session = false;
    }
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
            clear_local_session_store: Arc::new(|| {}),
        }
    }
}

/// Identifies a specific input field on the login / unlock screen for focus & error highlighting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginField {
    Homeserver,
    Username,
    Password,
    StorePassphrase,
}

impl LoginField {
    pub fn from_index(idx: usize) -> Self {
        match idx {
            0 => Self::Homeserver,
            1 => Self::Username,
            2 => Self::Password,
            _ => Self::StorePassphrase,
        }
    }

    pub fn index(self) -> usize {
        match self {
            Self::Homeserver => 0,
            Self::Username => 1,
            Self::Password => 2,
            Self::StorePassphrase => 3,
        }
    }
}

/// Computes the exact ordered list of currently visible text inputs for `Tab` / `Shift+Tab` cycling.
pub fn visible_login_fields(
    unlock_saved_mode: bool,
    show_password_fields: bool,
    keyring_available: bool,
) -> Vec<LoginField> {
    if unlock_saved_mode {
        return vec![LoginField::StorePassphrase];
    }
    let mut fields = vec![LoginField::Homeserver];
    if show_password_fields {
        fields.push(LoginField::Username);
        fields.push(LoginField::Password);
    }
    if !keyring_available {
        fields.push(LoginField::StorePassphrase);
    }
    fields
}

/// Cycles focus strictly across currently visible login inputs.
pub fn cycle_visible_login_field(
    visible: &[LoginField],
    current: LoginField,
    forward: bool,
) -> LoginField {
    if visible.is_empty() {
        return current;
    }
    let Some(pos) = visible.iter().position(|&f| f == current) else {
        return visible[0];
    };
    let len = visible.len();
    let next_pos = if forward {
        (pos + 1) % len
    } else {
        (pos + len - 1) % len
    };
    visible[next_pos]
}

/// Action triggered when the user presses `Enter` in a login or unlock input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginSubmitAction {
    UnlockSavedSession,
    DiscoverHomeserver,
    StartOAuthLogin,
    SubmitPasswordLogin,
}

/// Pure deterministic router deciding what `Enter` submits based on unlock mode, auth mode, and discovery.
pub fn resolve_login_submit_action(
    unlock_saved_mode: bool,
    _field: LoginField,
    auth_mode: LoginAuthMode,
    matching_discovery: Option<&HomeserverAuthDiscovery>,
) -> LoginSubmitAction {
    if unlock_saved_mode {
        return LoginSubmitAction::UnlockSavedSession;
    }
    match auth_mode {
        LoginAuthMode::AutoOAuth => match matching_discovery {
            None => LoginSubmitAction::DiscoverHomeserver,
            Some(d) if d.oauth_supported => LoginSubmitAction::StartOAuthLogin,
            Some(_) => LoginSubmitAction::SubmitPasswordLogin,
        },
        LoginAuthMode::Password => LoginSubmitAction::SubmitPasswordLogin,
    }
}

/// Action taken when the user clicks "Create Account" on the login screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateAccountAction {
    StartOAuthCreate,
    OpenUrl(String),
}

/// Validates whether a URL is safe to open in the user's external browser (`https://`,
/// `http://localhost`, or `http://127.0.0.1` with no whitespace or control characters).
pub fn is_allowed_browser_url(url: &str) -> bool {
    if url.is_empty() || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    if let Some(rest) = url.strip_prefix("https://") {
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        return !host.is_empty() && !host.starts_with('.');
    }
    for prefix in ["http://localhost", "http://127.0.0.1"] {
        if let Some(rest) = url.strip_prefix(prefix) {
            if rest.is_empty()
                || rest.starts_with(':')
                || rest.starts_with('/')
                || rest.starts_with('?')
                || rest.starts_with('#')
            {
                return true;
            }
        }
    }
    false
}

/// Returns true when the entered homeserver targets `matrix.org` (or is blank/pre-discovery default).
pub fn is_matrix_org_homeserver(homeserver_input: &str) -> bool {
    let trimmed = homeserver_input.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return true;
    }
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(&trimmed);
    let host_port = without_scheme.split('/').next().unwrap_or("");
    let host = host_port.split(':').next().unwrap_or("");
    host == "matrix.org" || host.ends_with(".matrix.org")
}

/// Resolves the best account-creation flow for the current homeserver & discovery metadata.
pub fn resolve_create_account_action(
    homeserver_input: &str,
    discovery: Option<&HomeserverAuthDiscovery>,
) -> CreateAccountAction {
    if let Some(disc) = discovery {
        if disc.oauth_supported && disc.oauth_create_account_supported {
            return CreateAccountAction::StartOAuthCreate;
        }
        if let Some(ref url) = disc.account_management_url {
            if is_allowed_browser_url(url) {
                return CreateAccountAction::OpenUrl(url.clone());
            }
        }
    }
    if is_matrix_org_homeserver(homeserver_input) {
        CreateAccountAction::OpenUrl("https://account.matrix.org/register".to_owned())
    } else {
        CreateAccountAction::OpenUrl("https://joinmatrix.org/servers/".to_owned())
    }
}

/// Truncates a long authorization URL cleanly for display inside the OAuth waiting card.
pub fn truncate_url_for_display(url: &str, max_chars: usize) -> String {
    let char_count = url.chars().count();
    if char_count <= max_chars || max_chars <= 3 {
        return url.to_owned();
    }
    let mut out: String = url.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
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

/// Pure deterministic validator returning the exact offending [`LoginField`] on error.
pub fn validate_login_form_detailed(
    homeserver_url: &str,
    username: &str,
    password: &str,
    store_passphrase_opt: Option<&str>,
) -> Result<ValidatedLogin, (LoginField, String)> {
    let hs = validate_homeserver_input(homeserver_url).map_err(|e| (LoginField::Homeserver, e))?;

    let user = username.trim().to_owned();
    if user.is_empty() {
        return Err((
            LoginField::Username,
            "Matrix username or MXID is required.".to_owned(),
        ));
    }

    if password.is_empty() {
        return Err((LoginField::Password, "Password is required.".to_owned()));
    }

    let store_passphrase = match store_passphrase_opt {
        Some(raw) => {
            if raw.is_empty() {
                return Err((
                    LoginField::StorePassphrase,
                    "Local store passphrase is required when the OS keyring is unavailable."
                        .to_owned(),
                ));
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

/// Pure deterministic validator for Login Screen password form fields.
pub fn validate_login_form(
    homeserver_url: &str,
    username: &str,
    password: &str,
    store_passphrase_opt: Option<&str>,
) -> Result<ValidatedLogin, String> {
    validate_login_form_detailed(homeserver_url, username, password, store_passphrase_opt)
        .map_err(|(_, msg)| msg)
}

/// GPUI entity state for the monochrome login screen.
pub struct LoginFormState {
    pub homeserver_input: Entity<MonoTextInput>,
    pub username_input: Entity<MonoTextInput>,
    pub password_input: Entity<MonoTextInput>,
    pub store_passphrase_input: Entity<MonoTextInput>,
    pub auth_mode: LoginAuthMode,
    pub show_password: bool,
    pub show_store_passphrase: bool,
    pub validation_error: Option<String>,
    pub error_field: Option<LoginField>,
    pub confirm_reset_store: bool,
    pub oauth_url_copied: bool,
    pub oauth_url_copied_gen: u64,
    pub pending_keyring_lookup: bool,
    pub pending_keyring_clear: Option<flume::Receiver<()>>,
    pub setup_guide_expanded: bool,
    pub setup_guide_dismissed: bool,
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
        let password_input = cx.new(|cx| MonoTextInput::new("Matrix password", true, true, cx));
        let store_passphrase_input =
            cx.new(|cx| MonoTextInput::new("Local SQLite encryption passphrase", true, true, cx));

        Self {
            homeserver_input,
            username_input,
            password_input,
            store_passphrase_input,
            auth_mode,
            show_password: false,
            show_store_passphrase: false,
            validation_error: None,
            error_field: None,
            confirm_reset_store: false,
            oauth_url_copied: false,
            oauth_url_copied_gen: 0,
            pending_keyring_lookup: false,
            pending_keyring_clear: None,
            setup_guide_expanded: true,
            setup_guide_dismissed: false,
            bootstrap,
        }
    }

    #[inline]
    pub fn is_unlock_saved_mode(&self) -> bool {
        self.bootstrap.has_saved_session && !self.bootstrap.keyring_available
    }

    pub fn focus_initial(&self, window: &mut Window, cx: &mut App) {
        let target = if self.is_unlock_saved_mode() {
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

    pub fn focus_field(&self, field: LoginField, window: &mut Window, cx: &mut App) {
        let handle = match field {
            LoginField::Homeserver => self.homeserver_input.read(cx).focus_handle(cx),
            LoginField::Username => self.username_input.read(cx).focus_handle(cx),
            LoginField::Password => self.password_input.read(cx).focus_handle(cx),
            LoginField::StorePassphrase => self.store_passphrase_input.read(cx).focus_handle(cx),
        };
        window.focus(&handle, cx);
    }

    pub fn set_validation_error(
        &mut self,
        field: Option<LoginField>,
        message: String,
        window: Option<&mut Window>,
        cx: &mut Context<RatrixShell>,
    ) {
        self.validation_error = Some(message);
        self.error_field = field;
        self.sync_error_highlights(cx);
        if let (Some(target), Some(win)) = (field, window) {
            self.focus_field(target, win, cx);
        }
        cx.notify();
    }

    pub fn clear_validation_error(&mut self, cx: &mut Context<RatrixShell>) {
        let changed = self.validation_error.take().is_some() || self.error_field.take().is_some();
        self.sync_error_highlights(cx);
        if changed {
            cx.notify();
        }
    }

    fn sync_error_highlights(&self, cx: &mut Context<RatrixShell>) {
        let err = self.error_field;
        self.homeserver_input.update(cx, |inp, cx| {
            inp.set_error_highlight(err == Some(LoginField::Homeserver), cx)
        });
        self.username_input.update(cx, |inp, cx| {
            inp.set_error_highlight(err == Some(LoginField::Username), cx)
        });
        self.password_input.update(cx, |inp, cx| {
            inp.set_error_highlight(err == Some(LoginField::Password), cx)
        });
        self.store_passphrase_input.update(cx, |inp, cx| {
            inp.set_error_highlight(err == Some(LoginField::StorePassphrase), cx)
        });
    }

    pub fn handle_field_event(
        &mut self,
        field_index: usize,
        event: &InputEvent,
        show_password_fields: bool,
        window: &mut Window,
        cx: &mut Context<RatrixShell>,
    ) -> bool {
        let current = LoginField::from_index(field_index);
        match event {
            InputEvent::Changed => {
                self.clear_validation_error(cx);
                false
            }
            InputEvent::TabNext => {
                let visible = visible_login_fields(
                    self.is_unlock_saved_mode(),
                    show_password_fields,
                    self.bootstrap.keyring_available,
                );
                let next = cycle_visible_login_field(&visible, current, true);
                self.focus_field(next, window, cx);
                false
            }
            InputEvent::TabPrev => {
                let visible = visible_login_fields(
                    self.is_unlock_saved_mode(),
                    show_password_fields,
                    self.bootstrap.keyring_available,
                );
                let prev = cycle_visible_login_field(&visible, current, false);
                self.focus_field(prev, window, cx);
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

    pub fn clear_sensitive(&mut self, cx: &mut Context<RatrixShell>) {
        self.password_input.update(cx, |input, cx| input.clear(cx));
        self.store_passphrase_input
            .update(cx, |input, cx| input.clear(cx));
        self.confirm_reset_store = false;
        self.oauth_url_copied = false;
        self.clear_validation_error(cx);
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
            AuthState::Failed { reason, .. } => Some(format_user_facing_error(reason)),
            _ => None,
        })
        .or_else(|| state.last_error.as_deref().map(format_user_facing_error));

    let keyring_badge = if form.bootstrap.keyring_available {
        "OS Keyring Ready"
    } else {
        "No OS Keyring"
    };

    let show_pw_label = if form.show_password { "Hide" } else { "Show" };
    let show_store_pw_label = if form.show_store_passphrase {
        "Hide"
    } else {
        "Show"
    };

    let unlock_saved_mode = form.is_unlock_saved_mode();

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

    let auth_mode_guide = match form.auth_mode {
        LoginAuthMode::AutoOAuth => {
            "Automatically detects browser OAuth 2.0 / MAS sign-in (recommended for matrix.org and modern servers) and falls back to password login when needed."
        }
        LoginAuthMode::Password => {
            "Direct Matrix username and password login for legacy or self-hosted homeservers (Synapse, Continuwuity, Conduit)."
        }
    };

    let create_account_action =
        resolve_create_account_action(&current_hs, matching_discovery.as_ref());
    let create_account_hint = match &create_account_action {
        CreateAccountAction::StartOAuthCreate => {
            "Register a new account in your browser and return signed in to Ratrix."
        }
        CreateAccountAction::OpenUrl(url) if url.contains("account.matrix.org") => {
            "Create a free Matrix account on matrix.org in your browser."
        }
        CreateAccountAction::OpenUrl(url) if url.contains("joinmatrix.org") => {
            "Sign up on your homeserver's web page or browse public Matrix servers."
        }
        CreateAccountAction::OpenUrl(_) => {
            "Open this homeserver's account registration and management portal."
        }
    };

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
                .w(px(540.0))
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
                                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                        .child(if unlock_saved_mode {
                                            "· Unlock Saved Session"
                                        } else {
                                            "· Matrix Authentication"
                                        }),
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
                // Hairline auth flow tab bar (only in fresh sign-in mode)
                .when(!unlock_saved_mode, |card| {
                    card.child(
                        div()
                            .px(px(spacing::SPACE_4))
                            .border_b_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .bg(mono_rgb(palette::BG_BASE))
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(spacing::SPACE_4))
                                    .child(render_auth_mode_tab(
                                        "login-mode-oauth-btn",
                                        "Auto / OAuth 2.0",
                                        form.auth_mode == LoginAuthMode::AutoOAuth,
                                        cx.listener(|this, _, _, cx| {
                                            this.login_form.auth_mode = LoginAuthMode::AutoOAuth;
                                            this.login_form.clear_validation_error(cx);
                                            cx.notify();
                                        }),
                                    ))
                                    .child(render_auth_mode_tab(
                                        "login-mode-pw-btn",
                                        "Password Login",
                                        form.auth_mode == LoginAuthMode::Password,
                                        cx.listener(|this, _, _, cx| {
                                            this.login_form.auth_mode = LoginAuthMode::Password;
                                            this.login_form.clear_validation_error(cx);
                                            cx.notify();
                                        }),
                                    )),
                            )
                            .child(
                                div()
                                    .pb(px(spacing::SPACE_2))
                                    .font_family(typography::FONT_UI_SANS)
                                    .text_size(px(typography::TEXT_XS))
                                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                    .child(auth_mode_guide),
                            ),
                    )
                })
                // Body
                .child(
                    div()
                        .p(px(spacing::SPACE_4))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_3))
                        // Collapsible / dismissible monochrome First-Time Matrix Setup Guide
                        .when(!unlock_saved_mode && !form.setup_guide_dismissed, |this| {
                            let expanded = form.setup_guide_expanded;
                            this.child(
                                div()
                                    .id("login-setup-guide-card")
                                    .pl(px(spacing::SPACE_3))
                                    .pr(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_2))
                                    .bg(mono_rgb(palette::BG_BASE))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                    .border_l_2()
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
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                                    .child("First-Time Matrix Setup Guide"),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(spacing::SPACE_1))
                                                    .child(
                                                        mono_ghost_button(
                                                            "login-setup-guide-toggle-btn",
                                                            if expanded {
                                                                "[HIDE]"
                                                            } else {
                                                                "[SHOW]"
                                                            },
                                                        )
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.login_form.setup_guide_expanded =
                                                                !this.login_form.setup_guide_expanded;
                                                            cx.notify();
                                                        })),
                                                    )
                                                    .child(
                                                        mono_ghost_button(
                                                            "login-setup-guide-dismiss-btn",
                                                            "[DISMISS]",
                                                        )
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.login_form.setup_guide_dismissed =
                                                                true;
                                                            cx.notify();
                                                        })),
                                                    ),
                                            ),
                                    )
                                    .when(expanded, |card| {
                                        card.child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .gap(px(spacing::SPACE_1))
                                                .font_family(typography::FONT_UI_SANS)
                                                .text_size(px(typography::TEXT_XS))
                                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                                .child(
                                                    "1. Create a Matrix Account: Click Create Account (opens matrix.org registration in your browser, or use your custom homeserver).",
                                                )
                                                .child(
                                                    "2. Local Store Passphrase (No OS Keyring only): If no keyring daemon is running, set a new local password to encrypt Ratrix's local SQLite cache on this machine (not your Matrix password).",
                                                )
                                                .child(
                                                    "3. Sign In with Browser: Click Sign in with Browser and approve Ratrix in the opened tab to return logged in automatically.",
                                                ),
                                        )
                                    }),
                            )
                        })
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
                                                this.login_form.clear_validation_error(cx);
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
                        // Mode A: Dedicated primary Unlock Saved Session view
                        .when(unlock_saved_mode, |this| {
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
                                    .gap(px(spacing::SPACE_1))
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(mono_rgb(palette::PURE_WHITE))
                                            .child("Unlock Saved Session"),
                                    )
                                    .child(
                                        div()
                                            .font_family(typography::FONT_UI_SANS)
                                            .text_size(px(typography::TEXT_XS))
                                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                            .child(
                                                "A saved encrypted Matrix session was found on this device, but no OS Keyring was detected or unlocked. Enter your local store passphrase and press Enter to resume.",
                                            ),
                                    ),
                            )
                            .child(render_labeled_input(
                                "Local Store Passphrase (No OS Keyring)",
                                Some(
                                    "Local-only password to decrypt Ratrix's SQLite database on this device (NOT your Matrix password). Shown because no OS Keyring is available — enter the passphrase you created when signing in here.",
                                ),
                                form.store_passphrase_input.clone(),
                                Some(
                                    mono_ghost_button(
                                        "login-toggle-store-pw-btn",
                                        show_store_pw_label,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.login_form.show_store_passphrase =
                                            !this.login_form.show_store_passphrase;
                                        let masked = !this.login_form.show_store_passphrase;
                                        this.login_form
                                            .store_passphrase_input
                                            .update(cx, |input, cx| input.set_masked(masked, cx));
                                        cx.notify();
                                    }))
                                    .into_any_element(),
                                ),
                            ))
                            // Primary unlock footer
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
                                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                            .overflow_hidden()
                                            .child(SharedString::from(format!(
                                                "Store: {}",
                                                form.bootstrap.store_dir.display()
                                            ))),
                                    )
                                    .child(
                                        mono_cta_button(
                                            "login-unlock-saved-btn",
                                            if is_authenticating {
                                                "Unlocking..."
                                            } else {
                                                "Unlock Saved Session"
                                            },
                                            !busy,
                                        )
                                        .on_click(cx.listener(
                                            |this, _, window, cx| {
                                                if !matches!(
                                                    this.state().auth,
                                                    AuthState::Authenticating { .. }
                                                ) {
                                                    this.submit_restore_with_passphrase(
                                                        Some(window),
                                                        cx,
                                                    );
                                                }
                                            },
                                        )),
                                    ),
                            )
                            // Clearly separated secondary recovery action with inline confirmation
                            .child(
                                div()
                                    .pt(px(spacing::SPACE_3))
                                    .border_t_1()
                                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                    .flex()
                                    .flex_col()
                                    .gap(px(spacing::SPACE_2))
                                    .when(!form.confirm_reset_store, |sec| {
                                        sec.child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .gap(px(spacing::SPACE_2))
                                                .child(
                                                    div()
                                                        .font_family(typography::FONT_UI_SANS)
                                                        .text_size(px(typography::TEXT_XS))
                                                        .text_color(mono_rgb(
                                                            palette::TEXT_SECONDARY,
                                                        ))
                                                        .child("Forgot your local passphrase?"),
                                                )
                                                .child(
                                                    mono_ghost_button(
                                                        "login-reset-store-btn",
                                                        "Reset Local Store & Sign In Fresh",
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.login_form.confirm_reset_store = true;
                                                        cx.notify();
                                                    })),
                                                ),
                                        )
                                    })
                                    .when(form.confirm_reset_store, |sec| {
                                        sec.child(
                                            div()
                                                .pl(px(spacing::SPACE_3))
                                                .pr(px(spacing::SPACE_2))
                                                .py(px(spacing::SPACE_2))
                                                .bg(mono_rgb(palette::BG_BASE))
                                                .border_l_2()
                                                .border_color(mono_rgb(palette::BORDER_STRONG))
                                                .flex()
                                                .flex_col()
                                                .gap(px(spacing::SPACE_2))
                                                .child(
                                                    div()
                                                        .font_family(typography::FONT_UI_SANS)
                                                        .text_size(px(typography::TEXT_XS))
                                                        .text_color(mono_rgb(
                                                            palette::TEXT_SECONDARY,
                                                        ))
                                                        .child(
                                                            "This clears the local encrypted session files on this device and opens fresh sign-in. Your Matrix account and server messages are untouched.",
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .justify_end()
                                                        .gap(px(spacing::SPACE_2))
                                                        .child(
                                                            mono_ghost_button(
                                                                "login-reset-store-cancel-btn",
                                                                "Cancel",
                                                            )
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    this.login_form
                                                                        .confirm_reset_store =
                                                                        false;
                                                                    cx.notify();
                                                                },
                                                            )),
                                                        )
                                                        .child(
                                                            mono_cta_button(
                                                                "login-reset-store-confirm-btn",
                                                                "Confirm Reset",
                                                                !busy,
                                                            )
                                                            .on_click(cx.listener(
                                                                |this, _, window, cx| {
                                                                    this.reset_local_store_for_fresh_login(
                                                                        window, cx,
                                                                    );
                                                                },
                                                            )),
                                                        ),
                                                ),
                                        )
                                    }),
                            )
                        })
                        // Mode B: Standard fresh login / discovery / OAuth waiting flow
                        .when(!unlock_saved_mode, |this| {
                            this
                                // OAuth 2.0 browser waiting state
                                .when_some(
                                    awaiting_oauth.clone(),
                                    |inner, (hs_url, auth_url, redirect_uri)| {
                                        let auth_for_open = auth_url.clone();
                                        let auth_for_copy = auth_url.clone();
                                        let truncated_url = truncate_url_for_display(&auth_url, 84);
                                        let copy_label = if form.oauth_url_copied {
                                            "COPIED"
                                        } else {
                                            "COPY AUTH URL"
                                        };
                                        inner.child(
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
                                                        .text_color(mono_rgb(
                                                            palette::TEXT_SECONDARY,
                                                        ))
                                                        .child(SharedString::from(format!(
                                                            "Complete authorization for {hs_url} in your browser. Loopback callback listening on {redirect_uri}."
                                                        ))),
                                                )
                                                .child(
                                                    div()
                                                        .px(px(spacing::SPACE_2))
                                                        .py(px(spacing::SPACE_1))
                                                        .bg(mono_rgb(palette::BG_VOID))
                                                        .border_1()
                                                        .border_color(mono_rgb(
                                                            palette::BORDER_SUBTLE,
                                                        ))
                                                        .font_family(typography::FONT_TABULAR_MONO)
                                                        .text_size(px(typography::TEXT_2XS))
                                                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                                        .overflow_hidden()
                                                        .child(SharedString::from(truncated_url)),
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
                                                            .on_click(cx.listener(
                                                                move |_, _, _, cx| {
                                                                    if is_allowed_browser_url(
                                                                        &auth_for_open,
                                                                    ) {
                                                                        cx.open_url(&auth_for_open);
                                                                    }
                                                                },
                                                            )),
                                                        )
                                                        .child(
                                                            mono_ghost_button(
                                                                "oauth-copy-url-btn",
                                                                copy_label,
                                                            )
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    cx.write_to_clipboard(
                                                                        ClipboardItem::new_string(
                                                                            auth_for_copy.clone(),
                                                                        ),
                                                                    );
                                                                    this.mark_oauth_url_copied(cx);
                                                                },
                                                            )),
                                                        )
                                                        .child(
                                                            mono_ghost_button(
                                                                "oauth-cancel-btn",
                                                                "Cancel",
                                                            )
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    this.login_form
                                                                        .oauth_url_copied = false;
                                                                    this.dispatch(
                                                                        CoreCommand::CancelOAuthLogin,
                                                                    );
                                                                    cx.notify();
                                                                },
                                                            )),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .font_family(typography::FONT_UI_SANS)
                                                        .text_size(px(typography::TEXT_XS))
                                                        .text_color(mono_rgb(
                                                            palette::TEXT_SECONDARY,
                                                        ))
                                                        .child(
                                                            "If your browser did not open automatically (e.g. xdg-open is unconfigured), copy the authorization URL above and paste it into your browser.",
                                                        ),
                                                ),
                                        )
                                    },
                                )
                                // Discovered auth capabilities notice
                                .when_some(
                                    matching_discovery.clone().filter(|_| !busy),
                                    |inner, disc| {
                                        let badge = if disc.oauth_supported {
                                            format!(
                                                "OAuth 2.0 / MAS detected{}",
                                                disc.oauth_issuer
                                                    .as_deref()
                                                    .map(|i| format!(" · {i}"))
                                                    .unwrap_or_default()
                                            )
                                        } else {
                                            format!(
                                                "Password Auth · {}",
                                                disc.resolved_homeserver_url
                                            )
                                        };
                                        inner.child(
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
                                    },
                                )
                                // Field 1: Homeserver Domain or URL
                                .child(render_labeled_input(
                                    "Homeserver Domain or URL",
                                    Some(
                                        "Your Matrix server domain (e.g. matrix.org) or full URL (e.g. http://localhost:8008).",
                                    ),
                                    form.homeserver_input.clone(),
                                    None,
                                ))
                                // Username + Password fields (shown in Password mode or legacy fallback)
                                .when(show_password_fields, |inner| {
                                    inner
                                        .child(render_labeled_input(
                                            "Matrix Username or MXID",
                                            Some(
                                                "Local username (alice) or full Matrix ID (@alice:example.org).",
                                            ),
                                            form.username_input.clone(),
                                            None,
                                        ))
                                        .child(render_labeled_input(
                                            "Password",
                                            Some("Your Matrix account password on the selected homeserver."),
                                            form.password_input.clone(),
                                            Some(
                                                mono_ghost_button(
                                                    "login-toggle-pw-btn",
                                                    show_pw_label,
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.login_form.show_password =
                                                        !this.login_form.show_password;
                                                    let masked = !this.login_form.show_password;
                                                    this.login_form.password_input.update(
                                                        cx,
                                                        |input, cx| input.set_masked(masked, cx),
                                                    );
                                                    cx.notify();
                                                }))
                                                .into_any_element(),
                                            ),
                                        ))
                                })
                                // Fallback ONLY when OS keyring daemon is unavailable
                                .when(!form.bootstrap.keyring_available, |inner| {
                                    inner.child(render_labeled_input(
                                        "Local Store Passphrase (No OS Keyring)",
                                        Some(
                                            "Local-only password to encrypt Ratrix's SQLite database on this device (NOT your Matrix password). Shown because no OS Keyring was detected — create a passphrase you will remember to unlock Ratrix on future launches.",
                                        ),
                                        form.store_passphrase_input.clone(),
                                        Some(
                                            mono_ghost_button(
                                                "login-toggle-store-pw-btn",
                                                show_store_pw_label,
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.login_form.show_store_passphrase =
                                                    !this.login_form.show_store_passphrase;
                                                let masked =
                                                    !this.login_form.show_store_passphrase;
                                                this.login_form.store_passphrase_input.update(
                                                    cx,
                                                    |input, cx| input.set_masked(masked, cx),
                                                );
                                                cx.notify();
                                            }))
                                            .into_any_element(),
                                        ),
                                    ))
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
                                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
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
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                if !matches!(
                                                                    this.state().auth,
                                                                    AuthState::Discovering { .. }
                                                                        | AuthState::Authenticating { .. }
                                                                ) {
                                                                    this.discover_homeserver_auth(
                                                                        Some(window),
                                                                        cx,
                                                                    );
                                                                }
                                                            },
                                                        )),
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
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                if !matches!(
                                                                    this.state().auth,
                                                                    AuthState::Authenticating { .. }
                                                                        | AuthState::AwaitingOAuthBrowser { .. }
                                                                ) && !this
                                                                    .login_form
                                                                    .pending_keyring_lookup
                                                                {
                                                                    this.start_oauth_login(
                                                                        Some(window),
                                                                        cx,
                                                                    );
                                                                }
                                                            },
                                                        )),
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
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                if !matches!(
                                                                    this.state().auth,
                                                                    AuthState::Authenticating { .. }
                                                                ) && !this
                                                                    .login_form
                                                                    .pending_keyring_lookup
                                                                {
                                                                    this.submit_login_form(
                                                                        Some(window),
                                                                        cx,
                                                                    );
                                                                }
                                                            },
                                                        )),
                                                    )
                                                }),
                                        ),
                                )
                                // Crisp monochrome Account Creation shortcut row
                                .when(awaiting_oauth.is_none(), |inner| {
                                    inner.child(
                                        div()
                                            .pt(px(spacing::SPACE_3))
                                            .border_t_1()
                                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(spacing::SPACE_3))
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .gap(px(spacing::SPACE_MICRO))
                                                    .min_w_0()
                                                    .child(
                                                        div()
                                                            .font_family(
                                                                typography::FONT_TABULAR_MONO,
                                                            )
                                                            .text_size(px(typography::TEXT_2XS))
                                                            .font_weight(FontWeight::BOLD)
                                                            .text_color(mono_rgb(
                                                                palette::TEXT_PRIMARY,
                                                            ))
                                                            .child("NEW TO MATRIX?"),
                                                    )
                                                    .child(
                                                        div()
                                                            .font_family(typography::FONT_UI_SANS)
                                                            .text_size(px(typography::TEXT_XS))
                                                            .text_color(mono_rgb(
                                                                palette::TEXT_SECONDARY,
                                                            ))
                                                            .child(create_account_hint),
                                                    ),
                                            )
                                            .child(
                                                mono_ghost_button(
                                                    "login-create-account-btn",
                                                    "Create Account",
                                                )
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    if !matches!(
                                                        this.state().auth,
                                                        AuthState::Authenticating { .. }
                                                            | AuthState::AwaitingOAuthBrowser { .. }
                                                    ) && !this.login_form.pending_keyring_lookup
                                                    {
                                                        this.trigger_create_account(window, cx);
                                                    }
                                                })),
                                            ),
                                    )
                                })
                        }),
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
    description: Option<&'static str>,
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
        .when_some(description, |el, guide| {
            el.child(
                div()
                    .font_family(typography::FONT_UI_SANS)
                    .text_size(px(typography::TEXT_XS))
                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                    .child(guide),
            )
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use ratrix_core::HomeserverAuthDiscovery;

    use super::{
        cycle_visible_login_field, is_allowed_browser_url, resolve_create_account_action,
        resolve_login_submit_action, truncate_url_for_display, validate_homeserver_input,
        validate_login_form, validate_login_form_detailed, visible_login_fields,
        CreateAccountAction, LoginAuthMode, LoginField, LoginSubmitAction, SessionBootstrapInfo,
    };

    #[test]
    fn validates_homeserver_username_password_and_optional_passphrase() {
        let sample_pw = format!("test-pw-{}", std::process::id());
        let sample_spaced_pw = format!("test pw {}", std::process::id());
        let sample_key = format!("test-key-{}", std::process::id());

        assert!(validate_login_form("", "alice", &sample_pw, None).is_err());
        assert!(validate_login_form("ftp://matrix.org", "alice", &sample_pw, None).is_err());
        assert!(validate_login_form("https://", "alice", &sample_pw, None).is_err());
        assert!(validate_login_form("https://matrix.org", "  ", &sample_pw, None).is_err());
        assert!(validate_login_form("https://matrix.org", "alice", "", None).is_err());
        assert!(validate_login_form("https://matrix.org", "alice", &sample_pw, Some("")).is_err());

        assert_eq!(
            validate_login_form_detailed("https://matrix.org", "alice", &sample_pw, Some(""))
                .unwrap_err()
                .0,
            LoginField::StorePassphrase
        );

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

        let ok = validate_login_form(
            "  http://localhost:8008/ ",
            " alice ",
            &sample_spaced_pw,
            Some(&sample_key),
        )
        .expect("valid form");
        assert_eq!(ok.homeserver_url, "http://localhost:8008");
        assert_eq!(ok.username, "alice");
        assert_eq!(ok.password.expose(), sample_spaced_pw);
        assert_eq!(
            ok.store_passphrase.as_ref().map(|s| s.expose()),
            Some(sample_key.as_str())
        );

        let dbg = format!("{ok:?}");
        assert!(!dbg.contains(&sample_spaced_pw));
        assert!(!dbg.contains(&sample_key));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn unlock_saved_routes_enter_to_restore_tab_skips_hidden_and_logout_clears_saved_flag() {
        // 1. Unlock Saved Session routes Enter strictly to UnlockSavedSession (never fresh login/OAuth).
        assert_eq!(
            resolve_login_submit_action(
                true,
                LoginField::StorePassphrase,
                LoginAuthMode::AutoOAuth,
                None
            ),
            LoginSubmitAction::UnlockSavedSession
        );
        assert_eq!(
            resolve_login_submit_action(
                true,
                LoginField::StorePassphrase,
                LoginAuthMode::Password,
                None
            ),
            LoginSubmitAction::UnlockSavedSession
        );

        // 2. Tab / Shift+Tab skips hidden username/password fields in Auto/OAuth mode.
        let oauth_no_keyring = visible_login_fields(false, false, false);
        assert_eq!(
            oauth_no_keyring,
            vec![LoginField::Homeserver, LoginField::StorePassphrase]
        );
        assert_eq!(
            cycle_visible_login_field(&oauth_no_keyring, LoginField::Homeserver, true),
            LoginField::StorePassphrase
        );
        assert_eq!(
            cycle_visible_login_field(&oauth_no_keyring, LoginField::Homeserver, false),
            LoginField::StorePassphrase
        );

        let unlock_only = visible_login_fields(true, false, false);
        assert_eq!(unlock_only, vec![LoginField::StorePassphrase]);
        assert_eq!(
            cycle_visible_login_field(&unlock_only, LoginField::StorePassphrase, true),
            LoginField::StorePassphrase
        );

        // 3. Runtime keyring failure reveals manual passphrase while preserving has_saved_session;
        // Logout clears has_saved_session immediately.
        let mut info = SessionBootstrapInfo {
            has_saved_session: true,
            keyring_available: true,
            ..Default::default()
        };
        info.apply_runtime_keyring_failure();
        assert!(!info.keyring_available);
        assert!(info.has_saved_session);

        info.mark_session_cleared();
        assert!(!info.has_saved_session);
    }

    #[test]
    fn create_account_action_and_allowed_browser_url_rules() {
        let disc_create = HomeserverAuthDiscovery {
            input: "matrix.org".to_owned(),
            resolved_homeserver_url: "https://matrix-client.matrix.org".to_owned(),
            oauth_supported: true,
            oauth_issuer: Some("https://account.matrix.org".to_owned()),
            oauth_create_account_supported: true,
            account_management_url: Some("https://account.matrix.org/account".to_owned()),
            password_supported: false,
        };
        assert_eq!(
            resolve_create_account_action("matrix.org", Some(&disc_create)),
            CreateAccountAction::StartOAuthCreate
        );

        let disc_mgmt_only = HomeserverAuthDiscovery {
            oauth_create_account_supported: false,
            ..disc_create.clone()
        };
        assert_eq!(
            resolve_create_account_action("matrix.org", Some(&disc_mgmt_only)),
            CreateAccountAction::OpenUrl("https://account.matrix.org/account".to_owned())
        );

        assert_eq!(
            resolve_create_account_action("matrix.org", None),
            CreateAccountAction::OpenUrl("https://account.matrix.org/register".to_owned())
        );
        assert_eq!(
            resolve_create_account_action("https://chat.selfhosted.example", None),
            CreateAccountAction::OpenUrl("https://joinmatrix.org/servers/".to_owned())
        );

        assert!(is_allowed_browser_url(
            "https://account.matrix.org/register"
        ));
        assert!(is_allowed_browser_url("http://localhost:8008/authorize"));
        assert!(is_allowed_browser_url("http://127.0.0.1:41234/callback"));
        assert!(!is_allowed_browser_url("http://localhost.evil.com/phish"));
        assert!(!is_allowed_browser_url("http://127.0.0.1.evil.com/phish"));
        assert!(!is_allowed_browser_url("javascript:alert(1)"));
        assert!(!is_allowed_browser_url("https://example.org/a b"));

        assert_eq!(
            truncate_url_for_display("https://account.matrix.org/authorize?state=123456789", 24),
            "https://account.matri..."
        );
    }
}
