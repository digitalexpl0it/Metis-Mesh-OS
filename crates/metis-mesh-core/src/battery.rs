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
/// 100% to `y = 3.0` (just inside the top edge so the stroke is never clipped)
/// and 0% to `y = height - 3.0`.
pub fn graph_path(samples: &[BatterySample], width: f32, height: f32) -> String {
    let mut line = String::new();
    let count = samples.len();
    if count == 0 {
        return line;
    }

    let pad = 3.0_f32.min(height * 0.25);
    let usable_h = (height - 2.0 * pad).max(1.0);
    let y_for = |pct: u8| -> f32 { pad + (1.0 - f32::from(pct.min(100)) / 100.0) * usable_h };

    if count == 1 {
        let y = y_for(samples[0].pct);
        let _ = write!(line, "M 0.0 {y:.1} L {width:.1} {y:.1}");
        return line;
    }

    let step = width / (count - 1) as f32;

    for (i, s) in samples.iter().enumerate() {
        let x = i as f32 * step;
        let y = y_for(s.pct);
        let cmd = if i == 0 { 'M' } else { 'L' };
        let _ = write!(line, "{cmd} {x:.1} {y:.1} ");
    }

    line
}

/// Lowest cell voltage (mV) a user may store as "100% full". Anything below is rejected.
pub const CAL_FULL_MV_MIN: u32 = 3900;
/// Highest cell voltage (mV) a user may store as "100% full". Anything above is rejected.
pub const CAL_FULL_MV_MAX: u32 = 4400;
/// Voltage (mV) the 100% point of the LiPo curve sits at. A stored calibration rescales
/// readings so the stored full voltage maps onto this value.
pub const CAL_REFERENCE_FULL_MV: u32 = 4200;
/// Seconds USB must stay unplugged before the cell voltage is trusted for calibration.
/// Charge current inflates `BAT_ADC` across the cell's internal resistance, and that
/// error decays over a minute or two after the cable is removed.
pub const CAL_SETTLE_SECS: u64 = 120;

/// Returns `true` if `full_mv` is a usable calibration point.
pub fn is_valid_full_mv(full_mv: u32) -> bool {
    (CAL_FULL_MV_MIN..=CAL_FULL_MV_MAX).contains(&full_mv)
}

/// Rescales a raw cell voltage so that `full_mv` reads as [`CAL_REFERENCE_FULL_MV`].
///
/// `full_mv == 0` (or any out-of-range value) means "uncalibrated" and returns `raw_mv`
/// unchanged, so a corrupt or missing setting can never change the displayed level.
pub fn calibrated_mv(raw_mv: u32, full_mv: u32) -> u32 {
    if !is_valid_full_mv(full_mv) {
        return raw_mv;
    }
    let scaled = u64::from(raw_mv) * u64::from(CAL_REFERENCE_FULL_MV) / u64::from(full_mv);
    scaled.min(u64::from(u32::MAX)) as u32
}

/// Cell/rail voltage at or above this (mV) means USB power is present. The T-Deck Plus
/// TP4065B holds `BAT_ADC` at roughly 4.25-4.30 V while on USB (this matches WADAMESH's
/// `full + 50 mV` threshold). A resting LiPo never reads this high.
pub const CHARGE_VOLTAGE_ON_MV: u32 = 4250;
/// While charging, the state stays on until the reading falls below this (mV).
pub const CHARGE_VOLTAGE_OFF_MV: u32 = 4220;
/// A drop of at least this much (mV) between recent readings, landing below
/// [`CHARGE_VOLTAGE_ON_MV`], is treated as an unplug. A full cell resting at 4.23 V after
/// the cable is pulled still clears this way.
pub const CHARGE_STEP_OFF_MV: i32 = -35;

/// Detects USB power from battery voltage alone.
///
/// The T-Deck Plus `CHRG` pin only drives an LED and is not routed to the ESP32, and there
/// is no VBUS sense, so the cell reading is the only signal. Two rules apply:
///
/// - Charging turns on at or above 4.25 V and stays on while at or above 4.22 V.
/// - A sharp drop that lands below 4.25 V (an unplug) turns charging off immediately.
///
/// Slow voltage trends are deliberately ignored. A cell relaxing after the cable is pulled
/// rises by a few mV per minute, and that must not read as charging.
#[derive(Clone, Debug, Default)]
pub struct ChargeDetector {
    /// The last three readings (mV), oldest first. Only used for the unplug step check.
    recent: [u16; 3],
    /// Number of valid entries in `recent`, at most 3.
    len: usize,
    charging: bool,
}

