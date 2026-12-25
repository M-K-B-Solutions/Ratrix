//! RATRIX PATCH (P02 D-2): Vulkan-first backend selection for window surfaces.
//!
//! Upstream creates every window's `wgpu::Instance` with `VULKAN | GL`. Enabling the GL
//! backend makes wgpu load and initialize EGL (on NVIDIA: `libnvidia-eglcore`, ~28 MiB RSS and
//! a GL context's worth of VRAM) even though the Vulkan adapter is the one selected.
//!
//! When `vulkan_first` is set (Linux), a Vulkan-only instance is tried first, rejecting CPU
//! (software) adapters so that a VM or headless X11/Xvfb environment does not pick `lavapipe`
//! ahead of a hardware GL driver or `llvmpipe`. If it yields no usable hardware Vulkan adapter,
//! a GL-only instance is tried next (avoiding a conflicting Vulkan XCB surface and preferring
//! `llvmpipe` over broken `lavapipe` on Mesa Xvfb), with software Vulkan as a last resort when
//! software adapters are allowed.
//!
//! Dependency-free on purpose: `tests/gpui_vendor_patches.rs` in the Ratrix workspace compiles
//! this exact file to run the tests below, because this vendored crate is not a workspace member.

/// The backends a `wgpu::Instance` is created with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BackendSet {
    /// `wgpu::Backends::VULKAN`: never initializes EGL.
    Vulkan,
    /// `wgpu::Backends::GL`: GL/EGL only, avoiding a conflicting Vulkan surface.
    Gl,
    /// `wgpu::Backends::VULKAN | wgpu::Backends::GL`: upstream's set.
    VulkanAndGl,
}

/// One way to create a GPU context for a window surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BackendAttempt {
    pub(crate) backends: BackendSet,
    /// Skip CPU adapters (`wgpu::DeviceType::Cpu`) for this attempt.
    pub(crate) reject_software: bool,
}

/// The attempts to make, in order. `reject_software` is the caller's own requirement (set
/// during device-loss recovery) and applies to every attempt.
pub(crate) fn surface_backend_attempts(
    vulkan_first: bool,
    reject_software: bool,
) -> Vec<BackendAttempt> {
    if vulkan_first {
        let mut attempts = vec![
            BackendAttempt {
                backends: BackendSet::Vulkan,
                reject_software: true,
            },
            BackendAttempt {
                backends: BackendSet::Gl,
                reject_software,
            },
        ];
        if !reject_software {
            attempts.push(BackendAttempt {
                backends: BackendSet::Vulkan,
                reject_software: false,
            });
        }
        attempts
    } else {
        vec![BackendAttempt {
            backends: BackendSet::VulkanAndGl,
            reject_software,
        }]
    }
}

