/// Determines whether the shared Linux `WgpuContext` can be dropped when a window closes.
///
/// Releasing it once no windows remain drops the Vulkan device, queue, and driver FDs while
/// Ratrix sits hidden in the system tray; `WgpuRenderer::new` recreates it lazily on reopen.
#[inline]
pub(crate) fn should_release_gpu_context_on_window_drop(remaining_windows: usize) -> bool {
    remaining_windows == 0
}

#[cfg(test)]
mod tests {
    use super::should_release_gpu_context_on_window_drop;

    #[test]
    fn releases_gpu_context_only_when_no_windows_remain() {
        assert!(should_release_gpu_context_on_window_drop(0));
        assert!(!should_release_gpu_context_on_window_drop(1));
        assert!(!should_release_gpu_context_on_window_drop(3));
    }
}