impl ChargeDetector {
    pub const fn new() -> Self {
        Self {
            recent: [0; 3],
            len: 0,
            charging: false,
        }
    }

    /// Feeds one smoothed battery reading (mV) and returns whether USB power is present.
    pub fn update(&mut self, mv: u32) -> bool {
        let clamped = mv.min(u32::from(u16::MAX)) as u16;
        let step = self.largest_recent_delta(i32::from(clamped));
        self.push(clamped);

        if step <= CHARGE_STEP_OFF_MV && mv < CHARGE_VOLTAGE_ON_MV {
            self.charging = false;
        } else {
            let threshold = if self.charging {
                CHARGE_VOLTAGE_OFF_MV
            } else {
                CHARGE_VOLTAGE_ON_MV
            };
            self.charging = mv >= threshold;
        }
        self.charging
    }

    /// Current charging state (the last value returned by [`ChargeDetector::update`]).
    pub fn is_charging(&self) -> bool {
        self.charging
    }

    fn push(&mut self, mv: u16) {
        if self.len < self.recent.len() {
            self.recent[self.len] = mv;
            self.len += 1;
        } else {
            self.recent.rotate_left(1);
            self.recent[self.recent.len() - 1] = mv;
        }
    }

    /// Largest signed delta between `mv` and the stored readings (up to 15 s old).
    fn largest_recent_delta(&self, mv: i32) -> i32 {
        let mut best: i32 = 0;
        for &prev in &self.recent[..self.len] {
            let diff = mv - i32::from(prev);
            if diff.abs() > best.abs() {
                best = diff;
            }
        }
        best
    }
}

/// One-way discharge ratchet for the displayed battery percentage.
///
/// While running on battery (`!charging`), the displayed percentage is only allowed to
/// stay flat or move downward so transient load rebounds (screen dimming, post-TX cell
/// recovery) do not make the percentage bounce upward.
///
/// Resets automatically while charging, or when `reset()` is called (e.g. on unplug snap
/// or when the user changes battery calibration).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DischargeRatchet {
    floor_pct: Option<u8>,
}

impl DischargeRatchet {
    pub const fn new() -> Self {
        Self { floor_pct: None }
    }

    /// Clears the ratchet so the next discharging reading establishes a fresh ceiling.
    pub fn reset(&mut self) {
        self.floor_pct = None;
    }

    /// Feeds `(pct, charging)` and returns the ratcheted display percentage (`0..=100`).
    pub fn update(&mut self, pct: u8, charging: bool) -> u8 {
        let clamped = pct.min(100);
        if charging {
            self.floor_pct = None;
            return clamped;
        }
        let next = match self.floor_pct {
            Some(prev) => prev.min(clamped),
            None => clamped,
        };
        self.floor_pct = Some(next);
        next
    }
}

#[cfg(test)]
mod ratchet_tests {
    use super::*;

    #[test]
    fn discharging_only_moves_downward() {
        let mut r = DischargeRatchet::new();
        assert_eq!(r.update(80, false), 80);
        assert_eq!(r.update(83, false), 80);
        assert_eq!(r.update(78, false), 78);
        assert_eq!(r.update(81, false), 78);
        assert_eq!(r.update(78, false), 78);
    }

    #[test]
    fn charging_clears_ratchet_and_allows_rise() {
        let mut r = DischargeRatchet::new();
        assert_eq!(r.update(60, false), 60);
        assert_eq!(r.update(55, false), 55);
        assert_eq!(r.update(70, true), 70);
        assert_eq!(r.update(85, true), 85);
        // After unplugging at 84%, the new floor starts at 84%.
        assert_eq!(r.update(84, false), 84);
        assert_eq!(r.update(86, false), 84);
    }

    #[test]
    fn reset_allows_higher_reading_after_calibration_change() {
        let mut r = DischargeRatchet::new();
        assert_eq!(r.update(72, false), 72);
        r.reset();
        assert_eq!(r.update(95, false), 95);
        assert_eq!(r.update(97, false), 95);
    }

    #[test]
    fn clamps_above_100() {
        let mut r = DischargeRatchet::new();
        assert_eq!(r.update(120, false), 100);
        assert_eq!(r.update(120, true), 100);
    }
}

#[cfg(test)]
mod calibration_tests {
    use super::*;

