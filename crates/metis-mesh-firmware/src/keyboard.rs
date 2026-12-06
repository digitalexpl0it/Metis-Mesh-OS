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
const CMD_MODE_RAW: u8 = 0x03;
const BL_BRIGHTNESS_ON: u8 = 180;
const AUTO_BL_TIMEOUT: Duration = Duration::from_secs(10);

// Special marker bytes inside the 5x7 physical Q10 matrix.
const KEY_NONE: u8 = 0x00;
const KEY_SYM: u8 = 0x81;
const KEY_ALT: u8 = 0x82;
const KEY_LSHIFT: u8 = 0x83;
const KEY_RSHIFT: u8 = 0x84;
const KEY_MIC: u8 = 0x85;

/// Primary QWERTY layer (`KEYMAP[col][row]`), matching LilyGO `Keyboard_ESP32C3.ino`.
const KEYMAP: [[u8; 7]; 5] = [
    [b'q', b'w', KEY_SYM, b'a', KEY_ALT, b' ', KEY_MIC],
    [b'e', b's', b'd', b'p', b'x', b'z', KEY_LSHIFT],
    [b'r', b'g', b't', KEY_RSHIFT, b'v', b'c', b'f'],
    [b'u', b'h', b'y', b'\r', b'b', b'n', b'j'],
    [b'o', b'l', b'i', 0x08, b'$', b'm', b'k'],
];

/// Secondary numbers & symbols layer (`SYMMAP[col][row]`) when Alt or Sym is held/latched.
const SYMMAP: [[u8; 7]; 5] = [
    [b'#', b'1', KEY_NONE, b'*', KEY_NONE, b' ', b'0'],
    [b'2', b'4', b'5', b'@', b'8', b'7', KEY_NONE],
    [b'3', b'/', b'(', KEY_NONE, b'?', b'9', b'6'],
    [b'_', b':', b')', b'\r', b'!', b',', b';'],
    [b'+', b'"', b'-', 0x08, b'$', b'.', b'\''],
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Latch {
    Off,
    OneShot,
    Locked,
}

impl Latch {
    fn on_tap(self) -> Self {
        match self {
            Self::Off => Self::OneShot,
            Self::OneShot => Self::Locked,
            Self::Locked => Self::Off,
        }
    }

    fn is_active(self) -> bool {
        !matches!(self, Self::Off)
    }
}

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

/// Marker byte emitted (instead of `0x08`) once a held Backspace escalates
/// to whole-word deletes. The main loop translates it into Ctrl+Backspace,
/// which is Slint `TextInput`'s delete-previous-word shortcut.
pub const KEY_WORD_BACKSPACE: u8 = 0x17;

// Backspace hold-to-repeat tuning (raw matrix mode only — the ASCII
// fallback exposes no held-key state). The initial press plus the first
// few repeats delete single characters (5 deletions total); after that
// each repeat deletes a whole word, so clearing a long line is fast but
// still controllable.
const BS_REPEAT_DELAY: Duration = Duration::from_millis(400);
const BS_CHAR_INTERVAL: Duration = Duration::from_millis(50);
const BS_WORD_INTERVAL: Duration = Duration::from_millis(170);
const BS_CHAR_REPEATS: u32 = 4;

/// Decoded key byte from the Q10 keyboard controller.
pub static KEY_EVENTS: Channel<CriticalSectionRawMutex, u8, 16> = Channel::new();

/// Keys dropped because the channel was full. Diagnostic counter.
pub static DROPPED_KEY_EVENTS: AtomicU32 = AtomicU32::new(0);

static BL_MODE: AtomicU8 = AtomicU8::new(BacklightMode::Auto as u8);
static BL_DIRTY: AtomicBool = AtomicBool::new(true); // force initial write on boot
/// Forced off while the LCD screen timeout is asleep (AUTO/ON policies).
static FORCE_BL_OFF: AtomicBool = AtomicBool::new(false);

/// Force keyboard backlight off while the LCD is asleep; restore policy on wake.
pub fn set_force_backlight_off(off: bool) {
    if FORCE_BL_OFF.swap(off, Ordering::AcqRel) != off {
        BL_DIRTY.store(true, Ordering::Release);
    }
}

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
    raw_mode: bool,
    prev_cols: [u8; 5],
    shift_latch: Latch,
    sym_latch: Latch,
    shift_used_while_held: bool,
    sym_used_while_held: bool,
    probe_attempts: u8,
    last_probe_at: Option<Instant>,
    last_key_at: Option<Instant>,
    applied_level: Option<u8>,
    /// Backspace hold-to-repeat state (raw mode): when the key went down,
    /// when the last repeat was emitted, and how many repeats went out.
    bs_held_since: Option<Instant>,
    bs_last_repeat: Option<Instant>,
    bs_repeats: u32,
}

