//! Windows Win32 `HWND_TOPMOST` / `HWND_NOTOPMOST` helper for pop-out windows.

use std::ffi::c_void;

use windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{
        SetWindowPos, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    },
};

/// Toggles `HWND_TOPMOST` on a live Win32 window without stealing focus or altering bounds.
#[allow(unsafe_code)]
pub fn set_win32_window_always_on_top(hwnd_raw: isize, enabled: bool) -> Result<(), String> {
    if hwnd_raw == 0 {
        return Err("Invalid Win32 HWND 0".to_owned());
    }
    let hwnd = HWND(hwnd_raw as *mut c_void);
    let insert_after = if enabled {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    };
    // SAFETY: `hwnd` is a non-zero live window handle sourced from `gpui::Window`'s
    // `HasWindowHandle` on the foreground thread; `SetWindowPos` only updates z-order
    // flags (`SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE`).
    unsafe {
        SetWindowPos(
            hwnd,
            Some(insert_after),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )
    }
    .map_err(|err| format!("SetWindowPos topmost toggle failed: {err}"))
}

#[cfg(test)]
mod tests {
    use super::set_win32_window_always_on_top;

    #[test]
    fn rejects_zero_hwnd() {
        assert!(set_win32_window_always_on_top(0, true).is_err());
        assert!(set_win32_window_always_on_top(0, false).is_err());
    }
}