    #[test]
    fn uncalibrated_passes_raw_voltage_through() {
        assert_eq!(calibrated_mv(3950, 0), 3950);
    }

    #[test]
    fn out_of_range_full_mv_is_ignored() {
        assert_eq!(calibrated_mv(3950, 3000), 3950);
        assert_eq!(calibrated_mv(3950, 5000), 3950);
    }

    #[test]
    fn stored_full_voltage_maps_to_reference_full() {
        // A cell whose resting full is 4.15 V must read as 4.20 V (100%) after calibration.
        assert_eq!(calibrated_mv(4150, 4150), CAL_REFERENCE_FULL_MV);
    }

    #[test]
    fn calibration_scales_lower_readings_proportionally() {
        // 3.80 V with a 4.15 V full point is about 3.85 V on the reference scale (~55%).
        let mv = calibrated_mv(3800, 4150);
        assert!((3840..=3850).contains(&mv), "got {mv}");
    }

    #[test]
    fn calibration_does_not_overflow_at_limits() {
        assert_eq!(calibrated_mv(u32::MAX, CAL_FULL_MV_MIN), u32::MAX);
        assert_eq!(calibrated_mv(0, CAL_FULL_MV_MAX), 0);
    }
}

#[cfg(test)]
mod charge_tests {
    use super::*;

    /// Feeds `readings` in order and returns the state after the last one.
    fn feed(d: &mut ChargeDetector, readings: impl IntoIterator<Item = u32>) -> bool {
        let mut last = false;
        for mv in readings {
            last = d.update(mv);
        }
        last
    }

    #[test]
    fn usb_voltage_turns_charging_on_immediately() {
        let mut d = ChargeDetector::new();
        assert!(!d.update(3900));
        assert!(d.update(4290));
        assert!(d.is_charging());
    }

    #[test]
    fn gentle_cv_taper_on_usb_stays_charging() {
        let mut d = ChargeDetector::new();
        assert!(d.update(4290));
        // A slow taper (10 mV per poll) keeps the state on while above 4.22 V.
        for mv in [4280, 4270, 4260, 4250, 4240, 4230] {
            assert!(d.update(mv), "taper at {mv} mV should keep charging");
        }
    }

    #[test]
    fn unplug_to_a_resting_full_cell_clears_charging() {
        let mut d = ChargeDetector::new();
        assert!(d.update(4290));
        // A full cell that rests at 4.23 V after unplug is above the 4.22 V release, but the
        // sharp drop still clears it.
        assert!(!d.update(4230));
        assert!(!d.is_charging());
    }

    #[test]
    fn unplug_to_a_low_cell_clears_charging() {
        let mut d = ChargeDetector::new();
        assert!(d.update(4290));
        assert!(!d.update(4180));
        assert!(!d.update(3800));
        assert!(!d.is_charging());
    }

    #[test]
    fn replug_turns_charging_back_on() {
        let mut d = ChargeDetector::new();
        assert!(d.update(4290));
        assert!(!d.update(3800));
        assert!(d.update(4290));
        assert!(d.is_charging());
    }

    #[test]
    fn relaxation_rise_after_unplug_is_not_charging() {
        // Regression: after the cable is pulled the cell relaxes upward by about 2 mV per
        // minute. A slope-based rule read that as charging about 5 minutes after unplug.
        let mut d = ChargeDetector::new();
        assert!(d.update(4290));
        assert!(!d.update(3720));
        let relax = (0..240u32).map(|i| 3720 + i / 6);
        for mv in relax {
            assert!(!d.update(mv), "relaxing cell at {mv} mV must not read as charging");
        }
    }

    #[test]
    fn flat_voltage_is_not_charging() {
        let mut d = ChargeDetector::new();
        assert!(!feed(&mut d, core::iter::repeat(3950).take(120)));
    }

    #[test]
    fn falling_voltage_is_not_charging() {
        let mut d = ChargeDetector::new();
        let fall = (0..120u32).map(|i| 4000 - i / 6);
        assert!(!feed(&mut d, fall));
    }

    #[test]
    fn small_step_on_battery_is_not_charging() {
        // A 50 mV rise that stays below the 4.25 V USB level is not treated as a plug-in.
        let mut d = ChargeDetector::new();
        assert!(!feed(&mut d, core::iter::repeat(3900).take(20)));
        assert!(!feed(&mut d, core::iter::repeat(3950).take(20)));
    }

    #[test]
    fn default_matches_new() {
        let d = ChargeDetector::default();
        assert!(!d.is_charging());
    }
}
