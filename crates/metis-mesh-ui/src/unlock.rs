//! Lock-screen unlock paths: trackball hold-to-unlock and optional PIN unlock.
//!
//! Holding Enter (the trackball click) on the lock screen for [`UNLOCK_HOLD_MS`]
//! unlocks the device (swipe-up is the touch equivalent, handled in Slint). When
//! a PIN is configured in Settings (`pin_lock_enabled` + a stored PIN hash, fed in
//! via [`UnlockController::set_pin_lock`]), those same gestures open the
//! Enter-PIN overlay instead of unlocking: the idle lock screen never shows PIN
//! UI, and only once the entry stage is open does the Q10 keyboard drive
//! `pin-char` / `pin-backspace` / `pin-submit` (Esc or the overlay's Cancel
//! button backs out to the idle lock screen). This controller owns the entry
//! stage, the buffer, the dot feedback, verification, and a failure lockout.
//!
//! **Auto-submit:** once the typed length matches the stored `unlock_pin_len`
//! (4–8), verification runs immediately — same hash check, fail counter, and
//! exponential lockout as Enter. Length is not a secret (the range is public);
//! guessing still requires the full passcode and trips lockout after failures.
//!
//! The logic is shared by the firmware frame loop and the desktop simulator,
//! driven by a per-frame clock ([`UnlockController::tick`]).

use alloc::rc::Rc;
use alloc::string::String;
use core::cell::RefCell;

use slint::{ComponentHandle, SharedString};

use crate::MetisMeshWindow;

/// How long Enter must be held on the lock screen to unlock.
pub const UNLOCK_HOLD_MS: u64 = 3_000;

/// Unlock passcode length bounds, shared with Settings setup via core.
const PIN_MIN_LEN: usize = metis_mesh_core::settings::UNLOCK_PIN_MIN_LEN;
const PIN_MAX_LEN: usize = metis_mesh_core::settings::UNLOCK_PIN_MAX_LEN;
/// Wrong entries tolerated before the lockout starts.
const PIN_MAX_FAILS: u32 = 5;
/// Base lockout after the first trip of the fail counter (grows exponentially).
const PIN_LOCKOUT_BASE_MS: u64 = 30_000;
/// Cap for exponential lockout backoff.
const PIN_LOCKOUT_MAX_MS: u64 = 8 * 60_000;

#[derive(Default)]
struct Inner {
    now_ms: u64,
    hold_started_ms: Option<u64>,
    // PIN state (fed from Settings by the host).
    pin_enabled: bool,
    pin_hash: String,
    pin_salt: String,
    /// Expected passcode length (4–8). 0 means unknown (legacy flash) — then
    /// auto-submit only at [`PIN_MAX_LEN`]; Enter still submits earlier.
    pin_len: usize,
    /// True while the Enter-PIN overlay (stage 2) is open.
    pin_entry_active: bool,
    pin_buffer: String,
    pin_fails: u32,
    pin_lockout_until_ms: u64,
    last_lockout_secs: i32,
}

impl Inner {
    fn pin_required(&self) -> bool {
        self.pin_enabled && !self.pin_hash.is_empty()
    }

    fn lockout_remaining_ms(&self) -> u64 {
        self.pin_lockout_until_ms.saturating_sub(self.now_ms)
    }
}

fn dots_string(len: usize) -> String {
    let mut s = String::with_capacity(len * 3);
    for _ in 0..len {
        s.push('\u{25CF}');
    }
    s
}

/// Opens or closes the PIN-entry stage, always with a fresh buffer. Opening
/// happens on the unlock gesture; closing on Cancel / Esc / unlock / reset.
fn set_pin_entry(inner: &Rc<RefCell<Inner>>, ui: &MetisMeshWindow, active: bool) {
    {
        let mut state = inner.borrow_mut();
        state.pin_entry_active = active;
        state.pin_buffer.clear();
    }
    if active {
        ui.set_unlock_holding(false);
        ui.set_unlock_progress(0.0);
    }
    ui.set_pin_dots(SharedString::new());
    ui.set_pin_message(SharedString::new());
    ui.set_pin_entry_active(active);
}

