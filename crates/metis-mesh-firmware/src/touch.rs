//! LilyGo T-Deck Plus capacitive touchscreen driver (Goodix GT911 over I2C0).
//!
//! Hardware:
//!   - Shared I2C0 bus on SDA = GPIO18, SCL = GPIO8 (400 kHz), shared with the
//!     Q10 keyboard controller at `0x55`.
//!   - GT911 responds at `0x5D` (default) or `0x14` depending on INT strap state
//!     at reset.
//!   - Native panel coordinates are portrait (`240 x 320`); mapped here to the
//!     T-Deck landscape display (`320 x 240`, ST7789 Deg90 / ROT_270):
//!     `sx = ry`, `sy = 239 - rx`.
//!
//! Includes warm-reset fail-safes learned from WADAMESH's `TDeckTouch.cpp`:
//!   - 9-clock I2C bus recovery before peripheral init (in case a reflash left
//!     a peripheral holding SDA low).
//!   - Bounded probe retries while the GT911 finishes waking after `BOARD_POWERON`.
//!   - Missed-lift watchdog (250 ms without a frame or 8 I2C errors -> release).
//!   - Frozen-frame phantom-press watchdog (10 s bit-exact point -> release & ignore).

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, channel::Channel};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::{
    delay::Delay,
    gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull},
    i2c::master::I2c,
    Async,
};
use esp_println::println;

use crate::display::{LCD_HEIGHT, LCD_WIDTH};
use crate::keyboard::KeyboardPoller;

const GT911_ADDRS: [u8; 2] = [0x5D, 0x14];
const REG_PRODUCT_ID: u16 = 0x8140;
const REG_CONFIG_RES: u16 = 0x8048;
const REG_STATUS: u16 = 0x814E;
const REG_POINT0: u16 = 0x8150;

const POLL_INTERVAL: Duration = Duration::from_millis(12);
const POLL_INTERVAL_ASLEEP: Duration = Duration::from_millis(80);

/// Set by the render loop when the LCD backlight times out / wakes.
static SCREEN_ASLEEP: AtomicBool = AtomicBool::new(false);

/// Publishes screen-asleep state to the touch/keyboard task (slower poll + KB backlight).
///
/// GT911 is **not** put into chip sleep: we must keep polling so a finger tap can
/// wake the UI. Chip sleep + skipped polls made touch unable to wake the device.
pub fn set_screen_asleep(asleep: bool) {
    SCREEN_ASLEEP.store(asleep, Ordering::Relaxed);
    crate::keyboard::set_force_backlight_off(asleep);
}

#[inline]
fn poll_interval() -> Duration {
    if SCREEN_ASLEEP.load(Ordering::Relaxed) {
        POLL_INTERVAL_ASLEEP
    } else {
        POLL_INTERVAL
    }
}
const PROBE_RETRIES: u8 = 6;
const PROBE_RETRY_DELAY: Duration = Duration::from_millis(150);
const MISSED_LIFT_TIMEOUT: Duration = Duration::from_millis(250);
const PHANTOM_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_FAIL_STREAK: u8 = 8;

/// Decoded single-finger touch event in 320x240 landscape screen coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchEvent {
    Down(u16, u16),
    Move(u16, u16),
    Up(u16, u16),
}

/// Touch event queue drained by the main Slint render loop.
pub static TOUCH_EVENTS: Channel<CriticalSectionRawMutex, TouchEvent, 32> = Channel::new();

/// Events dropped because the channel was full. Diagnostic counter.
pub static DROPPED_TOUCH_EVENTS: AtomicU32 = AtomicU32::new(0);

/// Set once GT911 **or** the Q10 keyboard has been probed (success), or both
/// probes have finished failing. Consumed by the boot readiness rail.
pub static INPUT_BRINGUP_DONE: AtomicBool = AtomicBool::new(false);

fn mark_input_bringup_done() {
    INPUT_BRINGUP_DONE.store(true, Ordering::Release);
}

fn send(event: TouchEvent) {
    if TOUCH_EVENTS.try_send(event).is_err() {
        DROPPED_TOUCH_EVENTS.fetch_add(1, Ordering::Relaxed);
    }
}

