//! End-to-end checks for trackball focus wiring using Slint's headless testing backend.
//! Key events go through the real root key scope, so this covers `forward-focus`,
//! the arrow/Enter routing, `FocusTarget` registration, and the pointer tap path.

use i_slint_backend_testing::init_integration_test_with_system_time;
use metis_mesh_ui::focus::FocusController;
use metis_mesh_ui::unlock::{UnlockController, UNLOCK_HOLD_MS};
use metis_mesh_ui::{FocusRegistry, MetisMeshWindow};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, SharedString};

// Mirrors one device frame: timers, pointer flush, focus tick, then a render. Slint
// instantiates conditional subtrees (`if` blocks such as the drawer) during rendering.
fn pump(ui: &MetisMeshWindow, controller: &FocusController, now: &mut u64) {
    for _ in 0..3 {
        *now += 16;
        controller.flush_pointer(ui.window());
        controller.tick(ui, *now);
        slint::platform::update_timers_and_animations();
        // Walking the element tree instantiates conditional subtrees, like a render would.
        let _ = i_slint_backend_testing::ElementQuery::from_root(ui).find_all().len();
    }
}

fn key_down(ui: &MetisMeshWindow, key: Key) {
    let text: SharedString = key.into();
    ui.window().dispatch_event(WindowEvent::KeyPressed { text });
}

fn key_up(ui: &MetisMeshWindow, key: Key) {
    let text: SharedString = key.into();
    ui.window().dispatch_event(WindowEvent::KeyReleased { text });
}

fn press(ui: &MetisMeshWindow, key: Key) {
    let text: SharedString = key.into();
    ui.window().dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window().dispatch_event(WindowEvent::KeyReleased { text });
}

fn unlocked_home() -> (MetisMeshWindow, FocusController, u64) {
    let ui = MetisMeshWindow::new().expect("window");
    ui.set_booting(false);
    ui.set_locked(false);
    ui.show().expect("show");
    let controller = FocusController::attach(&ui);
    let mut now = 0u64;
    pump(&ui, &controller, &mut now);
    (ui, controller, now)
}

// Slint allows one platform per process, so every scenario runs from this one test.
#[test]
fn trackball_focus_end_to_end() {
    init_integration_test_with_system_time();
    home_registers_targets_and_arrows_move_focus();
    locking_clears_focus_and_ring();
    ring_hides_after_idle_timeout();
    enter_taps_focused_top_bar_and_opens_shade();
    drawer_targets_then_home_reregisters();
    hold_enter_unlocks_only_after_full_hold();
}

fn home_registers_targets_and_arrows_move_focus() {
    let (ui, controller, mut now) = unlocked_home();
    assert_eq!(ui.get_active_screen().as_str(), "home");
    assert!(
        controller.target_count() >= 5,
        "expected home targets to register, got {}",
        controller.target_count()
    );

    // First step picks the top-left target (the top bar sits at y = 0).
    press(&ui, Key::RightArrow);
    pump(&ui, &controller, &mut now);
    let first = controller.focused_id().expect("focus after first step");
    assert!(ui.global::<FocusRegistry>().get_ring_visible(), "ring shows after a step");
    assert_eq!(ui.global::<FocusRegistry>().get_focused_id().as_str(), first);

    press(&ui, Key::DownArrow);
    pump(&ui, &controller, &mut now);
    let second = controller.focused_id().expect("focus after down");
    assert_ne!(first, second, "down should move to a different target");
}

fn locking_clears_focus_and_ring() {
    let (ui, controller, mut now) = unlocked_home();
    press(&ui, Key::RightArrow);
    pump(&ui, &controller, &mut now);
    assert!(controller.focused_id().is_some());

    ui.set_locked(true);
    pump(&ui, &controller, &mut now);
    assert_eq!(ui.get_active_screen().as_str(), "lock");
    assert_eq!(controller.focused_id(), None);
    assert!(!ui.global::<FocusRegistry>().get_ring_visible());
}

