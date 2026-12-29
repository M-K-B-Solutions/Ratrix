//! Unit tests for Ratrix's vendored GPUI Linux patches (`vendor/*/RATRIX_PATCH.md`).
//!
//! The vendored crates are not workspace members, and their upstream test modules need Zed's
//! GPUI `test-support` setup, so `cargo test -p <crate>` cannot run them here. Each patch keeps
//! its logic in a dependency-free file that the vendored crate compiles as a module; this test
//! target compiles the same files unchanged, so their `#[cfg(test)]` modules run as part of
//! `cargo test --workspace`.
#![cfg(target_os = "linux")]

#[path = "../vendor/gpui_platform_linux/src/linux/worker_pool.rs"]
mod worker_pool;

#[path = "../vendor/gpui_platform_linux/src/linux/activation_token.rs"]
mod activation_token;

#[path = "../vendor/gpui_platform_linux/src/linux/gpu_lifecycle.rs"]
mod gpu_lifecycle;

#[path = "../vendor/gpui_platform_linux/src/linux/x11/wm_class.rs"]
mod x11_wm_class;

#[path = "../vendor/gpui_renderer_wgpu/src/backend_policy.rs"]
mod backend_policy;

#[path = "../vendor/gpui_renderer_wgpu/src/atlas_reclaim.rs"]
mod atlas_reclaim;

#[test]
fn wayland_external_activation_token_patch_is_wired_without_set_var() {
    let crate_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .join("vendor/gpui_platform_linux");

    let root_src = std::fs::read_to_string(crate_root.join("src/gpui_platform_linux.rs"))
        .expect("read gpui_platform_linux.rs");
    assert!(
        root_src.contains("set_pending_activation_token"),
        "gpui_platform_linux must re-export set_pending_activation_token"
    );

    let token_src = std::fs::read_to_string(crate_root.join("src/linux/activation_token.rs"))
        .expect("read activation_token.rs");
    assert!(
        token_src.contains("Mutex<Option<String>>"),
        "activation_token.rs must store the staged token in a thread-safe Mutex"
    );
    let has_set_var_call = token_src
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("//"))
        .any(|line| line.contains("set_var"));
    assert!(
        !has_set_var_call,
        "activation_token.rs must never call std::env::set_var"
    );

    let client_src = std::fs::read_to_string(crate_root.join("src/linux/wayland/client.rs"))
        .expect("read wayland/client.rs");
    assert!(
        client_src.contains("crate::linux::take_pending_activation_token()"),
        "WaylandClient::open_window / consume_startup_activation_token must consume pending external activation tokens"
    );
    assert!(
        client_src.contains("consume_startup_activation_token(&window.0.surface())"),
        "WaylandClient::open_window must invoke consume_startup_activation_token for toplevels"
    );

    let window_src = std::fs::read_to_string(crate_root.join("src/linux/wayland/window.rs"))
        .expect("read wayland/window.rs");
    assert!(
        window_src.contains("crate::linux::take_pending_activation_token()"),
        "WaylandWindow::activate() must consume pending external activation tokens"
    );
    assert!(
        window_src.contains("activation.activate(external_token, &state.surface)"),
        "WaylandWindow::activate() must activate directly with the staged external token"
    );

    let patch_doc =
        std::fs::read_to_string(crate_root.join("RATRIX_PATCH.md")).expect("read RATRIX_PATCH.md");
    assert!(
        patch_doc.contains("set_pending_activation_token"),
        "RATRIX_PATCH.md must document the external activation token patch"
    );
}