/// Clocks SCL up to 9 times if SDA is held low by a peripheral interrupted
/// mid-transaction during a warm reboot or reflash.
pub fn recover_i2c_bus(
    sda: &mut Input<'_>,
    scl: &mut Output<'_>,
    delay: &Delay,
) {
    scl.set_high();
    delay.delay_micros(6);
    for _ in 0..9 {
        if sda.is_high() {
            break;
        }
        scl.set_low();
        delay.delay_micros(6);
        scl.set_high();
        delay.delay_micros(6);
    }
}

/// Maps raw GT911 portrait coordinates (`rx`: 0..240, `ry`: 0..320) to
/// 320x240 landscape screen coordinates.
fn map_raw(rx: u16, ry: u16) -> (u16, u16) {
    let max_x = (LCD_WIDTH - 1) as i32;
    let max_y = (LCD_HEIGHT - 1) as i32;
    let sx = (ry as i32).clamp(0, max_x) as u16;
    let sy = (max_y - rx as i32).clamp(0, max_y) as u16;
    (sx, sy)
}

async fn read_reg(i2c: &mut I2c<'static, Async>, addr: u8, reg: u16, buf: &mut [u8]) -> bool {
    let reg_bytes = reg.to_be_bytes();
    i2c.write_read_async(addr, &reg_bytes, buf).await.is_ok()
}

async fn write_reg(i2c: &mut I2c<'static, Async>, addr: u8, reg: u16, val: u8) {
    let bytes = [(reg >> 8) as u8, (reg & 0xFF) as u8, val];
    let _ = i2c.write_async(addr, &bytes).await;
}

/// Probes `0x5D` and `0x14` for a GT911 controller, confirming the product ID.
async fn probe_gt911(i2c: &mut I2c<'static, Async>) -> Option<u8> {
    for attempt in 1..=PROBE_RETRIES {
        for &addr in &GT911_ADDRS {
            let mut pid = [0u8; 4];
            if read_reg(i2c, addr, REG_PRODUCT_ID, &mut pid).await {
                let mut res = [0u8; 4];
                let (xmax, ymax) = if read_reg(i2c, addr, REG_CONFIG_RES, &mut res).await {
                    (
                        u16::from_le_bytes([res[0], res[1]]),
                        u16::from_le_bytes([res[2], res[3]]),
                    )
                } else {
                    (0, 0)
                };
                // Clear any stale status frame left over from before boot.
                write_reg(i2c, addr, REG_STATUS, 0).await;
                println!(
                    "Metis Mesh OS: GT911 touch ready @ 0x{:02X} (pid={}{}{}, max={}x{}, attempt={})",
                    addr,
                    if pid[0].is_ascii_graphic() { pid[0] as char } else { '?' },
                    if pid[1].is_ascii_graphic() { pid[1] as char } else { '?' },
                    if pid[2].is_ascii_graphic() { pid[2] as char } else { '?' },
                    xmax,
                    ymax,
                    attempt
                );
                return Some(addr);
            }
        }
        Timer::after(PROBE_RETRY_DELAY).await;
    }
    println!("Metis Mesh OS: GT911 touch not detected on I2C0 (tried 0x5D, 0x14)");
    None
}

