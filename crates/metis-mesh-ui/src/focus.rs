//! Trackball spatial focus.
//!
//! [`FocusModel`] is plain Rust (no Slint types besides nothing at all) so the
//! navigation rules can be unit tested on the host. [`FocusController`] glues the
//! model to the `FocusRegistry` global declared in `ui/focus_target.slint`:
//!
//! * Slint targets report their rectangles through `register` / `unregister`.
//! * Trackball steps and arrow keys arrive through `step(dir)`.
//! * Enter (trackball click) arrives through `activate-pressed` / `activate-released`
//!   while unlocked; the controller turns that into a pointer press/release at the
//!   centre of the focused target, dispatched from [`FocusController::flush_pointer`]
//!   so it never runs re-entrantly inside a Slint key handler.
//! * [`FocusController::tick`] runs once per frame: it detects screen changes,
//!   re-registers targets, hides the ring after idle time, and pushes the focused
//!   rectangle back to Slint for the `FocusRing` overlay.
//! * A roll that cannot move focus (no target that way, or an app screen with no
//!   focus targets at all) becomes a scroll tick. [`FocusController::flush_pointer`]
//!   turns each frame's ticks into a `PointerScrolled` event at the focused target
//!   (or the screen centre) so the Flickable under it scrolls, with momentum.

use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;

use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition};

use crate::scroll::{self, Momentum, FAST_BURST_TICKS};
use crate::{FocusRegistry, MetisMeshWindow};

/// The ring disappears after this much time without trackball or key input.
pub const RING_IDLE_MS: u64 = 3_000;

/// Window size in logical px (matches `Theme.screen-w` / `screen-h`).
const SCREEN_W: f32 = 320.0;
const SCREEN_H: f32 = 240.0;
/// Scroll anchor when nothing is focused: the middle of the app viewport.
const SCREEN_CENTER: (f32, f32) = (SCREEN_W * 0.5, SCREEN_H * 0.5);

/// Direction of a trackball step or arrow key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
    Up,
    Down,
    Left,
    Right,
}

impl Dir {
    /// Parses the string used by the Slint `step(string)` callback.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "up" => Some(Dir::Up),
            "down" => Some(Dir::Down),
            "left" => Some(Dir::Left),
            "right" => Some(Dir::Right),
            _ => None,
        }
    }
}

/// Logical-pixel rectangle, origin at the window's top-left corner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn center(&self) -> (f32, f32) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }

    /// Rejects empty and non-finite rectangles coming from layout.
    pub fn is_usable(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.w.is_finite()
            && self.h.is_finite()
            && self.w > 0.0
            && self.h > 0.0
    }
}

#[derive(Clone, Debug)]
struct Target {
    screen: String,
    id: String,
    rect: Rect,
}

/// Registry of focusable targets for the active screen plus the current focus.
#[derive(Default, Debug)]
pub struct FocusModel {
    active: String,
    targets: Vec<Target>,
    focused_id: Option<String>,
    /// Centre of a focused target that disappeared (scrolled away or unregistered).
    /// The next step resumes from here instead of jumping back to the top-left.
    lost_center: Option<(f32, f32)>,
}

