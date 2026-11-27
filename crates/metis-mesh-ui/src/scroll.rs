//! Trackball roll-to-scroll: per-frame velocity curve, dominant-axis locking, and
//! residual momentum.
//!
//! Values follow SPEC.md, "High-Precision Trackball Engine":
//!   * one raw tick in a frame -> 14 px,
//!   * 2..=3 ticks -> 24 px per tick,
//!   * 4+ ticks -> 36 px per tick, plus a residual glide over the next 3 frames
//!     (0.5x decay per frame),
//!   * whichever axis dominates (2x the other) wins; the other axis is locked to 0.
//!
//! Pure logic with no Slint types, so the curve can be unit tested on the host.
//! [`crate::focus::FocusController`] owns the per-frame tick counts and dispatches
//! the resulting `PointerScrolled` events.

/// One raw tick (one Hall edge in one frame) scrolls this many logical px.
pub const SINGLE_TICK_PX: f32 = 14.0;
/// Bursts of 2..=3 ticks in one frame scroll this many px per tick.
pub const SMALL_BURST_PX_PER_TICK: f32 = 24.0;
/// Bursts of 4 or more ticks in one frame scroll this many px per tick.
pub const FAST_BURST_PX_PER_TICK: f32 = 36.0;
/// Tick count in one frame at which a burst counts as fast and starts momentum.
pub const FAST_BURST_TICKS: u32 = 4;
/// Momentum glides for this many frames after a fast burst.
pub const MOMENTUM_FRAMES: u8 = 3;
/// Velocity multiplier applied after each residual frame.
pub const MOMENTUM_DECAY: f32 = 0.5;

/// Signed logical-pixel distance for `ticks` raw ticks on one axis within one frame.
pub fn px_for_ticks(ticks: i32) -> f32 {
    let n = ticks.unsigned_abs();
    let per_tick = match n {
        0 => return 0.0,
        1 => SINGLE_TICK_PX,
        2..=3 => SMALL_BURST_PX_PER_TICK,
        _ => FAST_BURST_PX_PER_TICK,
    };
    let px = per_tick * n as f32;
    if ticks < 0 {
        -px
    } else {
        px
    }
}

/// Dominant-axis locking: when one axis has at least twice the ticks of the other,
/// the weaker axis is zeroed so diagonal jitter does not drift a scroll sideways.
pub fn dominant_axis(tx: i32, ty: i32) -> (i32, i32) {
    let ax = tx.unsigned_abs();
    let ay = ty.unsigned_abs();
    if ay >= ax.saturating_mul(2) {
        (0, ty)
    } else if ax >= ay.saturating_mul(2) {
        (tx, 0)
    } else {
        (tx, ty)
    }
}

/// Residual glide for one axis. Started by a fast burst; each frame returns the
/// remaining distance and decays it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Momentum {
    velocity_px: f32,
    frames_left: u8,
}

impl Momentum {
    /// Returns this frame's residual distance (0 when no glide is running).
    pub fn step(&mut self) -> f32 {
        if self.frames_left == 0 {
            return 0.0;
        }
        let out = self.velocity_px;
        self.velocity_px *= MOMENTUM_DECAY;
        self.frames_left -= 1;
        out
    }

    /// Starts (or replaces) a glide that begins on the next frame. The first residual
    /// frame moves half of the fast frame's distance, then 1/4, then 1/8.
    pub fn start(&mut self, fast_frame_px: f32) {
        self.velocity_px = fast_frame_px * MOMENTUM_DECAY;
        self.frames_left = MOMENTUM_FRAMES;
    }

    pub fn cancel(&mut self) {
        *self = Self::default();
    }

    pub fn is_running(&self) -> bool {
        self.frames_left > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_tick_is_fine_step() {
        assert_eq!(px_for_ticks(0), 0.0);
        assert_eq!(px_for_ticks(1), 14.0);
        assert_eq!(px_for_ticks(-1), -14.0);
    }

    #[test]
    fn small_bursts_are_24_px_per_tick() {
        assert_eq!(px_for_ticks(2), 48.0);
        assert_eq!(px_for_ticks(3), 72.0);
        assert_eq!(px_for_ticks(-3), -72.0);
    }

    #[test]
    fn fast_bursts_are_36_px_per_tick() {
        assert_eq!(px_for_ticks(4), 144.0);
        assert_eq!(px_for_ticks(10), 360.0);
        assert_eq!(px_for_ticks(-5), -180.0);
    }

    #[test]
    fn dominant_axis_locks_the_weaker_axis() {
        assert_eq!(dominant_axis(5, 2), (5, 0));
        assert_eq!(dominant_axis(1, -2), (0, -2));
        assert_eq!(dominant_axis(3, 2), (3, 2));
        assert_eq!(dominant_axis(0, 0), (0, 0));
    }

    #[test]
    fn momentum_glides_for_three_decaying_frames() {
        let mut m = Momentum::default();
        m.start(144.0);
        assert!(m.is_running());
        assert_eq!(m.step(), 72.0);
        assert_eq!(m.step(), 36.0);
        assert_eq!(m.step(), 18.0);
        assert!(!m.is_running());
        assert_eq!(m.step(), 0.0);
    }

    #[test]
    fn cancel_stops_momentum_immediately() {
        let mut m = Momentum::default();
        m.start(100.0);
        m.step();
        m.cancel();
        assert!(!m.is_running());
        assert_eq!(m.step(), 0.0);
    }
}