#[test]
fn x11_wm_class_is_emitted_on_create_and_flushed_on_set_app_id() {
    let crate_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .join("vendor/gpui_platform_linux");

    let x11_mod =
        std::fs::read_to_string(crate_root.join("src/linux/x11.rs")).expect("read x11.rs");
    assert!(
        x11_mod.contains("mod wm_class;"),
        "x11.rs must declare mod wm_class"
    );

    let x11_window = std::fs::read_to_string(crate_root.join("src/linux/x11/window.rs"))
        .expect("read x11/window.rs");

    let new_idx = x11_window
        .find("impl X11WindowState {\n    pub fn new(")
        .expect("find X11WindowState::new");
    let flush_idx = x11_window[new_idx..]
        .find("xcb_flush(xcb);")
        .expect("find initial xcb_flush(xcb) in X11WindowState::new")
        + new_idx;
    let create_section = &x11_window[new_idx..flush_idx];
    assert!(
        create_section.contains("params.app_id.as_deref()"),
        "X11WindowState::new must inspect params.app_id before initial flush"
    );
    assert!(
        create_section.contains("super::wm_class::format_wm_class_property(app_id)"),
        "X11WindowState::new must format WM_CLASS via format_wm_class_property"
    );
    assert!(
        create_section.contains("xproto::AtomEnum::WM_CLASS"),
        "X11WindowState::new must write xproto::AtomEnum::WM_CLASS before initial flush"
    );

    let set_app_id_idx = x11_window
        .find("fn set_app_id(&mut self, app_id: &str)")
        .expect("find set_app_id");
    let map_window_idx = x11_window[set_app_id_idx..]
        .find("fn map_window(&mut self)")
        .expect("find map_window")
        + set_app_id_idx;
    let set_app_id_body = &x11_window[set_app_id_idx..map_window_idx];
    assert!(
        set_app_id_body.contains("super::wm_class::format_wm_class_property(app_id)"),
        "X11Window::set_app_id must reuse format_wm_class_property"
    );
    assert!(
        set_app_id_body.contains("xcb_flush(&self.0.xcb);"),
        "X11Window::set_app_id must flush WM_CLASS updates immediately"
    );

    let patch_doc =
        std::fs::read_to_string(crate_root.join("RATRIX_PATCH.md")).expect("read RATRIX_PATCH.md");
    assert!(
        patch_doc.contains("format_wm_class_property"),
        "RATRIX_PATCH.md must document the X11 WM_CLASS patch"
    );
}

#[test]
fn linux_clients_preserve_compositor_gpu_across_tray_restore() {
    let crate_root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../vendor/gpui_platform_linux");
    let wayland_client = std::fs::read_to_string(crate_root.join("src/linux/wayland/client.rs"))
        .expect("read wayland client.rs");
    let x11_client = std::fs::read_to_string(crate_root.join("src/linux/x11/client.rs"))
        .expect("read x11 client.rs");
    assert!(
        !wayland_client.contains("state.compositor_gpu.take()"),
        "WaylandClient::open_window must copy state.compositor_gpu instead of .take()"
    );
    assert!(
        !x11_client.contains("state.compositor_gpu.take()"),
        "X11Client::open_window must copy state.compositor_gpu instead of .take()"
    );
    let patch_doc =
        std::fs::read_to_string(crate_root.join("RATRIX_PATCH.md")).expect("read RATRIX_PATCH.md");
    assert!(
        patch_doc.contains("compositor_gpu"),
        "RATRIX_PATCH.md must document preserving compositor_gpu across tray restore"
    );
}

#[test]
fn wgpu_renderer_enforces_hardware_first_policy_logging_and_active_adapter_telemetry() {
    let crate_root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../vendor/gpui_renderer_wgpu");
    let wgpu_context = std::fs::read_to_string(crate_root.join("src/wgpu_context.rs"))
        .expect("read wgpu_context.rs");
    let wgpu_renderer = std::fs::read_to_string(crate_root.join("src/wgpu_renderer.rs"))
        .expect("read wgpu_renderer.rs");
    let patch_doc =
        std::fs::read_to_string(crate_root.join("RATRIX_PATCH.md")).expect("read RATRIX_PATCH.md");

    assert!(
        wgpu_context.contains("pub fn active_gpu_adapter_info() -> Option<ActiveGpuAdapterInfo>"),
        "wgpu_context.rs must export active_gpu_adapter_info()"
    );
    assert!(
        wgpu_context.contains("crate::backend_policy::is_software_adapter("),
        "wgpu_context.rs must classify software adapters via backend_policy::is_software_adapter"
    );
    assert!(
        wgpu_context.contains("crate::backend_policy::adapter_sort_key("),
        "wgpu_context.rs must rank adapters via backend_policy::adapter_sort_key"
    );
    assert!(
        wgpu_context.contains("driver={:?}, driver_info={:?}"),
        "wgpu_context.rs must log driver and driver_info for enumerated and selected adapters"
    );
    assert!(
        wgpu_renderer.contains("crate::wgpu_context::is_software_wgpu_adapter_info(adapter_info)"),
        "WgpuRenderer::gpu_specs must use software-name-aware classification"
    );
    assert!(
        patch_doc.contains("v0.5.0 M1") && patch_doc.contains("active_gpu_adapter_info"),
        "vendor/gpui_renderer_wgpu/RATRIX_PATCH.md must document v0.5.0 M1 changes"
    );

    let linux_platform_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../vendor/gpui_platform_linux/src/gpui_platform_linux.rs");
    let linux_platform =
        std::fs::read_to_string(linux_platform_root).expect("read gpui_platform_linux.rs");
    assert!(
        linux_platform.contains("active_gpu_adapter_info"),
        "gpui_platform_linux must re-export active_gpu_adapter_info"
    );
}
