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
pub const CAL_REFERENCE_FULL_MV: u32 = 4190;
/// Seconds USB must stay unplugged before the cell voltage is trusted for calibration.
/// Charge current inflates `BAT_ADC` across the cell's internal resistance, and that
/// error decays over a minute or two after the cable is removed.
pub const CAL_SETTLE_SECS: u64 = 120;

/// Resting single-cell LiPo voltage (mV, after the 2x divider) → charge `%`, piecewise linear.
/// Standard open-circuit curve: 4.19 V full, 3.72 V half, 3.30 V nearly empty.
const LIPO_CURVE: [(u32, u8); 11] = [
    (3100, 0),
    (3300, 10),
    (3420, 20),
    (3530, 30),
    (3630, 40),
    (3720, 50),
    (3800, 60),
    (3890, 70),
    (3990, 80),
    (4050, 90),
    (CAL_REFERENCE_FULL_MV, 100),
];

/// Maps a battery voltage (mV) to `0..=100%` using [`LIPO_CURVE`].
pub fn lipo_mv_to_pct(mv: u32) -> u8 {
    let (first_mv, _) = LIPO_CURVE[0];
    let (last_mv, _) = LIPO_CURVE[LIPO_CURVE.len() - 1];
    if mv <= first_mv {
        return 0;
    }
    if mv >= last_mv {
        return 100;
    }
    for w in LIPO_CURVE.windows(2) {
        let (v0, p0) = w[0];
        let (v1, p1) = w[1];
        if mv <= v1 {
            let num = (mv - v0) * u32::from(p1 - p0);
            return p0 + (num / (v1 - v0)) as u8;
        }
    }
    100
}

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

/// A USB plug-in is a rise of at least this much (mV) over the lowest level seen on battery
/// since the last unplug. Plugging in lifts the sense node far more than a discharging cell
/// ever moves (measured: 4.04 V resting climbing to 4.2-4.6 V on USB), so the rule is
/// relative rather than tied to one absolute voltage.
pub const CHARGE_RISE_MV: u32 = 200;
/// An unplug is a fall of at least this much (mV) below the highest level seen on USB
/// (measured: 4.60 V on USB dropping straight to 4.05 V when the cable is pulled).
pub const CHARGE_DROP_MV: u32 = 200;
/// No resting LiPo reads this high (a full cell rests at ~4.2 V), so a reading at or above it
/// means USB even with no step to see, e.g. booting with the charger already attached.
pub const CHARGE_ABS_ON_MV: u32 = 4350;

/// Samples in the median window. Three readings reject a single glitch or TX-sag sample.
const MEDIAN_WINDOW: usize = 3;

/// Detects USB power from battery-sense readings alone.
///
/// The T-Deck Plus `CHRG` pin only drives an LED and is not routed to the ESP32, and there is
/// no VBUS sense, so the voltage is the only signal. Rules, applied to the median of the last
/// three raw readings:
///
/// - Plug-in: the median rises [`CHARGE_RISE_MV`] above the trough, or reaches
///   [`CHARGE_ABS_ON_MV`].
/// - Unplug: the median falls [`CHARGE_DROP_MV`] below the peak.
///
/// There is deliberately no absolute "unplugged below X" floor: a charging cell can read
/// anywhere from ~3.6 V (deeply discharged) to ~4.6 V, which overlaps resting cells.
///
/// Slow trends are ignored. A cell relaxing after the cable is pulled creeps up a few mV per
/// minute, which is far below the rise threshold. When the charger terminates while still
/// plugged in, the reading falls to the resting cell voltage and reads as not charging (the
/// cell is full, so the level shows 100%).
#[derive(Clone, Debug)]
pub struct ChargeDetector {
    /// Last `MEDIAN_WINDOW` raw readings in mV, used as a ring buffer.
    window: [u32; MEDIAN_WINDOW],
    next: usize,
    initialized: bool,
    /// Lowest median seen while on battery since the last unplug.
    trough: u32,
    /// Highest median seen while on USB since the last plug-in.
    peak: u32,
    charging: bool,
}

impl ChargeDetector {
    pub const fn new() -> Self {
        Self {
            window: [0; MEDIAN_WINDOW],
            next: 0,
            initialized: false,
            trough: 0,
            peak: 0,
            charging: false,
        }
    }

