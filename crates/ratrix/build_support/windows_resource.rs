//! Pure renderer for the `ratrix.exe` Windows resource script (`ICON` + `VERSIONINFO`).
//!
//! Shared by `build.rs` (via `#[path]`) and the `ratrix` unit tests. The script uses numeric
//! constants instead of `#include <winver.h>` so `llvm-rc` (cargo-xwin) and `rc.exe` (MSVC)
//! compile it without Windows SDK headers.

/// Resource ID for the application icon group. GPUI's Windows platform loads `IMAGE_ICON` ID 1
/// for its window class, and Explorer shows the lowest-numbered icon group as the `.exe` icon.
pub const APP_ICON_RESOURCE_ID: u16 = 1;

/// Version data embedded into `VS_VERSIONINFO`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceVersion<'a> {
    pub major: u16,
    pub minor: u16,
    pub patch: u16,
    /// Full SemVer display string (e.g. `0.3.3` or `0.4.0-rc.1`).
    pub display: &'a str,
}

/// Renders a `.rc` file that embeds `icon_path` as icon group 1 plus a `VERSIONINFO` block.
pub fn render_resource_script(icon_path: &str, version: &ResourceVersion<'_>) -> String {
    let quad = format!("{},{},{},0", version.major, version.minor, version.patch);
    let display = rc_string(version.display);
    let icon = rc_string(&normalize_rc_path(icon_path));
    format!(
        "\
{APP_ICON_RESOURCE_ID} ICON {icon}

1 VERSIONINFO
FILEVERSION {quad}
PRODUCTVERSION {quad}
FILEFLAGSMASK 0x3FL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK \"StringFileInfo\"
    BEGIN
        BLOCK \"040904B0\"
        BEGIN
            VALUE \"CompanyName\", \"M-K-B-Solutions\"
            VALUE \"FileDescription\", \"Ratrix\"
            VALUE \"FileVersion\", {display}
            VALUE \"InternalName\", \"ratrix\"
            VALUE \"LegalCopyright\", \"Licensed under MIT OR Apache-2.0\"
            VALUE \"OriginalFilename\", \"ratrix.exe\"
            VALUE \"ProductName\", \"Ratrix\"
            VALUE \"ProductVersion\", {display}
        END
    END
    BLOCK \"VarFileInfo\"
    BEGIN
        VALUE \"Translation\", 0x409, 1200
    END
END
"
    )
}

/// Uses `/` separators: `\` is an escape character inside `.rc` string literals and inside the
/// C preprocessor pass `embed-resource` runs before `llvm-rc`. Win32 file APIs accept `/`.
pub fn normalize_rc_path(path: &str) -> String {
    path.replace('\\', "/")
}

/// Quotes `value` as an `.rc` string literal (`"` is escaped by doubling it).
pub fn rc_string(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    const VERSION: ResourceVersion<'static> = ResourceVersion {
        major: 0,
        minor: 3,
        patch: 3,
        display: "0.3.3",
    };

    #[test]
    fn script_embeds_icon_group_one_and_version_quad() {
        let script = render_resource_script("D:\\a\\ratrix\\assets\\icons\\ratrix.ico", &VERSION);
        assert!(script.starts_with("1 ICON \"D:/a/ratrix/assets/icons/ratrix.ico\"\n"));
        assert!(script.contains("FILEVERSION 0,3,3,0\n"));
        assert!(script.contains("PRODUCTVERSION 0,3,3,0\n"));
        assert!(script.contains("VALUE \"CompanyName\", \"M-K-B-Solutions\"\n"));
        assert!(script.contains("VALUE \"FileVersion\", \"0.3.3\"\n"));
        assert!(script.contains("VALUE \"ProductVersion\", \"0.3.3\"\n"));
        assert!(script.contains("VALUE \"ProductName\", \"Ratrix\"\n"));
        assert!(script.contains("VALUE \"OriginalFilename\", \"ratrix.exe\"\n"));
        // VOS_NT_WINDOWS32 / VFT_APP as numeric literals: no SDK header includes.
        assert!(script.contains("FILEOS 0x40004L\n"));
        assert!(script.contains("FILETYPE 0x1L\n"));
        assert!(!script.contains("#include"));
        assert!(
            !script.contains('\\'),
            "no backslashes may reach rc string literals"
        );
        assert_eq!(
            script.matches("BEGIN").count(),
            script.matches("END").count()
        );
    }

    #[test]
    fn prerelease_display_version_keeps_numeric_quad() {
        let script = render_resource_script(
            "/build/assets/icons/ratrix.ico",
            &ResourceVersion {
                major: 0,
                minor: 4,
                patch: 0,
                display: "0.4.0-rc.1",
            },
        );
        assert!(script.contains("FILEVERSION 0,4,0,0\n"));
        assert!(script.contains("VALUE \"ProductVersion\", \"0.4.0-rc.1\"\n"));
    }

    #[test]
    fn rc_string_escapes_quotes_by_doubling() {
        assert_eq!(rc_string("plain"), "\"plain\"");
        assert_eq!(rc_string("a\"b"), "\"a\"\"b\"");
        assert_eq!(normalize_rc_path("C:\\x\\y.ico"), "C:/x/y.ico");
    }
}
