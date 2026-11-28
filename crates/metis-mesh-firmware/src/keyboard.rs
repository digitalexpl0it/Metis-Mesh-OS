//! LilyGo T-Deck Plus BlackBerry Q10 I2C keyboard driver (`0x55`).
//!
//! Hardware:
//!   - Shares `I2C0` (SDA = GPIO18, SCL = GPIO8, 400 kHz) with the GT911 touch
//!     controller; polled from the same Embassy task so there is zero bus contention.
//!   - Reading 1 byte from `0x55` returns `0x00` when idle or the decoded ASCII
//!     key byte (the onboard ESP32-C3 handles Shift / Sym / Alt modifiers).
//!   - Writing `[0x01, brightness]` (`0` = off, `1..=255` = on) sets the keyboard
//!     backlight.
//!
//! Backlight policy:
//!   - `AUTO`: lights up on any keypress and turns off after 10 s of inactivity.
//!   - `ON`:   always lit.
//!   - `OFF`:  always off.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};

use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, channel::Channel};
use embassy_time::{Duration, Instant};
use esp_hal::{i2c::master::I2c, Async};
use esp_println::println;
use metis_mesh_core::models::KeyboardBacklightMode;

pub const KB_ADDR: u8 = 0x55;
const CMD_BACKLIGHT: u8 = 0x01;
const BL_BRIGHTNESS_ON: u8 = 180;
const AUTO_BL_TIMEOUT: Duration = Duration::from_secs(10);

/// Keyboard backlight policy cycled from Quick Settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum BacklightMode {
    Auto = 0,
    On = 1,
    Off = 2,
}

impl BacklightMode {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::On,
            2 => Self::Off,
            _ => Self::Auto,
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Auto => Self::On,
            Self::On => Self::Off,
            Self::Off => Self::Auto,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "AUTO",
            Self::On => "ON",
            Self::Off => "OFF",
        }
    }
}

/// Decoded key byte from the Q10 keyboard controller.
pub static KEY_EVENTS: Channel<CriticalSectionRawMutex, u8, 16> = Channel::new();

/// Keys dropped because the channel was full. Diagnostic counter.
pub static DROPPED_KEY_EVENTS: AtomicU32 = AtomicU32::new(0);

static BL_MODE: AtomicU8 = AtomicU8::new(BacklightMode::Auto as u8);
static BL_DIRTY: AtomicBool = AtomicBool::new(true); // force initial write on boot

/// Cycles `AUTO -> ON -> OFF -> AUTO` and returns the new mode.
pub fn cycle_backlight_mode() -> BacklightMode {
    let next = backlight_mode().next();
    set_backlight_mode(next);
    next
}

/// Current keyboard backlight policy, for settings snapshots.
pub fn backlight_mode() -> BacklightMode {
    BacklightMode::from_u8(BL_MODE.load(Ordering::Relaxed))
}

/// Restores a persisted policy (boot or Settings apply) and forces the next LED write.
pub fn set_backlight_mode(mode: BacklightMode) {
    BL_MODE.store(mode as u8, Ordering::Relaxed);
    BL_DIRTY.store(true, Ordering::Release);
}

impl From<BacklightMode> for KeyboardBacklightMode {
    fn from(mode: BacklightMode) -> Self {
        match mode {
            BacklightMode::Auto => KeyboardBacklightMode::Auto,
            BacklightMode::On => KeyboardBacklightMode::On,
            BacklightMode::Off => KeyboardBacklightMode::Off,
        }
    }
}

impl From<KeyboardBacklightMode> for BacklightMode {
    fn from(mode: KeyboardBacklightMode) -> Self {
        match mode {
            KeyboardBacklightMode::Auto => BacklightMode::Auto,
            KeyboardBacklightMode::On => BacklightMode::On,
            KeyboardBacklightMode::Off => BacklightMode::Off,
        }
    }
}

const KB_PROBE_RETRY_INTERVAL: Duration = Duration::from_millis(200);
const KB_MAX_PROBE_ATTEMPTS: u8 = 25; // up to ~5 s for the onboard ESP32-C3 to finish booting

/// Stateful T-Deck keyboard poller run inside the shared I2C0 task.
pub struct KeyboardPoller {
    present: bool,
    probe_attempts: u8,
    last_probe_at: Option<Instant>,
    last_key_at: Option<Instant>,
    applied_level: Option<u8>,
}

impl KeyboardPoller {
    pub fn new() -> Self {
        Self {
            present: false,
            probe_attempts: 0,
            last_probe_at: None,
            last_key_at: None,
            applied_level: None,
        }
    }

    /// Retries probing `0x55` in the background until the keyboard's ESP32-C3
    /// finishes booting off `BOARD_POWERON` (typically ~300-500 ms).
    pub async fn try_probe(&mut self, i2c: &mut I2c<'static, Async>) {
        if self.present || self.probe_attempts >= KB_MAX_PROBE_ATTEMPTS {
            return;
        }
        if let Some(last) = self.last_probe_at {
            if last.elapsed() < KB_PROBE_RETRY_INTERVAL {
                return;
            }
        }
        self.probe_attempts = self.probe_attempts.saturating_add(1);
        self.last_probe_at = Some(Instant::now());

        let mut buf = [0u8; 1];
        match i2c.read(KB_ADDR, &mut buf).await {
            Ok(()) => {
                self.present = true;
                BL_DIRTY.store(true, Ordering::Release);
                println!(
                    "Metis Mesh OS: T-Deck keyboard ready @ 0x{:02X} (attempt={})",
                    KB_ADDR, self.probe_attempts
                );
            }
            Err(e) if self.probe_attempts >= KB_MAX_PROBE_ATTEMPTS => {
                println!(
                    "Metis Mesh OS: T-Deck keyboard not detected @ 0x{:02X} after {} attempts (last err: {:?})",
                    KB_ADDR, self.probe_attempts, e
                );
            }
            Err(_) => {}
        }
    }

    /// Flushes any pending backlight level change (and handles the AUTO timeout).
    pub async fn flush_backlight(&mut self, i2c: &mut I2c<'static, Async>) {
        if !self.present {
            return;
        }
        let mode = BacklightMode::from_u8(BL_MODE.load(Ordering::Relaxed));
        let desired = match mode {
            BacklightMode::On => BL_BRIGHTNESS_ON,
            BacklightMode::Off => 0,
            BacklightMode::Auto => match self.last_key_at {
                Some(t) if t.elapsed() < AUTO_BL_TIMEOUT => BL_BRIGHTNESS_ON,
                _ => 0,
            },
        };
        let forced = BL_DIRTY.swap(false, Ordering::AcqRel);
        if forced || self.applied_level != Some(desired) {
            if i2c.write(KB_ADDR, &[CMD_BACKLIGHT, desired]).await.is_ok() {
                self.applied_level = Some(desired);
            }
        }
    }

    /// Reads one pending key byte from `0x55` and pushes it into [`KEY_EVENTS`].
    pub async fn poll_key(&mut self, i2c: &mut I2c<'static, Async>) {
        if !self.present {
            return;
        }
        let mut buf = [0u8; 1];
        if i2c.read(KB_ADDR, &mut buf).await.is_ok() {
            let key = buf[0];
            if key != 0 {
                self.last_key_at = Some(Instant::now());
                if KEY_EVENTS.try_send(key).is_err() {
                    DROPPED_KEY_EVENTS.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}
