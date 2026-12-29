//! Extensible interactive taskbar/desktop widgets decoupled from upstream metric collectors.
//!
//! Designed so custom quick-toggle tools (such as screen display timeout or future cooling/fan
//! profile controls) live in one isolated module with minimal hooks into upstream files.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Custom interactive widgets registered in the monitor editor and clickable on the taskbar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CustomWidget {
    /// Toggles Windows display power-down timeout between 1 minute and 30 minutes.
    ScreenTimeout,
}

impl CustomWidget {
    /// Metric/reading key matching `monitor_projection::metric_key`.
    pub const fn key(self) -> &'static str {
        match self {
            Self::ScreenTimeout => "screenTimeout",
        }
    }
}

/// Identifies whether a taskbar `Target::Reading(key)` belongs to an interactive custom widget.
///
/// Ordinary monitoring metrics return `None` and continue to use Argus's standard click behavior
/// (toggling the main window).
pub fn parse_interactive_target(reading_key: &str) -> Option<CustomWidget> {
    let base = reading_key.split('@').next().unwrap_or(reading_key);
    match base {
        "screenTimeout" => Some(CustomWidget::ScreenTimeout),
        _ => None,
    }
}

/// Handles a left-click on an interactive taskbar widget and refreshes its cached display value.
pub fn handle_widget_key_click(reading_key: &str) -> bool {
    let Some(widget) = parse_interactive_target(reading_key) else {
        return false;
    };
    handle_click(widget)
}

/// Executes the primary click action for a custom interactive widget.
pub fn handle_click(widget: CustomWidget) -> bool {
    match widget {
        CustomWidget::ScreenTimeout => toggle_screen_timeout().is_some(),
    }
}

const CACHE_TTL: Duration = Duration::from_secs(2);
const SHORT_TIMEOUT_MIN: u32 = 1;
const LONG_TIMEOUT_MIN: u32 = 30;

struct TimeoutCache {
    minutes: Option<u32>,
    refreshed_at: Instant,
}

static SCREEN_TIMEOUT_CACHE: Mutex<Option<TimeoutCache>> = Mutex::new(None);

/// Computes the next screen-off timeout (minutes) when toggling between 1 min and 30 min.
pub const fn next_screen_timeout_minutes(current: Option<u32>) -> u32 {
    match current {
        Some(SHORT_TIMEOUT_MIN) => LONG_TIMEOUT_MIN,
        _ => SHORT_TIMEOUT_MIN,
    }
}

/// Formats screen-off timeout minutes into a compact taskbar value string.
pub fn format_screen_timeout(minutes: Option<u32>) -> String {
    match minutes {
        Some(0) => "∞".to_owned(),
        Some(m) => format!("{m}m"),
        None => "—".to_owned(),
    }
}

/// Returns the compact display text for the screen timeout widget (cached briefly for 1s polling).
pub fn screen_timeout_text() -> String {
    format_screen_timeout(cached_screen_timeout_minutes())
}

/// Invalidates the cached timeout so the next projection immediately reflects external/manual edits.
pub fn invalidate_screen_timeout_cache() {
    if let Ok(mut slot) = SCREEN_TIMEOUT_CACHE.lock() {
        *slot = None;
    }
}

fn cached_screen_timeout_minutes() -> Option<u32> {
    let now = Instant::now();
    if let Ok(slot) = SCREEN_TIMEOUT_CACHE.lock()
        && let Some(cached) = slot.as_ref()
        && now.saturating_duration_since(cached.refreshed_at) < CACHE_TTL
    {
        return cached.minutes;
    }
    let fresh = read_screen_timeout_minutes();
    if let Ok(mut slot) = SCREEN_TIMEOUT_CACHE.lock() {
        *slot = Some(TimeoutCache {
            minutes: fresh,
            refreshed_at: now,
        });
    }
    fresh
}

/// Toggles the active Windows power scheme's video idle timeout between 1 minute and 30 minutes.
pub fn toggle_screen_timeout() -> Option<u32> {
    let current = read_screen_timeout_minutes();
    let target = next_screen_timeout_minutes(current);
    if write_screen_timeout_minutes(target) {
        if let Ok(mut slot) = SCREEN_TIMEOUT_CACHE.lock() {
            *slot = Some(TimeoutCache {
                minutes: Some(target),
                refreshed_at: Instant::now(),
            });
        }
        log::info!(
            "custom_widget: toggled screen_timeout {:?} -> {}m",
            current,
            target
        );
        Some(target)
    } else {
        invalidate_screen_timeout_cache();
        None
    }
}