impl FocusModel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn active_screen(&self) -> &str {
        &self.active
    }

    /// Switches the active screen. Returns `true` when the screen actually changed.
    /// Targets that belong to other screens are dropped and the current focus is
    /// cleared. Targets already registered for the new screen are kept, because Slint
    /// can instantiate a screen's subtree before the frame loop notices the change.
    pub fn set_active_screen(&mut self, screen: &str) -> bool {
        if self.active == screen {
            return false;
        }
        self.active.clear();
        self.active.push_str(screen);
        self.targets.retain(|t| t.screen == screen);
        self.focused_id = None;
        self.lost_center = None;
        true
    }

    /// Drops every stored target but keeps the active screen and the focused id, so
    /// focus survives a refresh when the same target registers again.
    pub fn clear_targets(&mut self) {
        self.targets.clear();
    }

    /// Inserts or updates a target. Targets for every screen are stored; only the
    /// active screen's targets are navigable. Returns `true` when the stored
    /// rectangle changed.
    pub fn register(&mut self, screen: &str, id: &str, rect: Rect) -> bool {
        if screen.is_empty() || id.is_empty() || !rect.is_usable() {
            return false;
        }
        if let Some(existing) = self
            .targets
            .iter_mut()
            .find(|t| t.id == id && t.screen == screen)
        {
            if existing.rect == rect {
                return false;
            }
            existing.rect = rect;
            return true;
        }
        self.targets.push(Target {
            screen: String::from(screen),
            id: String::from(id),
            rect,
        });
        true
    }

    /// Removes a target. Returns `true` when something was removed.
    pub fn unregister(&mut self, screen: &str, id: &str) -> bool {
        let was_focused = screen == self.active && self.focused_id.as_deref() == Some(id);
        let lost = if was_focused {
            self.targets
                .iter()
                .find(|t| t.id == id && t.screen == screen)
                .map(|t| t.rect.center())
        } else {
            None
        };
        let before = self.targets.len();
        self.targets.retain(|t| !(t.id == id && t.screen == screen));
        let removed = self.targets.len() != before;
        if removed && was_focused {
            self.focused_id = None;
            self.lost_center = lost;
        }
        removed
    }

    /// Moves focus to the nearest target in `dir`. With no valid focus the first
    /// step picks the top-left target. There is no wrap-around: at an edge the focus
    /// stays where it is. Returns `true` when the focused target changed.
    pub fn navigate(&mut self, dir: Dir) -> bool {
        if self.targets.is_empty() {
            return false;
        }

        let (origin, current) = match self.focused_index() {
            Some(index) => (self.targets[index].rect.center(), Some(index)),
            None => match self.lost_center {
                // Focus was lost to a scroll or unregister: resume from where it was.
                // If nothing lies that way, report no move so the caller scrolls.
                Some(origin) => (origin, None),
                // No focus at all: the first step picks the top-left target.
                None => {
                    return match self.top_left_index() {
                        Some(index) => {
                            self.focused_id = Some(self.targets[index].id.clone());
                            true
                        }
                        None => false,
                    };
                }
            },
        };

        match self.best_in_direction(origin, dir, current) {
            Some(index) => {
                self.focused_id = Some(self.targets[index].id.clone());
                self.lost_center = None;
                true
            }
            None => false,
        }
    }

    /// Nearest active-screen target strictly ahead of `origin` in `dir`, skipping
    /// `exclude` (the currently focused target, if any).
    fn best_in_direction(
        &self,
        origin: (f32, f32),
        dir: Dir,
        exclude: Option<usize>,
    ) -> Option<usize> {
        let mut best: Option<(usize, f32)> = None;
        for (index, target) in self.targets.iter().enumerate() {
            if Some(index) == exclude || target.screen != self.active {
                continue;
            }
            if let Some(score) = directional_score(origin, target.rect.center(), dir) {
                match best {
                    Some((_, best_score)) if best_score <= score => {}
                    _ => best = Some((index, score)),
                }
            }
        }
        best.map(|(index, _)| index)
    }

    /// Rectangle of the focused target, if it is still registered on the active screen.
    pub fn focused_rect(&self) -> Option<Rect> {
        self.focused_index().map(|i| self.targets[i].rect)
    }

    /// Centre of the focused target, used for synthetic pointer taps.
    pub fn focused_center(&self) -> Option<(f32, f32)> {
        self.focused_rect().map(|r| r.center())
    }

    pub fn focused_id(&self) -> Option<&str> {
        self.focused_index().map(|i| self.targets[i].id.as_str())
    }

    /// Drops the focus deliberately (idle timeout, touch). Unlike losing a target to a
    /// scroll, this forgets the last position so the next step starts at the top-left.
    pub fn clear_focus(&mut self) {
        self.focused_id = None;
        self.lost_center = None;
    }

    /// Number of targets navigable on the active screen.
    pub fn target_count(&self) -> usize {
        self.targets.iter().filter(|t| t.screen == self.active).count()
    }

    fn focused_index(&self) -> Option<usize> {
        let id = self.focused_id.as_deref()?;
        self.targets
            .iter()
            .position(|t| t.id == id && t.screen == self.active)
    }

    fn top_left_index(&self) -> Option<usize> {
        let mut best: Option<usize> = None;
        for (index, target) in self.targets.iter().enumerate() {
            if target.screen != self.active {
                continue;
            }
            match best {
                None => best = Some(index),
                Some(b) => {
                    let current = &self.targets[b].rect;
                    let candidate = &target.rect;
                    if (candidate.y, candidate.x) < (current.y, current.x) {
                        best = Some(index);
                    }
                }
            }
        }
        best
    }
}

