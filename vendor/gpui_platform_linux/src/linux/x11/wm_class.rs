//! Pure helper for formatting X11 `WM_CLASS` property payloads (`instance\0class\0`).
//!
//! Kept dependency-free so `tests/gpui_vendor_patches.rs` compiles and unit-tests it directly.

/// Formats an X11 `WM_CLASS` (`STRING`) property value as `instance\0class\0`.
///
/// Embedded NUL bytes are stripped so the two-string ICCCM payload cannot be split early.
/// Returns an empty `Vec` if no non-NUL bytes remain.
pub(crate) fn format_wm_class_property(app_id: &str) -> Vec<u8> {
    let cleaned_len = app_id.bytes().filter(|&b| b != 0).count();
    if cleaned_len == 0 {
        return Vec::new();
    }
    let mut data = Vec::with_capacity(cleaned_len * 2 + 2);
    data.extend(app_id.bytes().filter(|&b| b != 0));
    data.push(b'\0');
    data.extend(app_id.bytes().filter(|&b| b != 0));
    data.push(b'\0');
    data
}

#[cfg(test)]
mod tests {
    use super::format_wm_class_property;

    #[test]
    fn formats_nul_separated_and_terminated_instance_and_class() {
        assert_eq!(
            format_wm_class_property("dev.ratrix.Ratrix"),
            b"dev.ratrix.Ratrix\0dev.ratrix.Ratrix\0"
        );
    }

    #[test]
    fn strips_embedded_nul_bytes_and_skips_empty_values() {
        assert_eq!(
            format_wm_class_property("dev.ratrix\0.Ratrix"),
            b"dev.ratrix.Ratrix\0dev.ratrix.Ratrix\0"
        );
        assert!(format_wm_class_property("").is_empty());
        assert!(format_wm_class_property("\0\0").is_empty());
    }
}
