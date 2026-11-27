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
use embassy_time::{Duration, Timer};
use esp_hal::gpio::Input;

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

fn send(event: TrackballEvent) {
    if TRACKBALL_EVENTS.try_send(event).is_err() {
        DROPPED_EVENTS.fetch_add(1, Ordering::Relaxed);
    }
}

/// Watches both edges on a single Hall-sensor direction line and emits `dir`.
/// Spawned 4 times (once per axis) so no axis can cancel or starve another.
#[embassy_executor::task(pool_size = 4)]
pub async fn axis_task(mut pin: Input<'static>, dir: Dir) {
    loop {
        pin.wait_for_any_edge().await;
        send(TrackballEvent::Step(dir));
        Timer::after(AXIS_DEBOUNCE).await;
    }
}

/// Debounced centre click. Emits `ClickDown` once the line has been low for the
/// debounce window, and `ClickUp` once it has stayed high for the same window.
#[embassy_executor::task]
pub async fn click_task(mut click: Input<'static>) {
    loop {
        click.wait_for_falling_edge().await;
        Timer::after(CLICK_DEBOUNCE).await;
        if !click.is_low() {
            // Bounce; the press did not last.
            continue;
        }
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
