//! Trackball hold-to-unlock.
//!
//! Holding Enter (the trackball click) on the lock screen for [`UNLOCK_HOLD_MS`]
//! unlocks the device. This is the only unlock path on hardware until the GT911
//! touch driver is in place (swipe-up is touch-only). The logic is shared by the
//! firmware frame loop and the desktop simulator, driven by a per-frame clock.
//!
//! Slint drives the hold through `trackball-hold-start` / `trackball-hold-end`
//! (sent by the root key scope while locked). [`UnlockController::tick`] advances the
//! countdown and unlocks when it completes.

use alloc::rc::Rc;
use core::cell::RefCell;

use crate::MetisMeshWindow;

/// How long Enter must be held on the lock screen to unlock.
pub const UNLOCK_HOLD_MS: u64 = 3_000;

#[derive(Default)]
struct Inner {
    now_ms: u64,
    hold_started_ms: Option<u64>,
}

/// Connects the lock-screen hold gesture to the `MetisMeshWindow` properties.
#[derive(Clone)]
pub struct UnlockController {
    inner: Rc<RefCell<Inner>>,
}

impl UnlockController {
    /// Wires the hold callbacks. Call once after creating the window.
    pub fn attach(ui: &MetisMeshWindow) -> Self {
        let inner = Rc::new(RefCell::new(Inner::default()));

        {
            let inner = inner.clone();
            ui.on_trackball_hold_start(move || {
                let mut state = inner.borrow_mut();
                let now = state.now_ms;
                state.hold_started_ms = Some(now);
            });
        }

        {
            let inner = inner.clone();
            ui.on_trackball_hold_end(move || {
                inner.borrow_mut().hold_started_ms = None;
            });
        }

        Self { inner }
    }

    /// Advances the hold countdown. Call once per frame, outside Slint callbacks.
    pub fn tick(&self, ui: &MetisMeshWindow, now_ms: u64) {
        let (holding, unlock) = {
            let mut state = self.inner.borrow_mut();
            state.now_ms = now_ms;

            // A hold only means something while the device is locked.
            if !ui.get_locked() {
                state.hold_started_ms = None;
            }

            match state.hold_started_ms {
                Some(started) => {
                    let elapsed = now_ms.saturating_sub(started);
                    if elapsed >= UNLOCK_HOLD_MS {
                        state.hold_started_ms = None;
                        (false, true)
                    } else {
                        // Keep the countdown and progress bar in step with the clock.
                        let secs_left = (UNLOCK_HOLD_MS - elapsed).div_ceil(1_000).max(1) as i32;
                        let progress = elapsed as f32 / UNLOCK_HOLD_MS as f32;
                        ui.set_unlock_secs_left(secs_left);
                        ui.set_unlock_progress(progress);
                        (true, false)
                    }
                }
                None => (false, false),
            }
        };

        if unlock {
            ui.set_unlock_holding(false);
            ui.set_unlock_progress(0.0);
            ui.set_locked(false);
        } else {
            if ui.get_unlock_holding() != holding {
                ui.set_unlock_holding(holding);
            }
            if !holding && ui.get_unlock_progress() != 0.0 {
                ui.set_unlock_progress(0.0);
            }
        }
    }
}
