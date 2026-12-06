//! LilyGo T-Deck Plus trackball driver (async, Embassy).
//!
//! Hardware (pin map and polarity from WADAMESH `TDeckTrackball.cpp`, which was
//! calibrated on the device):
//!   - Four Hall-sensor direction lines: UP = GPIO15, DOWN = GPIO3,
//!     LEFT = GPIO2, RIGHT = GPIO1. Active-low with internal pull-ups.
//!     Each magnet flip toggles the line (rising or falling), so we watch
//!     **both edges** (`wait_for_any_edge`) for 2x resolution and much crisper
//!     side-to-side response.
//!   - Centre click on GPIO0 (BOOT), active-low.
//!
//! Screen mapping: the trackball axes are inverted on both axes relative to the
//! landscape screen (a 180 degree rotation), so the physical UP line produces a
//! screen-DOWN step, and so on. This is WADAMESH's ROT_270 calibration.
//!
//! Each direction axis runs in its own task so edges on one axis never cancel or
//! mask edges on another axis. Events are pushed into [`TRACKBALL_EVENTS`] and
//! drained by the render loop in `main.rs`, so no UI state is touched from the tasks.

use core::sync::atomic::{AtomicU32, Ordering};

use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, channel::Channel};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::gpio::{Event, Input};

/// Screen-space direction of one encoder step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Up,
    Down,
    Left,
    Right,
}

/// A decoded trackball event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackballEvent {
    Step(Dir),
    ClickDown,
    ClickUp,
}

/// Capacity 32 covers a full burst of fast rotation between two render frames.
pub static TRACKBALL_EVENTS: Channel<CriticalSectionRawMutex, TrackballEvent, 32> = Channel::new();

/// Events dropped because the channel was full. Diagnostic counter.
pub static DROPPED_EVENTS: AtomicU32 = AtomicU32::new(0);

/// Short per-axis blanking window after an edge to reject Hall-sensor bounce
/// without eating deliberate fast rolls.
const AXIS_DEBOUNCE: Duration = Duration::from_millis(15);
const CLICK_DEBOUNCE: Duration = Duration::from_millis(25);
const CLICK_POLL: Duration = Duration::from_millis(10);

/// Click-jitter guard (SPEC.md): pressing the ball nudges the Hall rollers, so roll
/// steps within this window after a confirmed press are discarded. Stops a press
/// from moving focus or scrolling a list out from under the tap.
const CLICK_STEP_GUARD_MS: u32 = 80;

/// Embassy time (ms, truncated to 32 bits) of the most recent confirmed press. 0 means
/// none yet. The ESP32-S3 has no 64-bit atomics, and wrapping arithmetic keeps the
/// 80 ms window correct across the ~49-day counter wrap.
static LAST_CLICK_MS: AtomicU32 = AtomicU32::new(0);

fn send(event: TrackballEvent) {
    if TRACKBALL_EVENTS.try_send(event).is_err() {
        DROPPED_EVENTS.fetch_add(1, Ordering::Relaxed);
    }
}

fn now_ms() -> u32 {
    Instant::now().as_millis() as u32
}

fn click_guard_active() -> bool {
    let pressed_at = LAST_CLICK_MS.load(Ordering::Relaxed);
    pressed_at != 0 && now_ms().wrapping_sub(pressed_at) < CLICK_STEP_GUARD_MS
}

/// Watches both edges on a single Hall-sensor direction line and emits `dir`.
/// Spawned 4 times (once per axis) so no axis can cancel or starve another.
#[embassy_executor::task(pool_size = 4)]
pub async fn axis_task(mut pin: Input<'static>, dir: Dir) {
    loop {
        pin.wait_for_any_edge().await;
        if !click_guard_active() {
            send(TrackballEvent::Step(dir));
        }
        Timer::after(AXIS_DEBOUNCE).await;
    }
}

/// Debounced centre click. Emits `ClickDown` once the line has been low for the
/// debounce window, and `ClickUp` once it has stayed high for the same window.
#[embassy_executor::task]
pub async fn click_task(mut click: Input<'static>) {
    // Active-low click wakes the chip from light sleep via the digital GPIO path.
    click.listen(Event::FallingEdge);
    loop {
        click.wait_for_falling_edge().await;
        Timer::after(CLICK_DEBOUNCE).await;
        if !click.is_low() {
            // Bounce; the press did not last.
            continue;
        }
        // Stamp the press before sending so the step guard applies from this moment on.
        LAST_CLICK_MS.store(now_ms().max(1), Ordering::Relaxed);
        send(TrackballEvent::ClickDown);

        // Poll for release rather than waiting on a rising edge, so a release that
        // happens during the debounce cannot be missed.
        loop {
            Timer::after(CLICK_POLL).await;
            if click.is_high() {
                break;
            }
        }
        Timer::after(CLICK_DEBOUNCE).await;
        send(TrackballEvent::ClickUp);
    }
}