#[cfg(windows)]
fn read_screen_timeout_minutes() -> Option<u32> {
    use windows::Win32::Foundation::{ERROR_SUCCESS, HLOCAL, LocalFree};
    use windows::Win32::System::Power::{
        GetSystemPowerStatus, PowerGetActiveScheme, PowerReadACValueIndex, PowerReadDCValueIndex,
        SYSTEM_POWER_STATUS,
    };
    use windows::Win32::System::SystemServices::{
        GUID_VIDEO_POWERDOWN_TIMEOUT, GUID_VIDEO_SUBGROUP,
    };
    use windows::core::GUID;

    unsafe {
        let mut scheme: *mut GUID = std::ptr::null_mut();
        if PowerGetActiveScheme(None, &mut scheme) != ERROR_SUCCESS || scheme.is_null() {
            return None;
        }
        let mut power_status = SYSTEM_POWER_STATUS::default();
        let on_battery = GetSystemPowerStatus(&mut power_status).is_ok()
            && power_status.ACLineStatus == 0;
        let mut seconds: u32 = 0;
        let status = if on_battery {
            PowerReadDCValueIndex(
                None,
                Some(scheme),
                Some(&GUID_VIDEO_SUBGROUP),
                Some(&GUID_VIDEO_POWERDOWN_TIMEOUT),
                &mut seconds,
            )
        } else {
            PowerReadACValueIndex(
                None,
                Some(scheme),
                Some(&GUID_VIDEO_SUBGROUP),
                Some(&GUID_VIDEO_POWERDOWN_TIMEOUT),
                &mut seconds,
            )
            .0
        };
        let _ = LocalFree(Some(HLOCAL(scheme.cast())));
        if status != ERROR_SUCCESS.0 {
            return None;
        }
        Some((seconds + 30) / 60)
    }
}

#[cfg(windows)]
fn write_screen_timeout_minutes(minutes: u32) -> bool {
    use windows::Win32::Foundation::{ERROR_SUCCESS, HLOCAL, LocalFree};
    use windows::Win32::System::Power::{
        PowerGetActiveScheme, PowerSetActiveScheme, PowerWriteACValueIndex, PowerWriteDCValueIndex,
    };
    use windows::Win32::System::SystemServices::{
        GUID_VIDEO_POWERDOWN_TIMEOUT, GUID_VIDEO_SUBGROUP,
    };
    use windows::core::GUID;

    let seconds = minutes.saturating_mul(60);
    unsafe {
        let mut scheme: *mut GUID = std::ptr::null_mut();
        if PowerGetActiveScheme(None, &mut scheme) != ERROR_SUCCESS || scheme.is_null() {
            return false;
        }
        let ac_ok = PowerWriteACValueIndex(
            None,
            scheme,
            Some(&GUID_VIDEO_SUBGROUP),
            Some(&GUID_VIDEO_POWERDOWN_TIMEOUT),
            seconds,
        ) == ERROR_SUCCESS;
        let dc_ok = PowerWriteDCValueIndex(
            None,
            scheme,
            Some(&GUID_VIDEO_SUBGROUP),
            Some(&GUID_VIDEO_POWERDOWN_TIMEOUT),
            seconds,
        ) == ERROR_SUCCESS.0;
        let apply_ok = PowerSetActiveScheme(None, Some(scheme)) == ERROR_SUCCESS;
        let _ = LocalFree(Some(HLOCAL(scheme.cast())));
        if !ac_ok || !dc_ok || !apply_ok {
            log::warn!(
                "custom_widget: write screen_timeout failed ac_ok={ac_ok} dc_ok={dc_ok} apply_ok={apply_ok}"
            );
            return false;
        }
        true
    }
}

#[cfg(not(windows))]
fn read_screen_timeout_minutes() -> Option<u32> {
    None
}

#[cfg(not(windows))]
fn write_screen_timeout_minutes(_minutes: u32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggles_between_one_and_thirty_minutes() {
        assert_eq!(next_screen_timeout_minutes(Some(1)), 30);
        assert_eq!(next_screen_timeout_minutes(Some(30)), 1);
        assert_eq!(next_screen_timeout_minutes(Some(0)), 1);
        assert_eq!(next_screen_timeout_minutes(Some(15)), 1);
        assert_eq!(next_screen_timeout_minutes(None), 1);
    }

    #[test]
    fn formats_compact_timeout_labels() {
        assert_eq!(format_screen_timeout(Some(1)), "1m");
        assert_eq!(format_screen_timeout(Some(30)), "30m");
        assert_eq!(format_screen_timeout(Some(0)), "∞");
        assert_eq!(format_screen_timeout(None), "—");
    }

    #[test]
    fn identifies_only_registered_interactive_targets() {
        assert_eq!(
            parse_interactive_target("screenTimeout"),
            Some(CustomWidget::ScreenTimeout)
        );
        assert_eq!(parse_interactive_target("cpu"), None);
        assert_eq!(parse_interactive_target("uptime"), None);
        assert_eq!(parse_interactive_target("gpu@0"), None);
    }
}