/// Runs `attempt` for each entry until one succeeds, reporting each failure that is followed
/// by another attempt to `on_fallback`. Returns the last error if every attempt fails.
///
/// # Panics
/// If `attempts` is empty.
pub(crate) fn first_usable<T, E>(
    attempts: &[BackendAttempt],
    mut attempt: impl FnMut(BackendAttempt) -> Result<T, E>,
    mut on_fallback: impl FnMut(BackendAttempt, &E),
) -> Result<T, E> {
    let (last, earlier) = attempts.split_last().expect("at least one backend attempt");
    for &candidate in earlier {
        match attempt(candidate) {
            Ok(value) => return Ok(value),
            Err(error) => on_fallback(candidate, &error),
        }
    }
    attempt(*last)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VULKAN_HW_ONLY: BackendAttempt = BackendAttempt {
        backends: BackendSet::Vulkan,
        reject_software: true,
    };
    const VULKAN_ANY: BackendAttempt = BackendAttempt {
        backends: BackendSet::Vulkan,
        reject_software: false,
    };
    const GL_HW_ONLY: BackendAttempt = BackendAttempt {
        backends: BackendSet::Gl,
        reject_software: true,
    };
    const GL_ANY: BackendAttempt = BackendAttempt {
        backends: BackendSet::Gl,
        reject_software: false,
    };

    fn upstream(reject_software: bool) -> BackendAttempt {
        BackendAttempt {
            backends: BackendSet::VulkanAndGl,
            reject_software,
        }
    }

    #[test]
    fn vulkan_first_tries_hardware_vulkan_then_gl_then_software_vulkan() {
        assert_eq!(
            surface_backend_attempts(true, false),
            [VULKAN_HW_ONLY, GL_ANY, VULKAN_ANY]
        );
    }

    #[test]
    fn recovery_rejects_software_on_every_attempt() {
        assert_eq!(
            surface_backend_attempts(true, true),
            [VULKAN_HW_ONLY, GL_HW_ONLY]
        );
    }

    #[test]
    fn without_vulkan_first_only_the_upstream_path_runs() {
        assert_eq!(surface_backend_attempts(false, false), [upstream(false)]);
        assert_eq!(surface_backend_attempts(false, true), [upstream(true)]);
    }

    #[test]
    fn working_vulkan_never_creates_a_gl_instance() {
        let mut tried = Vec::new();
        let mut fallbacks = 0;
        let result: Result<&str, &str> = first_usable(
            &surface_backend_attempts(true, false),
            |a| {
                tried.push(a.backends);
                Ok("vulkan")
            },
            |_, _| fallbacks += 1,
        );
        assert_eq!(result, Ok("vulkan"));
        assert_eq!(tried, [BackendSet::Vulkan]);
        assert_eq!(fallbacks, 0);
    }

    #[test]
    fn missing_hardware_vulkan_falls_back_to_gl_before_software_vulkan() {
        let mut tried = Vec::new();
        let mut fallbacks = Vec::new();
        let result = first_usable(
            &surface_backend_attempts(true, false),
            |a| {
                tried.push(a);
                match a {
                    VULKAN_HW_ONLY => Err("no hardware Vulkan adapter"),
                    GL_ANY => Ok("llvmpipe"),
                    VULKAN_ANY => Ok("lavapipe"),
                    other => panic!("unexpected attempt: {other:?}"),
                }
            },
            |a, e: &&str| fallbacks.push((a, *e)),
        );
        assert_eq!(result, Ok("llvmpipe"));
        assert_eq!(tried, [VULKAN_HW_ONLY, GL_ANY]);
        assert_eq!(fallbacks, [(VULKAN_HW_ONLY, "no hardware Vulkan adapter")]);
    }

    #[test]
    fn missing_hardware_vulkan_and_gl_falls_back_to_software_vulkan() {
        let mut tried = Vec::new();
        let mut fallbacks = Vec::new();
        let result = first_usable(
            &surface_backend_attempts(true, false),
            |a| {
                tried.push(a);
                match a {
                    VULKAN_HW_ONLY => Err("no hardware Vulkan adapter"),
                    GL_ANY => Err("no GL/EGL adapter"),
                    VULKAN_ANY => Ok("lavapipe"),
                    other => panic!("unexpected attempt: {other:?}"),
                }
            },
            |a, e: &&str| fallbacks.push((a, *e)),
        );
        assert_eq!(result, Ok("lavapipe"));
        assert_eq!(tried, [VULKAN_HW_ONLY, GL_ANY, VULKAN_ANY]);
        assert_eq!(
            fallbacks,
            [
                (VULKAN_HW_ONLY, "no hardware Vulkan adapter"),
                (GL_ANY, "no GL/EGL adapter"),
            ]
        );
    }

    #[test]
    fn every_attempt_failing_returns_the_last_error() {
        let mut fallbacks = 0;
        let result: Result<(), String> = first_usable(
            &surface_backend_attempts(true, false),
            |a| {
                Err(format!(
                    "{:?}(reject_software={}) failed",
                    a.backends, a.reject_software
                ))
            },
            |_, _| fallbacks += 1,
        );
        assert_eq!(
            result,
            Err("Vulkan(reject_software=false) failed".to_owned())
        );
        assert_eq!(fallbacks, 2, "the final failure is returned, not reported");
    }
}
