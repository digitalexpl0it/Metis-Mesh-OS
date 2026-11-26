//! Battery history statistics and graph geometry (no_std + alloc).
//!
//! Samples are recorded at a fixed interval by the power manager. The same
//! functions drive the Battery Stats overlay in the UI and can be reused on
//! device once real history is persisted.

use alloc::string::String;
use core::fmt::Write;

/// One recorded interval of battery and power-state history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatterySample {
    /// State of charge, 0..=100 (already calibrated).
    pub pct: u8,
    /// Charger was connected during this interval.
    pub charging: bool,
    /// CPU left deep sleep during this interval.
    pub awake: bool,
    /// Display was lit during this interval.
    pub screen_on: bool,
}

/// Aggregate power-state statistics over a sample window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BatteryStats {
    /// Number of sleep -> awake transitions (wake-ups).
    pub awake_cycles: u32,
    /// Percentage of intervals with the display lit, rounded.
    pub screen_on_pct: u8,
    /// Percentage of intervals spent in deep sleep, rounded.
    pub sleep_pct: u8,
}

/// Computes wake-up count, screen-on share, and sleep share for `samples`.
///
/// An empty window yields all zeros instead of dividing by zero.
pub fn compute_stats(samples: &[BatterySample]) -> BatteryStats {
    let total = samples.len() as u32;
    if total == 0 {
        return BatteryStats::default();
    }

    let mut awake_cycles = 0u32;
    let mut screen_on = 0u32;
    let mut asleep = 0u32;
    let mut prev_awake = false;

    for s in samples {
        if s.awake && !prev_awake {
            awake_cycles += 1;
        }
        prev_awake = s.awake;
        if s.screen_on {
            screen_on += 1;
        }
        if !s.awake {
            asleep += 1;
        }
    }

    BatteryStats {
        awake_cycles,
        screen_on_pct: percent(screen_on, total),
        sleep_pct: percent(asleep, total),
    }
}

/// Rounded integer percentage of `part / whole`, clamped to 0..=100.
/// `whole` must be non-zero (callers guarantee this).
fn percent(part: u32, whole: u32) -> u8 {
    ((part * 100 + whole / 2) / whole).min(100) as u8
}

/// Builds an SVG-style polyline path for the battery percentage over the window.
///
/// `width` and `height` are the plot area in logical pixels. The y-axis maps
/// 100% to `y = 0` (top edge) and 0% to `y = height` (bottom edge).
pub fn graph_path(samples: &[BatterySample], width: f32, height: f32) -> String {
    let mut line = String::new();
    let count = samples.len();
    if count == 0 {
        return line;
    }

    let step = if count > 1 {
        width / (count - 1) as f32
    } else {
        0.0
    };

    for (i, s) in samples.iter().enumerate() {
        let x = i as f32 * step;
        let y = height - (f32::from(s.pct.min(100)) / 100.0) * height;
        let cmd = if i == 0 { 'M' } else { 'L' };
        let _ = write!(line, "{cmd} {x:.1} {y:.1} ");
    }

    line
}
