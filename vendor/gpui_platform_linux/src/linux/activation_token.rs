//! RATRIX PATCH: thread-safe external `xdg_activation_v1` token handoff.
//!
//! Allows Linux StatusNotifierItem tray clicks (`ksni::current_xdg_activation_token()`) to pass a
//! compositor-issued `xdg_activation_v1` token into GPUI's Wayland backend without calling
//! `std::env::set_var` (which is racy/unsafe in multi-threaded processes).
//!
//! Dependency-free on purpose: `tests/gpui_vendor_patches.rs` in the Ratrix workspace compiles
//! this exact file to run the unit tests below, because this vendored crate is not a workspace
//! member.

use std::sync::Mutex;

static PENDING_ACTIVATION_TOKEN: Mutex<Option<String>> = Mutex::new(None);

/// Stages or clears a one-shot external `xdg_activation_v1` token for the next Wayland window
/// open or activation. Empty or whitespace-only tokens are normalized to `None`.
pub fn set_pending_activation_token(token: Option<String>) {
    let normalized = normalize_activation_token(token);
    let mut guard = match PENDING_ACTIVATION_TOKEN.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    *guard = normalized;
}

/// Consumes and clears the staged external `xdg_activation_v1` token, if any.
pub fn take_pending_activation_token() -> Option<String> {
    let mut guard = match PENDING_ACTIVATION_TOKEN.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.take()
}

pub(crate) fn normalize_activation_token(token: Option<String>) -> Option<String> {
    token.and_then(|raw| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else if trimmed.len() == raw.len() {
            Some(raw)
        } else {
            Some(trimmed.to_owned())
        }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    // Serialize tests sharing the process-global PENDING_ACTIVATION_TOKEN slot.
    static TEST_GUARD: Mutex<()> = Mutex::new(());

    #[test]
    fn pending_activation_token_is_one_shot_and_thread_safe() {
        let _lock = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        set_pending_activation_token(None);
        assert_eq!(take_pending_activation_token(), None);

        set_pending_activation_token(Some("kwin-token-123".to_owned()));
        assert_eq!(
            take_pending_activation_token(),
            Some("kwin-token-123".to_owned())
        );
        // Second take must return None so tokens are never replayed.
        assert_eq!(take_pending_activation_token(), None);
    }

    #[test]
    fn pending_activation_token_normalizes_blank_and_replaces_stale() {
        let _lock = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        set_pending_activation_token(Some("   \t\n  ".to_owned()));
        assert_eq!(take_pending_activation_token(), None);

        set_pending_activation_token(Some("first-token".to_owned()));
        set_pending_activation_token(Some("  second-token  ".to_owned()));
        assert_eq!(
            take_pending_activation_token(),
            Some("second-token".to_owned())
        );

        set_pending_activation_token(Some("cleared-later".to_owned()));
        set_pending_activation_token(None);
        assert_eq!(take_pending_activation_token(), None);
    }
}