/// Verifies the buffered PIN against the stored hash. On success the device
/// unlocks; on failure the buffer clears and the failure counter/lockout advance.
fn verify_pin(inner: &Rc<RefCell<Inner>>, ui: &MetisMeshWindow) {
    let success = {
        let mut state = inner.borrow_mut();
        if !ui.get_locked()
            || !state.pin_required()
            || !state.pin_entry_active
            || state.lockout_remaining_ms() > 0
        {
            return;
        }
        let ok = state.pin_buffer.chars().count() >= PIN_MIN_LEN
            && metis_mesh_core::settings::unlock_pin_matches(
                &state.pin_hash,
                &state.pin_salt,
                &state.pin_buffer,
            );
        state.pin_buffer.clear();
        if ok {
            state.pin_fails = 0;
            state.pin_lockout_until_ms = 0;
            state.last_lockout_secs = 0;
            state.pin_entry_active = false;
        } else {
            state.pin_fails = state.pin_fails.saturating_add(1);
            if state.pin_fails >= PIN_MAX_FAILS {
                // Exponential backoff: 30s → 2m → 8m cap, based on how many
                // lockout trips have occurred (fails / MAX).
                let trips = (state.pin_fails / PIN_MAX_FAILS).saturating_sub(1).min(4);
                let mut lock_ms = PIN_LOCKOUT_BASE_MS;
                for _ in 0..trips {
                    lock_ms = (lock_ms.saturating_mul(4)).min(PIN_LOCKOUT_MAX_MS);
                }
                state.pin_lockout_until_ms = state.now_ms.saturating_add(lock_ms);
            }
        }
        ok
    };

    ui.set_pin_dots(SharedString::new());
    if success {
        set_pin_entry(inner, ui, false);
        ui.set_locked(false);
    } else if inner.borrow().lockout_remaining_ms() > 0 {
        ui.set_pin_message(SharedString::from("Too many tries — wait"));
    } else {
        ui.set_pin_message(SharedString::from("Wrong PIN"));
    }
}

/// Connects the lock-screen unlock gestures to the `MetisMeshWindow` properties.
#[derive(Clone)]
pub struct UnlockController {
    inner: Rc<RefCell<Inner>>,
}

impl UnlockController {
    /// Wires the hold/PIN callbacks. Call once after creating the window.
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

        {
            let inner = inner.clone();
            let ui_weak = ui.as_weak();
            ui.on_pin_char(move |text| {
                let Some(ui) = ui_weak.upgrade() else { return };
                if !ui.get_locked() {
                    return;
                }
                let mut chs = text.chars();
                let Some(ch) = chs.next() else { return };
                // Passcodes allow letters, numbers and symbols (an inner space
                // too); anything else (arrows, function keys, control chars) is
                // not passcode material and is ignored.
                if chs.next().is_some() || !(ch.is_ascii_graphic() || ch == ' ') {
                    return;
                }
                let (dots, ready) = {
                    let mut state = inner.borrow_mut();
                    if !state.pin_required()
                        || !state.pin_entry_active
                        || state.lockout_remaining_ms() > 0
                        || state.pin_buffer.chars().count() >= PIN_MAX_LEN
                    {
                        return;
                    }
                    state.pin_buffer.push(ch);
                    // Character count (not bytes) — matches Settings setup /
                    // `unlock_pin_len` so auto-submit fires at the real length.
                    let len = state.pin_buffer.chars().count();
                    // Auto-submit once the typed length matches the stored PIN
                    // length (or at the hard max when length is unknown/legacy).
                    let target = if (PIN_MIN_LEN..=PIN_MAX_LEN).contains(&state.pin_len) {
                        state.pin_len
                    } else {
                        PIN_MAX_LEN
                    };
                    (dots_string(len), len >= target)
                };
                ui.set_pin_dots(SharedString::from(dots.as_str()));
                if ready {
                    verify_pin(&inner, &ui);
                }
            });
        }

        {
            let inner = inner.clone();
            let ui_weak = ui.as_weak();
            ui.on_pin_backspace(move || {
                let Some(ui) = ui_weak.upgrade() else { return };
                if !ui.get_locked() {
                    return;
                }
                let dots = {
                    let mut state = inner.borrow_mut();
                    if !state.pin_entry_active {
                        return;
                    }
                    state.pin_buffer.pop();
                    dots_string(state.pin_buffer.len())
                };
                ui.set_pin_dots(SharedString::from(dots.as_str()));
            });
        }

