//! Screen idle timeout state machine (`no_std`).
//!
//! Tracks last user activity, turns the screen off after the configured timeout
//! (`SettingsView.screen-timeout-idx`), and signals wake-on-input so the caller
//! can restore the backlight and swallow the waking event.

/// Maps `SettingsView.screen-timeout-idx` to a timeout in milliseconds, or `None`
/// for "Never".
pub fn timeout_ms_for_idx(idx: i32) -> Option<u64> {
    match idx {
        0 => Some(30_000),  // 30s
        1 => Some(60_000),  // 60s (default)
        2 => Some(120_000), // 2m
        3 => Some(300_000), // 5m
        4 => Some(600_000), // 10m
        _ => None,          // 5 = Never (or out of range)
    }
}

/// Pure idle-timeout tracker.
#[derive(Clone, Debug)]
pub struct ScreenTimeout {
    last_activity_ms: u64,
    asleep: bool,
}

impl ScreenTimeout {
    pub fn new(now_ms: u64) -> Self {
        Self {
            last_activity_ms: now_ms,
            asleep: false,
        }
    }

    pub fn is_asleep(&self) -> bool {
        self.asleep
    }

    /// Records user input at `now_ms`.
    ///
    /// Returns `true` if this input woke the screen from sleep — callers should
    /// restore the backlight and swallow the waking event so it does not trigger
    /// an unintended tap or key press.
    pub fn record_activity(&mut self, now_ms: u64) -> bool {
        self.last_activity_ms = now_ms;
        if self.asleep {
            self.asleep = false;
            true
        } else {
            false
        }
    }

    /// Advances the timeout timer. Returns `true` on the single frame the screen
    /// transitions from awake to asleep.
    pub fn tick(&mut self, now_ms: u64, timeout_idx: i32, booting: bool) -> bool {
        if booting {
            self.last_activity_ms = now_ms;
            return false;
        }
        if self.asleep {
            return false;
        }
        let Some(limit_ms) = timeout_ms_for_idx(timeout_idx) else {
            return false;
        };
        if now_ms.saturating_sub(self.last_activity_ms) >= limit_ms {
            self.asleep = true;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_indices_match_settings_labels() {
        assert_eq!(timeout_ms_for_idx(0), Some(30_000));
        assert_eq!(timeout_ms_for_idx(1), Some(60_000));
        assert_eq!(timeout_ms_for_idx(2), Some(120_000));
        assert_eq!(timeout_ms_for_idx(3), Some(300_000));
        assert_eq!(timeout_ms_for_idx(4), Some(600_000));
        assert_eq!(timeout_ms_for_idx(5), None);
    }

    #[test]
    fn sleeps_after_idle_and_wakes_on_activity() {
        let mut st = ScreenTimeout::new(1_000);
        assert!(!st.tick(30_999, 0, false));
        assert!(!st.is_asleep());

        // Hits 30 s idle -> transitions once.
        assert!(st.tick(31_000, 0, false));
        assert!(st.is_asleep());
        // Already asleep -> does not re-trigger.
        assert!(!st.tick(40_000, 0, false));

        // Activity wakes it and reports `true` so caller swallows the event.
        assert!(st.record_activity(41_000));
        assert!(!st.is_asleep());
        // Subsequent activity while awake returns `false`.
        assert!(!st.record_activity(42_000));
    }

    #[test]
    fn never_timeout_stays_awake() {
        let mut st = ScreenTimeout::new(0);
        assert!(!st.tick(10_000_000, 5, false));
        assert!(!st.is_asleep());
    }

    #[test]
    fn booting_defers_idle_timer() {
        let mut st = ScreenTimeout::new(0);
        assert!(!st.tick(60_000, 0, true));
        assert!(!st.is_asleep());
        // Only 10 s after boot finished -> still awake for a 30 s timeout.
        assert!(!st.tick(70_000, 0, false));
        assert!(st.tick(90_000, 0, false));
    }
}