/// Async task that owns the shared I2C0 bus and polls both the GT911 touch
/// controller and the BlackBerry Q10 keyboard (`0x55`) with zero bus contention.
#[embassy_executor::task]
pub async fn touch_task(mut i2c: I2c<'static, Async>) {
    let gt_addr = probe_gt911(&mut i2c).await;
    if gt_addr.is_some() {
        mark_input_bringup_done();
    }

    let mut kb = KeyboardPoller::new();
    kb.try_probe(&mut i2c).await;
    if kb.is_present() {
        mark_input_bringup_done();
    } else if gt_addr.is_none() && kb.probe_exhausted() {
        // Neither device answered — settle so boot cannot hang on input.
        mark_input_bringup_done();
    }
    kb.flush_backlight(&mut i2c).await;

    let mut pressed = false;
    let mut last_xy: (u16, u16) = (0, 0);
    let mut fail_streak: u8 = 0;
    let mut last_frame_at = Instant::now();
    let mut kb_div: u8 = 0;

    // Phantom-press watchdog state.
    let mut press_started_at = Instant::now();
    let mut press_raw: (u16, u16) = (0, 0);
    let mut press_jittered = false;
    let mut phantom_raw: Option<(u16, u16)> = None;

    loop {
        // Keyboard: keep retrying probe while its ESP32-C3 finishes booting,
        // flush backlight every tick (~12 ms), poll key every 3rd tick (~36 ms).
        kb.try_probe(&mut i2c).await;
        if kb.is_present() {
            mark_input_bringup_done();
        } else if gt_addr.is_none() && kb.probe_exhausted() {
            mark_input_bringup_done();
        }
        kb.flush_backlight(&mut i2c).await;
        kb_div = kb_div.wrapping_add(1);
        if kb_div >= 3 {
            kb_div = 0;
            kb.poll_key(&mut i2c).await;
        }

        let Some(addr) = gt_addr else {
            Timer::after(poll_interval()).await;
            continue;
        };

        let now = Instant::now();
        let mut status = [0u8; 1];

        if !read_reg(&mut i2c, addr, REG_STATUS, &mut status).await {
            if pressed {
                fail_streak = fail_streak.saturating_add(1);
                if fail_streak >= MAX_FAIL_STREAK {
                    pressed = false;
                    fail_streak = 0;
                    send(TouchEvent::Up(last_xy.0, last_xy.1));
                }
            }
            Timer::after(poll_interval()).await;
            continue;
        }
        fail_streak = 0;

        let st = status[0];
        if (st & 0x80) == 0 {
            // No new frame yet; release if a lift frame was lost.
            if pressed && last_frame_at.elapsed() >= MISSED_LIFT_TIMEOUT {
                pressed = false;
                send(TouchEvent::Up(last_xy.0, last_xy.1));
            }
            Timer::after(poll_interval()).await;
            continue;
        }

        last_frame_at = now;
        let count = st & 0x0F;

        if count > 0 {
            let mut pt = [0u8; 8];
            if read_reg(&mut i2c, addr, REG_POINT0, &mut pt).await {
                let rx = u16::from_le_bytes([pt[0], pt[1]]);
                let ry = u16::from_le_bytes([pt[2], pt[3]]);

                if phantom_raw == Some((rx, ry)) {
                    write_reg(&mut i2c, addr, REG_STATUS, 0).await;
                    Timer::after(poll_interval()).await;
                    continue;
                }
                phantom_raw = None;

                if !pressed {
                    press_started_at = now;
                    press_raw = (rx, ry);
                    press_jittered = false;
                } else if (rx, ry) != press_raw {
                    press_jittered = true;
                }

                if pressed && !press_jittered && press_started_at.elapsed() >= PHANTOM_TIMEOUT {
                    phantom_raw = Some((rx, ry));
                    pressed = false;
                    send(TouchEvent::Up(last_xy.0, last_xy.1));
                    write_reg(&mut i2c, addr, REG_STATUS, 0).await;
                    Timer::after(poll_interval()).await;
                    continue;
                }

                let (sx, sy) = map_raw(rx, ry);
                if !pressed {
                    pressed = true;
                    last_xy = (sx, sy);
                    send(TouchEvent::Down(sx, sy));
                } else if (sx, sy) != last_xy {
                    last_xy = (sx, sy);
                    send(TouchEvent::Move(sx, sy));
                }
            }
        } else {
            phantom_raw = None;
            if pressed {
                pressed = false;
                send(TouchEvent::Up(last_xy.0, last_xy.1));
            }
        }

        // Acknowledge frame so the GT911 scans the next one.
        write_reg(&mut i2c, addr, REG_STATUS, 0).await;
        Timer::after(poll_interval()).await;
    }
}

/// Convenience helper for main.rs: runs 9-clock bus recovery on raw SDA/SCL pins
/// before handing them to `I2c::new`.
pub fn prepare_i2c_pins(
    sda: &mut esp_hal::gpio::AnyPin,
    scl: &mut esp_hal::gpio::AnyPin,
    delay: &Delay,
) {
    // SAFETY: the caller hands the pins over to I2C right after this recovery sequence, and the
    // clones only live inside this function.
    let mut sda_in = Input::new(
        unsafe { sda.clone_unchecked() },
        InputConfig::default().with_pull(Pull::Up),
    );
    let mut scl_out = Output::new(
        unsafe { scl.clone_unchecked() },
        Level::High,
        OutputConfig::default(),
    );
    recover_i2c_bus(&mut sda_in, &mut scl_out, delay);
}
