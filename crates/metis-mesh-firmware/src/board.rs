//! LILYGO T-Deck Plus hardware board support:
//! - `GPIO10` (`BOARD_POWERON`) 100 ms power-rail sequencer
//! - `GPIO42` AW9364 16-step single-wire pulse backlight driver (NOT PWM)
//! - `GPIO4` LiPo battery ADC voltage-to-percent curve with EMA smoothing

use embedded_hal::digital::OutputPin;
use esp_hal::delay::Delay;
use metis_mesh_core::battery::calibrated_mv;

/// Verified LILYGO T-Deck Plus GPIO assignments (ESP32-S3FN16R8).
#[allow(dead_code)]
pub mod pins {
    // Power & Battery
    pub const BOARD_POWERON: u8 = 10;
    pub const BAT_ADC: u8 = 4;

    // Shared SPI2 Bus
    pub const SPI_SCK: u8 = 40;
    pub const SPI_MOSI: u8 = 41;
    pub const SPI_MISO: u8 = 38;

    // ST7789 320x240 IPS LCD
    pub const LCD_CS: u8 = 12;
    pub const LCD_DC: u8 = 11;
    pub const LCD_BL: u8 = 42;

    // SX1262 LoRa Transceiver
    pub const LORA_CS: u8 = 9;
    pub const LORA_BUSY: u8 = 13;
    pub const LORA_RST: u8 = 17;
    pub const LORA_DIO1: u8 = 45;

    // microSD Card Slot
    pub const SD_CS: u8 = 39;

    // Shared I2C0 Bus (400 kHz)
    pub const I2C_SDA: u8 = 18;
    pub const I2C_SCL: u8 = 8;
    pub const TOUCH_INT: u8 = 16;
    pub const KEY_INT: u8 = 46;

    // Hall-Effect Trackball + Mechanical Click
    pub const TB_UP: u8 = 3;
    pub const TB_DOWN: u8 = 15;
    pub const TB_LEFT: u8 = 1;
    pub const TB_RIGHT: u8 = 2;
    pub const TB_CLICK: u8 = 0;

    // GNSS UART1 (MIA-M10Q / L76K)
    pub const GNSS_TX: u8 = 43;
    pub const GNSS_RX: u8 = 44;

    // MAX98357A I2S Speaker Amp
    pub const I2S_WS: u8 = 5;
    pub const I2S_BCK: u8 = 7;
    pub const I2S_DOUT: u8 = 6;
}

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