        {
            let inner = inner.clone();
            let ui_weak = ui.as_weak();
            ui.on_pin_submit(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    verify_pin(&inner, &ui);
                }
            });
        }

        // Swipe-up on a PIN device asks for the entry stage, not an unlock.
        {
            let inner = inner.clone();
            let ui_weak = ui.as_weak();
            ui.on_pin_unlock_request(move || {
                let Some(ui) = ui_weak.upgrade() else { return };
                if ui.get_locked() && inner.borrow().pin_required() {
                    set_pin_entry(&inner, &ui, true);
                }
            });
        }

        // Cancel button / Esc leaves the entry stage, still locked.
        {
            let inner = inner.clone();
            let ui_weak = ui.as_weak();
            ui.on_pin_cancel(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    set_pin_entry(&inner, &ui, false);
                }
            });
        }

        Self { inner }
    }

    /// Feeds the PIN configuration from Settings. Call on boot and whenever
    /// settings are (re)applied. An empty hash disables PIN unlock even when
    /// `enabled` is set (no PIN configured yet). `pin_len` is the stored
    /// character count (4–8); pass 0 when unknown so entry falls back to
    /// auto-submit only at the maximum length.
    ///
    /// Never silently clears [`Inner::pin_entry_active`]: that flag must stay in
    /// lock-step with the Slint `pin-entry-active` prop (keyboard routing uses
    /// the prop; input handling uses Inner). Closing the stage is owned by
    /// [`set_pin_entry`] / tick when the PIN is cleared or the device unlocks.
    pub fn set_pin_lock(
        &self,
        ui: &MetisMeshWindow,
        enabled: bool,
        pin_hash_hex: &str,
        pin_len: usize,
        pin_salt_hex: &str,
        persisted_fails: u32,
        lockout_until_unix: u32,
        now_unix: u32,
    ) {
        let clear_dots = {
            let mut state = self.inner.borrow_mut();
            state.pin_enabled = enabled;
            state.pin_salt = pin_salt_hex.into();
            let len = if (PIN_MIN_LEN..=PIN_MAX_LEN).contains(&pin_len) {
                pin_len
            } else {
                0
            };
            let mut cleared = false;
            if state.pin_hash != pin_hash_hex {
                state.pin_hash = pin_hash_hex.into();
                state.pin_buffer.clear();
                cleared = true;
            }
            // Restore persisted fail/lockout across reboot (unix-based lockout).
            state.pin_fails = persisted_fails;
            if lockout_until_unix > now_unix {
                let remain_s = u64::from(lockout_until_unix - now_unix);
                state.pin_lockout_until_ms = state.now_ms.saturating_add(remain_s.saturating_mul(1_000));
            } else if state.pin_hash == pin_hash_hex {
                // Keep in-session lockout; only clear when hash changed above.
            }
            if state.pin_len != len {
                state.pin_len = len;
                state.pin_buffer.clear();
                cleared = true;
            }
            cleared && state.pin_entry_active
        };
        if clear_dots {
            ui.set_pin_dots(SharedString::new());
        }
    }

    /// Snapshot fail counter / lockout for Settings persistence after a verify attempt.
    pub fn pin_security_snapshot(&self, now_unix: u32) -> (u8, u32) {
        let state = self.inner.borrow();
        let lockout_until = if state.pin_lockout_until_ms > state.now_ms {
            let remain_ms = state.pin_lockout_until_ms - state.now_ms;
            now_unix.saturating_add((remain_ms / 1_000) as u32)
        } else {
            0
        };
        (state.pin_fails.min(u32::from(u8::MAX)) as u8, lockout_until)
    }

    /// Advances the hold countdown and the PIN lockout timer. Call once per
    /// frame, outside Slint callbacks.
    pub fn tick(&self, ui: &MetisMeshWindow, now_ms: u64) {
        let (holding, unlock) = {
            let mut state = self.inner.borrow_mut();
            state.now_ms = now_ms;

            // A hold only means something while locked and not already typing
            // the PIN (Enter means Submit in the entry stage, not "hold").
            // With a PIN configured the completed hold opens PIN entry below.
            if !ui.get_locked() || state.pin_entry_active {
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
            if self.inner.borrow().pin_required() {
                // PIN devices ask for the passcode instead of unlocking.
                set_pin_entry(&self.inner, ui, true);
            } else {
                ui.set_locked(false);
            }
        } else {
            if ui.get_unlock_holding() != holding {
                ui.set_unlock_holding(holding);
            }
            if !holding && ui.get_unlock_progress() != 0.0 {
                ui.set_unlock_progress(0.0);
            }
        }

        // The entry stage only exists while locked with a PIN required:
        // re-locking, unlocking, or a Settings change all close it so the
        // next lock always starts from the idle screen.
        if self.inner.borrow().pin_entry_active
            && (!ui.get_locked() || !self.inner.borrow().pin_required())
        {
            set_pin_entry(&self.inner, ui, false);
        }

        // PIN lockout countdown (only while locked; the message updates once per
        // second, not per frame).
        if ui.get_locked() {
            let mut state = self.inner.borrow_mut();
            if state.pin_required() {
                let remaining = state.lockout_remaining_ms();
                if remaining > 0 {
                    let secs = remaining.div_ceil(1_000) as i32;
                    if secs != state.last_lockout_secs {
                        state.last_lockout_secs = secs;
                        drop(state);
                        ui.set_pin_message(SharedString::from(
                            alloc::format!("Try again in {secs}s").as_str(),
                        ));
                    }
                } else if state.pin_fails >= PIN_MAX_FAILS {
                    // Lockout just expired: allow fresh tries.
                    state.pin_fails = 0;
                    state.last_lockout_secs = 0;
                    drop(state);
                    ui.set_pin_message(SharedString::new());
                }
            }
        }
    }
}
