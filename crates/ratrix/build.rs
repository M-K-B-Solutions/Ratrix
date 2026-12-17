//! Build script for the `ratrix` binary.
//!
//! Windows targets only: embeds `assets/icons/ratrix.ico` (resource ID 1, also loaded by GPUI for
//! the window/taskbar icon) and a `VERSIONINFO` block into `ratrix.exe`. Resource compilation
//! goes through `embed-resource`, the same crate and toolchain path GPUI already uses for its
//! application manifest: `rc.exe` on MSVC hosts, `llvm-rc` under cargo-xwin. Every other target
//! is a no-op, so Linux builds never need a resource compiler.

use std::{env, fs, path::PathBuf};

#[path = "build_support/windows_resource.rs"]
mod windows_resource;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build_support/windows_resource.rs");

    // Build scripts run on the host: the *target* OS comes from Cargo, never from `cfg!`.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .and_then(|crates_dir| crates_dir.parent())
        .expect("crates/ratrix lives two levels below the workspace root");
    // Joined, not canonicalized: `canonicalize` yields `\\?\` verbatim paths on Windows hosts.
    let icon_path = workspace_root
        .join("assets")
        .join("icons")
        .join("ratrix.ico");
    println!("cargo:rerun-if-changed={}", icon_path.display());
    assert!(
        icon_path.is_file(),
        "missing Windows app icon {}",
        icon_path.display()
    );

    let parse_part = |key: &str| -> u16 {
        env::var(key)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("{key} must be a u16"))
    };
    let display = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION");
    let version = windows_resource::ResourceVersion {
        major: parse_part("CARGO_PKG_VERSION_MAJOR"),
        minor: parse_part("CARGO_PKG_VERSION_MINOR"),
        patch: parse_part("CARGO_PKG_VERSION_PATCH"),
        display: &display,
    };

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let rc_path = out_dir.join("ratrix.rc");
    let icon_str = icon_path
        .to_str()
        .expect("workspace path must be valid UTF-8 for the resource compiler");
    fs::write(
        &rc_path,
        windows_resource::render_resource_script(icon_str, &version),
    )
    .expect("write ratrix.rc");

    embed_resource::compile_for(&rc_path, ["ratrix"], embed_resource::NONE)
        .manifest_required()
        .unwrap_or_else(|err| {
            panic!(
                "failed to embed ratrix.exe icon/VERSIONINFO ({err}); \
                 MSVC needs rc.exe from the Windows SDK, cargo-xwin needs llvm-rc on PATH"
            )
        });
}