impl KeyboardPoller {
    pub fn is_present(&self) -> bool {
        self.present
    }

    /// True once probe retries have been exhausted without finding the C3.
    pub fn probe_exhausted(&self) -> bool {
        !self.present && self.probe_attempts >= KB_MAX_PROBE_ATTEMPTS
    }

    pub fn new() -> Self {
        Self {
            present: false,
            raw_mode: false,
            prev_cols: [0u8; 5],
            shift_latch: Latch::Off,
            sym_latch: Latch::Off,
            shift_used_while_held: false,
            sym_used_while_held: false,
            probe_attempts: 0,
            last_probe_at: None,
            last_key_at: None,
            applied_level: None,
            bs_held_since: None,
            bs_last_repeat: None,
            bs_repeats: 0,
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
        match i2c.read_async(KB_ADDR, &mut buf).await {
            Ok(()) => {
                self.present = true;
                BL_DIRTY.store(true, Ordering::Release);
                // Switch C3 keyboard MCU to 5-byte raw matrix mode (0x03) so Shift / Alt /
                // Sym support one-shot tap latching & double-tap lock (with automatic fallback
                // to 1-byte ASCII mode on older keyboards that ignore 0x03).
                if i2c.write_async(KB_ADDR, &[CMD_MODE_RAW]).await.is_ok() {
                    self.raw_mode = true;
                }
                println!(
                    "Metis Mesh OS: T-Deck keyboard ready @ 0x{:02X} (attempt={}, raw={})",
                    KB_ADDR, self.probe_attempts, self.raw_mode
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
        let desired = if FORCE_BL_OFF.load(Ordering::Relaxed) {
            0
        } else {
            let mode = BacklightMode::from_u8(BL_MODE.load(Ordering::Relaxed));
            match mode {
                BacklightMode::On => BL_BRIGHTNESS_ON,
                BacklightMode::Off => 0,
                BacklightMode::Auto => match self.last_key_at {
                    Some(t) if t.elapsed() < AUTO_BL_TIMEOUT => BL_BRIGHTNESS_ON,
                    _ => 0,
                },
            }
        };
        let forced = BL_DIRTY.swap(false, Ordering::AcqRel);
        if forced || self.applied_level != Some(desired) {
            if i2c.write_async(KB_ADDR, &[CMD_BACKLIGHT, desired]).await.is_ok() {
                self.applied_level = Some(desired);
            }
        }
    }

    /// Polls `0x55` (5-byte raw matrix mode with Shift/Alt/Sym latching, or 1-byte ASCII
    /// fallback on older keyboards) and pushes decoded bytes into [`KEY_EVENTS`].
    pub async fn poll_key(&mut self, i2c: &mut I2c<'static, Async>) {
        if !self.present {
            return;
        }
        if !self.raw_mode {
            let mut buf = [0u8; 1];
            if i2c.read_async(KB_ADDR, &mut buf).await.is_ok() {
                let key = buf[0];
                if key != 0 {
                    self.emit_key(key);
                }
            }
            return;
        }

        let mut cols = [0u8; 5];
        if i2c.read_async(KB_ADDR, &mut cols).await.is_err() {
            return;
        }

        // Older T-Deck keyboards ignore CMD_MODE_RAW (0x03) and answer a 5-byte read with
        // `[ascii_byte, 0, 0, 0, 0]`. A printable byte with >= 3 bits set in col 0 and all
        // other columns empty is an ASCII reply, so fall back cleanly and emit that char.
        if cols[1] == 0
            && cols[2] == 0
            && cols[3] == 0
            && cols[4] == 0
            && cols[0] >= 0x20
            && cols[0] <= 0x7E
            && cols[0].count_ones() >= 3
        {
            self.raw_mode = false;
            self.prev_cols = [0u8; 5];
            println!("Metis Mesh OS: older Q10 keyboard detected, falling back to ASCII mode");
            self.emit_key(cols[0]);
            return;
        }

        let is_held = |c: &[u8; 5], col: usize, row: usize| -> bool { (c[col] & (1u8 << row)) != 0 };
        let shift_held = is_held(&cols, 1, 6) || is_held(&cols, 2, 3);
        let prev_shift = is_held(&self.prev_cols, 1, 6) || is_held(&self.prev_cols, 2, 3);
        let sym_held = is_held(&cols, 0, 2) || is_held(&cols, 0, 4);
        let prev_sym = is_held(&self.prev_cols, 0, 2) || is_held(&self.prev_cols, 0, 4);

        if shift_held && !prev_shift {
            self.last_key_at = Some(Instant::now());
            self.shift_used_while_held = false;
        } else if !shift_held && prev_shift && !self.shift_used_while_held {
            self.shift_latch = self.shift_latch.on_tap();
        }

        if sym_held && !prev_sym {
            self.last_key_at = Some(Instant::now());
            self.sym_used_while_held = false;
        } else if !sym_held && prev_sym && !self.sym_used_while_held {
            self.sym_latch = self.sym_latch.on_tap();
        }

        for col in 0..5 {
            let pressed = cols[col] & !self.prev_cols[col];
            if pressed == 0 {
                continue;
            }
            for row in 0..7 {
                if (pressed & (1u8 << row)) == 0 {
                    continue;
                }
                let base = KEYMAP[col][row];
                if matches!(base, KEY_NONE | KEY_SYM | KEY_ALT | KEY_LSHIFT | KEY_RSHIFT) {
                    continue;
                }
                let use_sym = sym_held || self.sym_latch.is_active();
                let use_shift = shift_held || self.shift_latch.is_active();

                let out = if use_sym {
                    let s = SYMMAP[col][row];
                    if s != KEY_NONE { s } else { base }
                } else if base == KEY_MIC {
                    KEY_NONE
                } else if use_shift && base.is_ascii_lowercase() {
                    base.to_ascii_uppercase()
                } else {
                    base
                };

                if out != KEY_NONE {
                    if sym_held {
                        self.sym_used_while_held = true;
                    } else if self.sym_latch == Latch::OneShot {
                        self.sym_latch = Latch::Off;
                    }
                    if shift_held {
                        self.shift_used_while_held = true;
                    } else if self.shift_latch == Latch::OneShot {
                        self.shift_latch = Latch::Off;
                    }
                    self.emit_key(out);
                }
            }
        }

        // Backspace hold-to-repeat (0x08 is col 4 / row 3 in both layers).
        // The press edge above already deleted the first character; repeats
        // delete a few more characters, then whole words. Release resets.
        if is_held(&cols, 4, 3) {
            let now = Instant::now();
            if self.bs_held_since.is_none() {
                self.bs_held_since = Some(now);
            }
            let held_since = self.bs_held_since.unwrap();
            if held_since.elapsed() >= BS_REPEAT_DELAY {
                let word_phase = self.bs_repeats >= BS_CHAR_REPEATS;
                let interval = if word_phase {
                    BS_WORD_INTERVAL
                } else {
                    BS_CHAR_INTERVAL
                };
                let due = self.bs_last_repeat.is_none_or(|t| t.elapsed() >= interval);
                if due {
                    self.bs_last_repeat = Some(now);
                    self.bs_repeats = self.bs_repeats.saturating_add(1);
                    self.emit_key(if word_phase { KEY_WORD_BACKSPACE } else { 0x08 });
                }
            }
        } else {
            self.bs_held_since = None;
            self.bs_last_repeat = None;
            self.bs_repeats = 0;
        }

        self.prev_cols = cols;
    }

    fn emit_key(&mut self, key: u8) {
        self.last_key_at = Some(Instant::now());
        if KEY_EVENTS.try_send(key).is_err() {
            DROPPED_KEY_EVENTS.fetch_add(1, Ordering::Relaxed);
        }
    }
}
