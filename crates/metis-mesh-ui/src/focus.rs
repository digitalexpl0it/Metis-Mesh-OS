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

use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;

use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition};

use crate::{FocusRegistry, MetisMeshWindow};

/// The ring disappears after this much time without trackball or key input.
pub const RING_IDLE_MS: u64 = 3_000;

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
        let before = self.targets.len();
        self.targets.retain(|t| !(t.id == id && t.screen == screen));
        let removed = self.targets.len() != before;
        if removed && self.focused_id.as_deref() == Some(id) && screen == self.active {
            self.focused_id = None;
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

        let current = match self.focused_index() {
            Some(index) => index,
            None => {
                let first = self.top_left_index();
                match first {
                    Some(index) => {
                        self.focused_id = Some(self.targets[index].id.clone());
                        return true;
                    }
                    None => return false,
                }
            }
        };

        let origin = self.targets[current].rect.center();
        let mut best: Option<(usize, f32)> = None;
        for (index, target) in self.targets.iter().enumerate() {
            if index == current || target.screen != self.active {
                continue;
            }
            if let Some(score) = directional_score(origin, target.rect.center(), dir) {
                match best {
                    Some((_, best_score)) if best_score <= score => {}
                    _ => best = Some((index, score)),
                }
            }
        }

        match best {
            Some((index, _)) => {
                self.focused_id = Some(self.targets[index].id.clone());
                true
            }
            None => false,
        }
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

    pub fn clear_focus(&mut self) {
        self.focused_id = None;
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
}

impl Inner {
    fn ring_active(&self) -> bool {
        matches!(self.ring_until_ms, Some(until) if self.now_ms < until)
    }

    fn show_ring(&mut self) {
        self.ring_until_ms = Some(self.now_ms + RING_IDLE_MS);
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
                state.model.navigate(dir);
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
            self.inner.borrow_mut().press_at = None;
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

    /// Dispatches pending synthetic pointer press/release events. Call from the
    /// frame loop, never from inside a Slint callback.
    pub fn flush_pointer(&self, window: &slint::Window) {
        let (press, release) = {
            let mut state = self.inner.borrow_mut();
            (state.pending_press.take(), state.pending_release.take())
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
    }

    /// Clears the current focus and hides the ring (e.g. when the user switches to touch).
    pub fn clear_focus(&self) {
        let mut state = self.inner.borrow_mut();
        state.model.clear_focus();
        state.ring_until_ms = None;
        state.press_at = None;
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
}