fn ring_hides_after_idle_timeout() {
    let (ui, controller, mut now) = unlocked_home();
    press(&ui, Key::RightArrow);
    pump(&ui, &controller, &mut now);
    assert!(ui.global::<FocusRegistry>().get_ring_visible());

    now += metis_mesh_ui::focus::RING_IDLE_MS + 100;
    controller.tick(&ui, now);
    slint::platform::update_timers_and_animations();
    assert!(!ui.global::<FocusRegistry>().get_ring_visible());
    // Idle timeout unselects the control so a stray click does not fire it.
    assert_eq!(controller.focused_id(), None);
}

fn enter_taps_focused_top_bar_and_opens_shade() {
    let (ui, controller, mut now) = unlocked_home();
    press(&ui, Key::RightArrow); // focus the top-left target (top bar)
    pump(&ui, &controller, &mut now);
    assert_eq!(controller.focused_id().as_deref(), Some("topbar"));

    press(&ui, Key::Return);
    pump(&ui, &controller, &mut now);
    assert!(ui.get_shade_open(), "tap on focused top bar should open quick settings");
    assert_eq!(ui.get_active_screen().as_str(), "shade");
    assert_eq!(controller.focused_id(), None);
}

fn drawer_targets_then_home_reregisters() {
    let (ui, controller, mut now) = unlocked_home();
    let home_count = controller.target_count();
    assert!(home_count >= 5);

    // Opening the drawer swaps the target set: home targets drop, drawer targets appear.
    ui.set_drawer_open(true);
    pump(&ui, &controller, &mut now);
    assert_eq!(ui.get_active_screen().as_str(), "drawer");
    assert!(controller.target_count() >= 1, "drawer should register app tiles");
    press(&ui, Key::RightArrow);
    pump(&ui, &controller, &mut now);
    let drawer_focus = controller.focused_id().expect("drawer focus");
    assert!(drawer_focus.starts_with("drawer-"), "got {drawer_focus}");

    // Escape closes the drawer; focus resets and home targets register again.
    press(&ui, Key::Escape);
    pump(&ui, &controller, &mut now);
    assert!(!ui.get_drawer_open());
    assert_eq!(ui.get_active_screen().as_str(), "home");
    assert_eq!(controller.focused_id(), None);
    assert_eq!(controller.target_count(), home_count, "home targets must re-register");
    press(&ui, Key::RightArrow);
    pump(&ui, &controller, &mut now);
    let home_focus = controller.focused_id().expect("home focus after return");
    assert!(!home_focus.starts_with("drawer-"));
}

fn hold_enter_unlocks_only_after_full_hold() {
    let ui = MetisMeshWindow::new().expect("window");
    ui.set_booting(false);
    ui.show().expect("show");
    assert!(ui.get_locked(), "device starts locked");
    let focus = FocusController::attach(&ui);
    let unlock = UnlockController::attach(&ui);
    let mut now = 0u64;
    pump(&ui, &focus, &mut now);

    // Short press (1 s) must not unlock, and the countdown resets on release.
    key_down(&ui, Key::Return);
    for _ in 0..10 {
        now += 100;
        unlock.tick(&ui, now);
    }
    assert!(ui.get_unlock_holding());
    key_up(&ui, Key::Return);
    now += 16;
    unlock.tick(&ui, now);
    assert!(ui.get_locked(), "short press must not unlock");
    assert!(!ui.get_unlock_holding());

    // Full hold unlocks once the hold time has elapsed.
    key_down(&ui, Key::Return);
    let mut elapsed = 0u64;
    while elapsed <= UNLOCK_HOLD_MS + 100 {
        now += 100;
        elapsed += 100;
        unlock.tick(&ui, now);
    }
    assert!(!ui.get_locked(), "full hold should unlock");
    assert_eq!(ui.get_active_screen().as_str(), "home");
    key_up(&ui, Key::Return);
}