    /// Feeds one **raw, unsmoothed** battery-sense reading in mV (already scaled by the 2x
    /// divider) and returns whether USB power is present.
    pub fn update(&mut self, mv: u32) -> bool {
        if !self.initialized {
            // Pre-fill so the first decision is not driven by a single sample.
            self.window = [mv; MEDIAN_WINDOW];
            self.initialized = true;
            self.trough = mv;
            self.peak = mv;
            self.charging = mv >= CHARGE_ABS_ON_MV;
            return self.charging;
        }

        let med = self.push_median(mv);
        if self.charging {
            self.peak = self.peak.max(med);
            let relative_drop = med.saturating_add(CHARGE_DROP_MV) <= self.peak;
            if relative_drop {
                self.charging = false;
                self.trough = med;
            }
        } else {
            self.trough = self.trough.min(med);
            let rose = med >= self.trough.saturating_add(CHARGE_RISE_MV);
            if rose || med >= CHARGE_ABS_ON_MV {
                self.charging = true;
                self.peak = med;
            }
        }
        self.charging
    }

    /// Current charging state (the last value returned by [`ChargeDetector::update`]).
    pub fn is_charging(&self) -> bool {
        self.charging
    }

    /// Stores `mv` in the window and returns the median of the three most recent readings.
    fn push_median(&mut self, mv: u32) -> u32 {
        self.window[self.next] = mv;
        self.next = (self.next + 1) % MEDIAN_WINDOW;
        let mut a = self.window[0];
        let mut b = self.window[1];
        let mut c = self.window[2];
        if a > b {
            core::mem::swap(&mut a, &mut b);
        }
        if b > c {
            core::mem::swap(&mut b, &mut c);
        }
        if a > b {
            core::mem::swap(&mut a, &mut b);
        }
        b
    }
}

impl Default for ChargeDetector {
    fn default() -> Self {
        Self::new()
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
        assert_eq!(calibrated_mv(4050, 0), 4050);
    }

    #[test]
    fn out_of_range_full_mv_is_ignored() {
        assert_eq!(calibrated_mv(4050, 3000), 4050);
        assert_eq!(calibrated_mv(4050, 5000), 4050);
    }

    #[test]
    fn stored_full_voltage_maps_to_reference_full() {
        assert_eq!(calibrated_mv(4100, 4100), CAL_REFERENCE_FULL_MV);
        assert_eq!(lipo_mv_to_pct(calibrated_mv(4100, 4100)), 100);
    }

    #[test]
    fn calibration_scales_lower_readings_proportionally() {
        // 3.90 V with a 4.10 V full point is about 3.99 V on the 4.19 V reference scale.
        let mv = calibrated_mv(3900, 4100);
        assert!((3980..=3995).contains(&mv), "got {mv}");
    }

    #[test]
    fn calibration_does_not_overflow_at_limits() {
        assert_eq!(calibrated_mv(u32::MAX, CAL_FULL_MV_MIN), u32::MAX);
        assert_eq!(calibrated_mv(0, CAL_FULL_MV_MAX), 0);
    }
}

#[cfg(test)]
mod curve_tests {
    use super::*;

    #[test]
    fn ends_clamp() {
        assert_eq!(lipo_mv_to_pct(0), 0);
        assert_eq!(lipo_mv_to_pct(3100), 0);
        assert_eq!(lipo_mv_to_pct(4190), 100);
        assert_eq!(lipo_mv_to_pct(4600), 100);
    }

    #[test]
    fn measured_resting_cell_is_not_full() {
        // Regression: a 4.04 V resting cell showed 100% on the old 3.72 V-full curve.
        let pct = lipo_mv_to_pct(4040);
        assert!((85..=90).contains(&pct), "got {pct}");
        assert_eq!(lipo_mv_to_pct(3720), 50);
        assert_eq!(lipo_mv_to_pct(3300), 10);
    }

