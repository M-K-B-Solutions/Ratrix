//! Pure-safe X11 EWMH `_NET_WM_STATE_ABOVE` helper for pop-out windows.

use x11rb::{
    connection::Connection,
    protocol::xproto::{self, ConnectionExt as _},
    rust_connection::RustConnection,
};

const NET_WM_STATE_REMOVE: u32 = 0;
const NET_WM_STATE_ADD: u32 = 1;
const SOURCE_INDICATION_APPLICATION: u32 = 1;

/// Toggles EWMH `_NET_WM_STATE_ABOVE` on a live X11 window via the root window manager.
pub fn set_x11_window_always_on_top(window_id: u32, enabled: bool) -> Result<(), String> {
    if window_id == 0 {
        return Err("Invalid X11 window ID 0".to_owned());
    }
    let (conn, screen_num) = RustConnection::connect(None)
        .map_err(|err| format!("Failed connecting to X11 display: {err}"))?;
    let screen = conn
        .setup()
        .roots
        .get(screen_num)
        .ok_or_else(|| format!("X11 screen index {screen_num} unavailable"))?;
    let root = screen.root;

    let net_wm_state = conn
        .intern_atom(false, b"_NET_WM_STATE")
        .map_err(|err| format!("Failed interning _NET_WM_STATE: {err}"))?
        .reply()
        .map_err(|err| format!("Failed reading _NET_WM_STATE atom: {err}"))?
        .atom;
    let net_wm_state_above = conn
        .intern_atom(false, b"_NET_WM_STATE_ABOVE")
        .map_err(|err| format!("Failed interning _NET_WM_STATE_ABOVE: {err}"))?
        .reply()
        .map_err(|err| format!("Failed reading _NET_WM_STATE_ABOVE atom: {err}"))?
        .atom;

    let action = if enabled {
        NET_WM_STATE_ADD
    } else {
        NET_WM_STATE_REMOVE
    };
    let event = xproto::ClientMessageEvent::new(
        32,
        window_id,
        net_wm_state,
        [
            action,
            net_wm_state_above,
            0,
            SOURCE_INDICATION_APPLICATION,
            0,
        ],
    );
    conn.send_event(
        false,
        root,
        xproto::EventMask::SUBSTRUCTURE_REDIRECT | xproto::EventMask::SUBSTRUCTURE_NOTIFY,
        event,
    )
    .map_err(|err| format!("Failed sending _NET_WM_STATE_ABOVE message: {err}"))?;
    conn.flush()
        .map_err(|err| format!("Failed flushing X11 connection: {err}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::set_x11_window_always_on_top;

    #[test]
    fn rejects_zero_x11_window_id() {
        assert!(set_x11_window_always_on_top(0, true).is_err());
        assert!(set_x11_window_always_on_top(0, false).is_err());
    }
}