/// `f32::abs` is not available in `no_std` builds without libm, so use a local helper.
fn abs(v: f32) -> f32 {
    if v < 0.0 {
        -v
    } else {
        v
    }
}

/// Scores a candidate in direction `dir` from `from`. Returns `None` when the
/// candidate is not strictly ahead in that direction. Lower is better: the distance
/// along the direction plus twice the sideways offset, so a well-aligned target
/// beats a slightly closer one that is far off to the side.
fn directional_score(from: (f32, f32), to: (f32, f32), dir: Dir) -> Option<f32> {
    let dx = to.0 - from.0;
    let dy = to.1 - from.1;
    let (along, perp) = match dir {
        Dir::Up => (-dy, abs(dx)),
        Dir::Down => (dy, abs(dx)),
        Dir::Left => (-dx, abs(dy)),
        Dir::Right => (dx, abs(dy)),
    };
    if along <= 0.0 {
        None
    } else {
        Some(along + 2.0 * perp)
    }
}

#[derive(Default)]
struct Inner {
    model: FocusModel,
    now_ms: u64,
    ring_until_ms: Option<u64>,
    press_at: Option<(f32, f32)>,
    pending_press: Option<(f32, f32)>,
    pending_release: Option<(f32, f32)>,
    // Last values written to the Slint ring so unchanged frames do not touch properties.
    ring_written: Option<(bool, Option<Rect>)>,
    // Signed raw ticks accumulated this frame from rolls that could not move focus.
    // Each tick reveals content in the roll's direction: roll Left/Up are positive.
    scroll_ticks: (i32, i32),
    scroll_speed_scale: f32,
    mom_x: Momentum,
    mom_y: Momentum,
}

impl Inner {
    fn ring_active(&self) -> bool {
        matches!(self.ring_until_ms, Some(until) if self.now_ms < until)
    }

    fn show_ring(&mut self) {
        self.ring_until_ms = Some(self.now_ms + RING_IDLE_MS);
    }

    /// Cancels any residual scroll glide (focus moved, touch, screen change).
    fn stop_momentum(&mut self) {
        self.mom_x.cancel();
        self.mom_y.cancel();
    }

    /// Consumes this frame's scroll ticks and returns the logical-px scroll delta
    /// (`delta_x`, `delta_y`) in `PointerScrolled` convention, or `None` when idle.
    /// A positive delta moves content toward the top/left, so roll Down is negative.
    fn take_scroll_frame(&mut self) -> Option<(f32, f32)> {
        let (tx, ty) = scroll::dominant_axis(self.scroll_ticks.0, self.scroll_ticks.1);
        self.scroll_ticks = (0, 0);

        let base_x = scroll::px_for_ticks(tx);
        let base_y = scroll::px_for_ticks(ty);

        // Glide left over from an earlier fast burst, then let this frame's burst
        // start a new glide for the frames that follow.
        let dx = base_x + self.mom_x.step();
        let dy = base_y + self.mom_y.step();
        if tx.unsigned_abs() >= FAST_BURST_TICKS {
            self.mom_x.start(base_x);
        }
        if ty.unsigned_abs() >= FAST_BURST_TICKS {
            self.mom_y.start(base_y);
        }

        if dx == 0.0 && dy == 0.0 {
            None
        } else {
            Some((dx, dy))
        }
    }
}

/// Scroll-tick contribution of one roll step. Up/Left reveal content above/left,
/// which is a positive tick on that axis.
fn scroll_tick(dir: Dir) -> (i32, i32) {
    match dir {
        Dir::Up => (0, 1),
        Dir::Down => (0, -1),
        Dir::Left => (1, 0),
        Dir::Right => (-1, 0),
    }
}

/// Connects [`FocusModel`] to the Slint `FocusRegistry` global and the frame loop.
#[derive(Clone)]
pub struct FocusController {
    inner: Rc<RefCell<Inner>>,
}

