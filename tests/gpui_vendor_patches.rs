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

#[path = "../vendor/gpui_renderer_wgpu/src/backend_policy.rs"]
mod backend_policy;

#[path = "../vendor/gpui_renderer_wgpu/src/atlas_reclaim.rs"]
mod atlas_reclaim;
