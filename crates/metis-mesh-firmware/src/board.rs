//! LILYGO T-Deck Plus hardware board support:
//! - `GPIO10` (`BOARD_POWERON`) 100 ms power-rail sequencer
//! - `GPIO42` AW9364 16-step single-wire pulse backlight driver (NOT PWM)
//! - `GPIO4` LiPo battery ADC voltage-to-percent curve with EMA smoothing
//!
//! Verified GPIO pin map (ESP32-S3FN16R8):
//! | Function        | GPIO |
//! |-----------------|------|
//! | BOARD_POWERON   | 10   |
//! | BAT_ADC         | 4    |
//! | SPI2 SCK/MOSI/MISO | 40 / 41 / 38 |
//! | LCD CS/DC/BL    | 12 / 11 / 42 |
//! | LoRa CS/BUSY/RST/DIO1 | 9 / 13 / 17 / 45 |
//! | microSD CS      | 39   |
//! | I2C SDA/SCL     | 18 / 8 |
//! | Touch / Key INT | 16 / 46 |
//! | Trackball U/D/L/R/click | 3 / 15 / 1 / 2 / 0 |
//! | GNSS TX/RX      | 43 / 44 |
//! | I2S WS/BCK/DOUT | 5 / 7 / 6 |

use embedded_hal::digital::OutputPin;
use esp_hal::delay::Delay;
use metis_mesh_core::battery::calibrated_mv;

/// Drives `GPIO10` (`BOARD_POWERON`) HIGH and waits 100 ms for peripheral
/// power rails (LCD, touch, keyboard, trackball, SD, SX1262) to stabilize.
pub fn enable_peripheral_power<P: OutputPin>(power_pin: &mut P, delay: &Delay) {
    let _ = power_pin.set_high();
    delay.delay_millis(100);
}

/// AW9364 16-step single-wire pulse backlight controller on `GPIO42`.
///
/// Protocol:
/// - `level == 0`: drive LOW for >= 3 ms to shut down.
/// - `level in 1..=16`: from off, drive HIGH for 30 us (enters step 16),
///   then emit `16 - level` short LOW->HIGH pulses (~2 us each) to step down.
pub struct Aw9364Backlight<P: OutputPin> {
    pin: P,
    current_level: u8,
}

impl<P: OutputPin> Aw9364Backlight<P> {
    pub fn new(mut pin: P) -> Self {
        let _ = pin.set_low();
        Self {
            pin,
            current_level: 0,
        }
    }

    #[allow(dead_code)]
    pub fn level(&self) -> u8 {
        self.current_level
    }

    /// Sets brightness to `level` (`0` = off, `1..=16` = active steps).
    pub fn set_level(&mut self, level: u8, delay: &Delay) {
        let target = level.min(16);
        if target == self.current_level {
            return;
        }

        // Always reset via >= 3 ms LOW shutdown so state never drifts.
        let _ = self.pin.set_low();
        delay.delay_millis(4);

        if target == 0 {
            self.current_level = 0;
            return;
        }

        // Power on to step 16 (max brightness)
        let _ = self.pin.set_high();
        delay.delay_micros(35);

        // Emit (16 - target) pulses to step down to desired brightness
        let pulses = 16 - target;
        for _ in 0..pulses {
            let _ = self.pin.set_low();
            delay.delay_micros(2);
            let _ = self.pin.set_high();
            delay.delay_micros(2);
        }

        self.current_level = target;
    }
}

/// EMA-smoothed LiPo battery estimator for `GPIO4` (100k/100k 1:2 divider).
pub struct BatteryMonitor {
    ema_mv: Option<u32>,
}

impl BatteryMonitor {
    pub const fn new() -> Self {
        Self { ema_mv: None }
    }

    /// Snaps the EMA directly to `adc_pin_mv` (used on USB unplug so the level shows
    /// immediately at the real resting cell voltage instead of ticking down over ~40 s).
    pub fn snap(&mut self, adc_pin_mv: u32, full_mv: u32) -> (u32, u8) {
        let raw_bat_mv = adc_pin_mv.saturating_mul(2);
        self.ema_mv = Some(raw_bat_mv);
        (raw_bat_mv, lipo_mv_to_pct(calibrated_mv(raw_bat_mv, full_mv)))
    }

    /// Feeds a raw ADC pin millivolt reading (before 2x divider compensation).
    ///
    /// Returns `(raw_battery_mv, percentage_0_to_100)`. `raw_battery_mv` is the smoothed
    /// uncalibrated cell voltage and drives the charge detector. The percentage applies
    /// the user's `full_mv` calibration (`0` = default curve).
    pub fn update(&mut self, adc_pin_mv: u32, full_mv: u32) -> (u32, u8) {
        let raw_bat_mv = adc_pin_mv.saturating_mul(2);
        let smoothed = match self.ema_mv {
            Some(prev) => (prev.saturating_mul(15).saturating_add(raw_bat_mv)) / 16,
            None => raw_bat_mv,
        };
        self.ema_mv = Some(smoothed);
        (smoothed, lipo_mv_to_pct(calibrated_mv(smoothed, full_mv)))
    }

}

/// Maps the T-Deck Plus `GPIO4` battery voltage (`3100 mV ..= 3720 mV`) to `0..=100%`
/// using a 10-point piecewise-linear discharge curve calibrated for resting full = `3.72 V`.
pub fn lipo_mv_to_pct(mv: u32) -> u8 {
    const CURVE: [(u32, u8); 10] = [
        (3100, 0),
        (3220, 5),
        (3320, 12),
        (3400, 25),
        (3460, 40),
        (3520, 55),
        (3570, 68),
        (3620, 78),
        (3680, 92),
        (3720, 100),
    ];
    if mv <= CURVE[0].0 {
        return 0;
    }
    if mv >= CURVE[CURVE.len() - 1].0 {
        return 100;
    }
    for w in CURVE.windows(2) {
        let (v0, p0) = w[0];
        let (v1, p1) = w[1];
        if mv <= v1 {
            let num = (mv - v0) * u32::from(p1 - p0);
            let den = v1 - v0;
            return p0 + (num / den) as u8;
        }
    }
    100
}