impl FocusController {
    /// Wires every `FocusRegistry` callback. Call once after creating the window.
    pub fn attach(ui: &MetisMeshWindow) -> Self {
        let inner = Rc::new(RefCell::new(Inner::default()));
        let registry = ui.global::<FocusRegistry>();

        {
            let inner = inner.clone();
            registry.on_register(move |screen, id, x, y, w, h| {
                inner
                    .borrow_mut()
                    .model
                    .register(screen.as_str(), id.as_str(), Rect::new(x, y, w, h));
            });
        }

        {
            let inner = inner.clone();
            registry.on_unregister(move |screen, id| {
                inner
                    .borrow_mut()
                    .model
                    .unregister(screen.as_str(), id.as_str());
            });
        }

        {
            let inner = inner.clone();
            registry.on_clear_targets(move || {
                inner.borrow_mut().model.clear_targets();
            });
        }

        {
            let inner = inner.clone();
            registry.on_step(move |dir| {
                let Some(dir) = Dir::parse(dir.as_str()) else {
                    return;
                };
                let mut state = inner.borrow_mut();
                if state.model.navigate(dir) {
                    // Focus moved: a roll that lands on a target stops any glide.
                    state.stop_momentum();
                } else {
                    // Nothing that way: this roll scrolls the content instead.
                    let (tx, ty) = state.scroll_ticks;
                    let (dx, dy) = scroll_tick(dir);
                    state.scroll_ticks = (tx + dx, ty + dy);
                }
                state.show_ring();
            });
        }

        {
            let inner = inner.clone();
            registry.on_activate_pressed(move || {
                let mut state = inner.borrow_mut();
                // A tap needs a focused target; with none it is a no-op.
                let center = state.model.focused_center();
                state.press_at = center;
                state.pending_press = center;
                if center.is_some() {
                    state.show_ring();
                }
            });
        }

        {
            let inner = inner.clone();
            registry.on_activate_released(move || {
                let mut state = inner.borrow_mut();
                if let Some(center) = state.press_at.take() {
                    state.pending_release = Some(center);
                }
            });
        }

        Self { inner }
    }

    /// Call once per frame before drawing. Handles screen changes, ring timeout, and
    /// pushes the focused rectangle to the ring overlay.
    pub fn tick(&self, ui: &MetisMeshWindow, now_ms: u64) {
        let active = ui.get_active_screen();
        let registry = ui.global::<FocusRegistry>();

        let screen_changed = {
            let mut state = self.inner.borrow_mut();
            state.now_ms = now_ms;
            state.model.set_active_screen(active.as_str())
        };

        if screen_changed {
            // Hide the ring for the old screen and ask live targets to register again.
            // The borrow above is released first: their register callbacks borrow it.
            {
                let mut state = self.inner.borrow_mut();
                state.press_at = None;
                state.stop_momentum();
                state.scroll_ticks = (0, 0);
            }
            registry.set_ring_visible(false);
            registry.set_focused_id("".into());
            let generation = registry.get_generation().wrapping_add(1);
            registry.set_generation(generation);
        }

        let (visible, rect, id) = {
            let mut state = self.inner.borrow_mut();
            if !state.ring_active() && state.ring_until_ms.is_some() {
                // Idle timeout expired: unselect the focused control as well as hiding the ring
                // so a stray click later does not activate an invisible selection.
                state.ring_until_ms = None;
                state.model.clear_focus();
                state.press_at = None;
            }
            let rect = state.model.focused_rect();
            let visible = state.ring_active() && rect.is_some();
            let id = state.model.focused_id().map(String::from).unwrap_or_default();
            let current = (visible, if visible { rect } else { None });
            if state.ring_written == Some(current) {
                (None, None, None)
            } else {
                state.ring_written = Some(current);
                (Some(visible), rect, Some(id))
            }
        };

        if let Some(visible) = visible {
            registry.set_ring_visible(visible);
        }
        if let Some(id) = id {
            registry.set_focused_id(id.into());
        }
        if let Some(rect) = rect {
            registry.set_focus_x(rect.x);
            registry.set_focus_y(rect.y);
            registry.set_focus_w(rect.w);
            registry.set_focus_h(rect.h);
        }
    }

