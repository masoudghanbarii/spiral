//! spiral_core::platform — platform capability detection (issue #1514).
//!
//! Centralizes OS-specific feature support so the UI code does not
//! scatter `cfg(target_os)` checks. Each capability returns `true` when
//! the platform supports it, `false` when unsupported or unknown.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2). The platform layer (tray/badge code) queries these
//! capabilities and gracefully degrades when a feature is unavailable.

/// Whether the platform supports a tray icon with a dot overlay.
///
/// macOS supports tray icons natively; Linux and Windows vary by
/// desktop environment. When this returns `false`, the app should
/// fall back to taskbar/dock badge only, or show no indicator.
#[must_use]
pub fn supports_tray_dot() -> bool {
    cfg!(target_os = "macos")
}

/// Whether the platform supports setting a taskbar or dock unread count.
///
/// macOS supports dock badge counts. Windows and Linux vary by shell.
/// When this returns `false`, the app should show no numeric indicator.
#[must_use]
pub fn supports_taskbar_badge() -> bool {
    cfg!(target_os = "macos")
}

/// Whether the platform reports virtual-desktop visibility accurately.
///
/// When this returns `false`, the app should gate attention indicators
/// on focus state, never on visibility queries (pitfall from issue #1514).
/// macOS reports visibility across Spaces accurately; other platforms may
/// not.
#[must_use]
pub fn reliable_virtual_desktop_visibility() -> bool {
    cfg!(target_os = "macos")
}

/// Whether the platform supports focus-state tracking.
///
/// When this returns `false`, the app cannot detect window focus changes
/// and should show attention indicators regardless of focus state.
#[must_use]
pub fn supports_focus_tracking() -> bool {
    // All modern platforms support focus tracking; this is a placeholder
    // for future platforms that might not.
    true
}

/// A summary of the platform's attention-indicator capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlatformCapabilities {
    /// The platform supports a tray icon with a dot overlay.
    pub tray_dot: bool,
    /// The platform supports a taskbar/dock unread count badge.
    pub taskbar_badge: bool,
    /// The platform reports virtual-desktop visibility accurately.
    pub reliable_visibility: bool,
    /// The platform supports focus-state tracking.
    pub focus_tracking: bool,
}

impl PlatformCapabilities {
    /// Detect the current platform's capabilities.
    #[must_use]
    pub fn detect() -> Self {
        Self {
            tray_dot: supports_tray_dot(),
            taskbar_badge: supports_taskbar_badge(),
            reliable_visibility: reliable_virtual_desktop_visibility(),
            focus_tracking: supports_focus_tracking(),
        }
    }

    /// Whether any attention indicator is available on this platform.
    #[must_use]
    pub fn any_indicator(&self) -> bool {
        self.tray_dot || self.taskbar_badge
    }
}

impl Default for PlatformCapabilities {
    fn default() -> Self {
        Self::detect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_returns_capabilities() {
        let caps = PlatformCapabilities::detect();
        // Just verify the function runs and returns a struct; the actual
        // values depend on the target platform.
        let _ = caps;
    }

    #[test]
    fn capabilities_default_matches_detect() {
        let default = PlatformCapabilities::default();
        let detected = PlatformCapabilities::detect();
        assert_eq!(default, detected);
    }

    #[test]
    fn any_indicator_reflects_available_indicators() {
        let caps = PlatformCapabilities {
            tray_dot: false,
            taskbar_badge: false,
            reliable_visibility: false,
            focus_tracking: true,
        };
        assert!(!caps.any_indicator());

        let caps2 = PlatformCapabilities {
            tray_dot: true,
            taskbar_badge: false,
            reliable_visibility: false,
            focus_tracking: true,
        };
        assert!(caps2.any_indicator());
    }

    #[test]
    fn supports_functions_are_bools() {
        // Verify the capability functions return booleans (type check).
        let _ = supports_tray_dot();
        let _ = supports_taskbar_badge();
        let _ = reliable_virtual_desktop_visibility();
        let _ = supports_focus_tracking();
    }
}