    #[test]
    fn curve_is_monotonic() {
        let mut prev = 0;
        for mv in (3000..=4300).step_by(5) {
            let pct = lipo_mv_to_pct(mv);
            assert!(pct >= prev, "{mv} mV -> {pct}% after {prev}%");
            prev = pct;
        }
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
    fn boot_above_absolute_ceiling_is_charging() {
        let mut d = ChargeDetector::new();
        assert!(d.update(4450));
        assert!(d.is_charging());
    }

    #[test]
    fn boot_at_resting_full_cell_is_not_charging() {
        let mut d = ChargeDetector::new();
        assert!(!d.update(4200));
        assert!(!d.is_charging());
    }

    #[test]
    fn boot_on_battery_is_not_charging() {
        let mut d = ChargeDetector::new();
        assert!(!feed(&mut d, core::iter::repeat(4040).take(20)));
    }

    #[test]
    fn measured_plug_charge_unplug_sequence() {
        // Regression from a real T-Deck Plus (readings every ~5 s / poll): resting 4.04 V,
        // USB in climbs to 4.60 V, USB out drops to 4.05 V. The old 3.95 V absolute rule
        // kept reporting "charging" after the unplug.
        let mut d = ChargeDetector::new();
        assert!(!feed(&mut d, [4040, 4040, 4040]));
        let climb = [
            4070, 4100, 4240, 4280, 4300, 4320, 4350, 4380, 4410, 4430, 4450, 4480, 4490,
            4540, 4560, 4580, 4600,
        ];
        let mut detected_at = None;
        for (i, mv) in climb.iter().enumerate() {
            if d.update(*mv) && detected_at.is_none() {
                detected_at = Some(i);
            }
        }
        let at = detected_at.expect("plug-in must be detected while climbing");
        assert!(climb[at] <= 4300, "detected late at {} mV", climb[at]);
        assert!(d.is_charging());

        assert!(!feed(&mut d, [4050, 4050]), "unplug must clear charging");
        // Stays on battery while discharging slowly and relaxing.
        for i in 0..360u32 {
            let mv = 4050 - i / 4 + (i % 7);
            assert!(!d.update(mv), "on battery at {mv} mV must not read as charging");
        }
    }

    #[test]
    fn plug_in_is_detected_once_the_median_confirms_it() {
        let mut d = ChargeDetector::new();
        feed(&mut d, [3800, 3800, 3800]);
        // One high sample is not enough: the median of [3800, 3800, 4300] is still 3800.
        assert!(!d.update(4300));
        // The second high sample moves the median to 4300, a rise of 500 mV.
        assert!(d.update(4300));
    }

    #[test]
    fn single_glitch_on_battery_is_ignored() {
        let mut d = ChargeDetector::new();
        feed(&mut d, [4000, 4000, 4000]);
        assert!(!d.update(4600));
        assert!(!d.update(4000));
        assert!(!d.is_charging());
    }

    #[test]
    fn gentle_cv_taper_on_usb_stays_charging() {
        let mut d = ChargeDetector::new();
        feed(&mut d, [4000, 4000, 4500, 4500]);
        assert!(d.is_charging());
        for mv in [4490, 4470, 4450, 4430, 4410, 4390, 4370, 4350] {
            assert!(d.update(mv), "taper at {mv} mV should keep charging");
        }
    }

    #[test]
    fn unplug_relative_drop_clears_charging() {
        let mut d = ChargeDetector::new();
        assert!(feed(&mut d, [3800, 3800, 4300, 4300, 4300]));
        // Median of [4300, 4300, 3850] is 4300. The next sample makes it 3850.
        assert!(d.update(3850));
        assert!(!d.update(3850));
        assert!(!d.is_charging());
    }

    #[test]
    fn deeply_discharged_cell_charging_is_not_mistaken_for_unplug() {
        // A flat cell on USB reads low (~3.6-3.9 V); only a drop from the peak means unplug.
        let mut d = ChargeDetector::new();
        assert!(!feed(&mut d, [3400, 3400, 3400]));
        assert!(feed(&mut d, [3650, 3650]));
        for mv in (3650..=3900).step_by(10) {
            assert!(d.update(mv), "charging at {mv} mV");
        }
    }

    #[test]
    fn replug_turns_charging_back_on() {
        let mut d = ChargeDetector::new();
        assert!(feed(&mut d, [4000, 4000, 4500, 4500, 4500]));
        assert!(!feed(&mut d, [4050, 4050, 4050]));
        assert!(!d.update(4400));
        assert!(d.update(4400));
    }

    #[test]
    fn relaxation_rise_after_unplug_is_not_charging() {
        // After the cable is pulled the cell creeps upward by about 2 mV per minute.
        let mut d = ChargeDetector::new();
        assert!(feed(&mut d, [4000, 4000, 4500, 4500, 4500]));
        assert!(!feed(&mut d, [4050, 4050]));
        for i in 0..240u32 {
            let mv = 4050 + i / 6;
            assert!(!d.update(mv), "relaxing cell at {mv} mV must not read as charging");
        }
    }

    #[test]
    fn flat_voltage_is_not_charging() {
        let mut d = ChargeDetector::new();
        assert!(!feed(&mut d, core::iter::repeat(4100).take(120)));
    }

    #[test]
    fn falling_voltage_is_not_charging() {
        let mut d = ChargeDetector::new();
        let fall = (0..120u32).map(|i| 4150 - i / 6);
        assert!(!feed(&mut d, fall));
    }

    #[test]
    fn small_step_on_battery_is_not_charging() {
        // A 50 mV rise (e.g. screen backlight off) is well under the plug-in rule.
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