    /// Dispatches pending synthetic pointer press/release events and this frame's
    /// roll-to-scroll events. Call from the frame loop, never from inside a Slint
    /// callback.
    pub fn flush_pointer(&self, window: &slint::Window) {
        let (press, release, scroll) = {
            let mut state = self.inner.borrow_mut();
            let scroll = state.take_scroll_frame().map(|(dx, dy)| {
                // Scroll at the focused target when it lies inside the scrollable content area;
                // if focus is in the top bar/header (< 52px) or bottom dock/composer (> 195px),
                // anchor at SCREEN_CENTER so the active Flickable in Settings or Chat/DM scrolls.
                let anchor = match state.model.focused_center() {
                    Some((x, y)) if (52.0..=195.0).contains(&y) => (x, y),
                    _ => SCREEN_CENTER,
                };
                let scale = if state.scroll_speed_scale <= 0.0 {
                    1.5
                } else {
                    state.scroll_speed_scale
                };
                (anchor, (dx * scale, dy * scale))
            });
            (state.pending_press.take(), state.pending_release.take(), scroll)
        };

        if let Some((x, y)) = press {
            window.dispatch_event(WindowEvent::PointerPressed {
                position: LogicalPosition::new(x, y),
                button: PointerEventButton::Left,
            });
        }
        if let Some((x, y)) = release {
            window.dispatch_event(WindowEvent::PointerReleased {
                position: LogicalPosition::new(x, y),
                button: PointerEventButton::Left,
            });
        }
        if let Some(((x, y), (delta_x, delta_y))) = scroll {
            window.dispatch_event(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(x, y),
                delta_x,
                delta_y,
            });
        }
    }

    /// Sets the trackball scroll speed multiplier from the Settings level (`1..=5`).
    pub fn set_scroll_speed(&self, level: u8) {
        let scale = match level {
            1 => 0.75,
            2 => 1.0,
            3 => 1.5,
            4 => 2.1,
            _ => 2.8,
        };
        self.inner.borrow_mut().scroll_speed_scale = scale;
    }

    /// Clears the current focus and hides the ring (e.g. when the user switches to touch).
    pub fn clear_focus(&self) {
        let mut state = self.inner.borrow_mut();
        state.model.clear_focus();
        state.ring_until_ms = None;
        state.press_at = None;
        state.stop_momentum();
        state.scroll_ticks = (0, 0);
    }

    /// Number of targets currently registered for the active screen.
    pub fn target_count(&self) -> usize {
        self.inner.borrow().model.target_count()
    }

    /// Current focused target id, for logs and debugging.
    pub fn focused_id(&self) -> Option<String> {
        self.inner
            .borrow()
            .model
            .focused_id()
            .map(String::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model_with(screen: &str) -> FocusModel {
        let mut model = FocusModel::new();
        model.set_active_screen(screen);
        model
    }

    // Layout used by most tests (logical px):
    //   A (0,0)    B (120,0)
    //   C (0,100)  D (120,100)     each 100 x 50
    fn grid(model: &mut FocusModel, screen: &str) {
        model.register(screen, "A", Rect::new(0.0, 0.0, 100.0, 50.0));
        model.register(screen, "B", Rect::new(120.0, 0.0, 100.0, 50.0));
        model.register(screen, "C", Rect::new(0.0, 100.0, 100.0, 50.0));
        model.register(screen, "D", Rect::new(120.0, 100.0, 100.0, 50.0));
    }

    #[test]
    fn first_step_focuses_top_left() {
        let mut m = model_with("home");
        grid(&mut m, "home");
        assert_eq!(m.focused_id(), None);
        assert!(m.navigate(Dir::Down));
        assert_eq!(m.focused_id(), Some("A"));
    }

    #[test]
    fn steps_move_to_neighbours() {
        let mut m = model_with("home");
        grid(&mut m, "home");
        m.navigate(Dir::Down); // -> A
        assert!(m.navigate(Dir::Right));
        assert_eq!(m.focused_id(), Some("B"));
        assert!(m.navigate(Dir::Down));
        assert_eq!(m.focused_id(), Some("D"));
        assert!(m.navigate(Dir::Left));
        assert_eq!(m.focused_id(), Some("C"));
        assert!(m.navigate(Dir::Up));
        assert_eq!(m.focused_id(), Some("A"));
    }

    #[test]
    fn edges_do_not_wrap() {
        let mut m = model_with("home");
        grid(&mut m, "home");
        m.navigate(Dir::Down); // -> A
        assert!(!m.navigate(Dir::Up));
        assert!(!m.navigate(Dir::Left));
        assert_eq!(m.focused_id(), Some("A"));
        m.navigate(Dir::Right); // -> B
        assert!(!m.navigate(Dir::Right));
        assert_eq!(m.focused_id(), Some("B"));
    }

    #[test]
    fn prefers_aligned_target_over_closer_offset_target() {
        let mut m = model_with("home");
        m.register("home", "origin", Rect::new(90.0, 90.0, 20.0, 20.0)); // centre (100,100)
        // Straight right, 50 px away, no sideways offset: score 50.
        m.register("home", "aligned", Rect::new(140.0, 90.0, 20.0, 20.0));
        // Only 30 px away but 60 px lower: score 30 + 2*60 = 150.
        m.register("home", "offset", Rect::new(120.0, 150.0, 20.0, 20.0));
        m.focused_id = Some("origin".into());
        assert!(m.navigate(Dir::Right));
        assert_eq!(m.focused_id(), Some("aligned"));
    }

    #[test]
    fn ignores_targets_behind_the_origin() {
        let mut m = model_with("home");
        m.register("home", "origin", Rect::new(100.0, 100.0, 20.0, 20.0));
        m.register("home", "above", Rect::new(100.0, 0.0, 20.0, 20.0));
        m.focused_id = Some("origin".into());
        // "above" is only reachable going up; going down from origin finds nothing.
        assert!(!m.navigate(Dir::Down));
        assert_eq!(m.focused_id(), Some("origin"));
        assert!(m.navigate(Dir::Up));
        assert_eq!(m.focused_id(), Some("above"));
        // From "above", down must land back on origin, not stay put.
        assert!(m.navigate(Dir::Down));
        assert_eq!(m.focused_id(), Some("origin"));
    }

    #[test]
    fn other_screen_registrations_are_stored_but_not_navigable() {
        let mut m = model_with("home");
        assert!(m.register("drawer", "X", Rect::new(0.0, 0.0, 10.0, 10.0)));
        assert_eq!(m.target_count(), 0);
        assert!(!m.navigate(Dir::Down));
        // Switching to that screen keeps it and drops the home targets.
        m.register("home", "H", Rect::new(0.0, 0.0, 10.0, 10.0));
        assert!(m.set_active_screen("drawer"));
        assert_eq!(m.target_count(), 1);
        assert!(m.navigate(Dir::Right));
        assert_eq!(m.focused_id(), Some("X"));
    }

    #[test]
    fn invalid_rects_are_rejected() {
        let mut m = model_with("home");
        assert!(!m.register("home", "zero", Rect::new(0.0, 0.0, 0.0, 10.0)));
        assert!(!m.register("home", "nan", Rect::new(f32::NAN, 0.0, 10.0, 10.0)));
        assert!(!m.register("home", "", Rect::new(0.0, 0.0, 10.0, 10.0)));
        assert!(!m.register("", "x", Rect::new(0.0, 0.0, 10.0, 10.0)));
        assert_eq!(m.target_count(), 0);
    }

    #[test]
    fn changing_screen_clears_targets_and_focus() {
        let mut m = model_with("home");
        grid(&mut m, "home");
        m.navigate(Dir::Down);
        assert!(m.set_active_screen("drawer"));
        assert_eq!(m.target_count(), 0);
        assert_eq!(m.focused_id(), None);
        assert!(!m.set_active_screen("drawer"));
    }

    #[test]
    fn unregistering_focused_target_drops_focus() {
        let mut m = model_with("home");
        grid(&mut m, "home");
        m.navigate(Dir::Down); // -> A
        assert!(m.unregister("home", "A"));
        assert_eq!(m.focused_rect(), None);
        // Next step restarts from the top-left remaining target (B).
        assert!(m.navigate(Dir::Right));
        assert_eq!(m.focused_id(), Some("B"));
    }

    #[test]
    fn re_registering_updates_rect_and_keeps_focus() {
        let mut m = model_with("home");
        grid(&mut m, "home");
        m.navigate(Dir::Down); // -> A
        assert!(m.register("home", "A", Rect::new(5.0, 5.0, 100.0, 50.0)));
        assert!(!m.register("home", "A", Rect::new(5.0, 5.0, 100.0, 50.0)));
        assert_eq!(m.focused_id(), Some("A"));
        assert_eq!(m.focused_center(), Some((55.0, 30.0)));
    }

    #[test]
    fn dir_parse_accepts_only_known_names() {
        assert_eq!(Dir::parse("up"), Some(Dir::Up));
        assert_eq!(Dir::parse("right"), Some(Dir::Right));
        assert_eq!(Dir::parse("sideways"), None);
        assert_eq!(Dir::parse(""), None);
    }

    #[test]
    fn losing_focus_to_unregister_resumes_nearest_in_direction() {
        let mut m = model_with("home");
        grid(&mut m, "home");
        m.navigate(Dir::Down); // -> A
        m.navigate(Dir::Right); // -> B
        // B scrolls out of the window: its target unregisters while focused.
        assert!(m.unregister("home", "B"));
        assert_eq!(m.focused_id(), None);
        // Resume from B's old centre (170, 25): down lands on D, not the top-left A.
        assert!(m.navigate(Dir::Down));
        assert_eq!(m.focused_id(), Some("D"));
    }

    #[test]
    fn lost_focus_with_nothing_that_way_reports_no_move() {
        let mut m = model_with("home");
        grid(&mut m, "home");
        m.navigate(Dir::Down); // -> A
        m.navigate(Dir::Right); // -> B
        m.unregister("home", "B");
        // Nothing is above B's old position, so the roll must scroll instead.
        assert!(!m.navigate(Dir::Up));
        assert_eq!(m.focused_id(), None);
        // The remembered position survives a failed attempt.
        assert!(m.navigate(Dir::Down));
        assert_eq!(m.focused_id(), Some("D"));
    }

    #[test]
    fn deliberate_clear_forgets_lost_position() {
        let mut m = model_with("home");
        grid(&mut m, "home");
        m.navigate(Dir::Down); // -> A
        m.navigate(Dir::Right); // -> B
        m.unregister("home", "B");
        m.clear_focus();
        // A fresh start (idle timeout or touch) goes back to the top-left target.
        assert!(m.navigate(Dir::Down));
        assert_eq!(m.focused_id(), Some("A"));
    }

    #[test]
    fn app_screen_without_targets_never_moves_focus() {
        let mut m = model_with("");
        assert!(!m.navigate(Dir::Down));
        assert_eq!(m.focused_id(), None);
    }

    #[test]
    fn scroll_tick_signs_match_pointer_scroll_convention() {
        // Roll Down reveals content below: content moves up, so the tick is negative.
        assert_eq!(scroll_tick(Dir::Down), (0, -1));
        assert_eq!(scroll_tick(Dir::Up), (0, 1));
        assert_eq!(scroll_tick(Dir::Right), (-1, 0));
        assert_eq!(scroll_tick(Dir::Left), (1, 0));
    }

    #[test]
    fn frame_scroll_applies_curve_and_momentum() {
        let mut state = Inner::default();
        // Four ticks down in one frame: 36 px per tick, so 144 px negative now.
        state.scroll_ticks = (0, -4);
        assert_eq!(state.take_scroll_frame(), Some((0.0, -144.0)));
        // The glide continues for three frames at half, quarter, eighth strength.
        assert_eq!(state.take_scroll_frame(), Some((0.0, -72.0)));
        assert_eq!(state.take_scroll_frame(), Some((0.0, -36.0)));
        assert_eq!(state.take_scroll_frame(), Some((0.0, -18.0)));
        assert_eq!(state.take_scroll_frame(), None);
    }

    #[test]
    fn slow_frame_scrolls_without_momentum() {
        let mut state = Inner::default();
        state.scroll_ticks = (0, -1);
        assert_eq!(state.take_scroll_frame(), Some((0.0, -14.0)));
        assert_eq!(state.take_scroll_frame(), None);
    }

    #[test]
    fn dominant_axis_locks_diagonal_scroll() {
        let mut state = Inner::default();
        state.scroll_ticks = (1, -3);
        // |dy| >= 2|dx| so the horizontal tick is dropped.
        assert_eq!(state.take_scroll_frame(), Some((0.0, -72.0)));
    }
}
