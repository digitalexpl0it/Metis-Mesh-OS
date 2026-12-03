//! Lock-screen unlock gestures: only a real swipe-up (touch) or the 3 s
//! trackball hold (covered in focus_navigation.rs) may unlock. A plain tap
//! must never unlock — it existed only as a demo/testing shortcut.

use i_slint_backend_testing::init_integration_test_with_system_time;
use metis_mesh_ui::MetisMeshWindow;
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition};

fn pointer(ui: &MetisMeshWindow, event: WindowEvent) {
    ui.window().dispatch_event(event);
    slint::platform::update_timers_and_animations();
    // Walking the element tree instantiates conditional subtrees, like a render would.
    let _ = i_slint_backend_testing::ElementQuery::from_root(ui).find_all().len();
}

fn press_at(ui: &MetisMeshWindow, x: f32, y: f32) {
    pointer(
        ui,
        WindowEvent::PointerPressed {
            position: LogicalPosition::new(x, y),
            button: PointerEventButton::Left,
        },
    );
}

fn move_to(ui: &MetisMeshWindow, x: f32, y: f32) {
    pointer(ui, WindowEvent::PointerMoved { position: LogicalPosition::new(x, y) });
}

fn release_at(ui: &MetisMeshWindow, x: f32, y: f32) {
    pointer(
        ui,
        WindowEvent::PointerReleased {
            position: LogicalPosition::new(x, y),
            button: PointerEventButton::Left,
        },
    );
}

fn locked_window() -> MetisMeshWindow {
    let ui = MetisMeshWindow::new().expect("window");
    ui.set_booting(false);
    ui.show().expect("show");
    assert!(ui.get_locked(), "device starts locked");
    let _ = i_slint_backend_testing::ElementQuery::from_root(&ui).find_all().len();
    ui
}

#[test]
fn tap_never_unlocks_but_swipe_up_does() {
    init_integration_test_with_system_time();
    let ui = locked_window();

    // Plain tap in the middle of the lock screen: must stay locked.
    press_at(&ui, 160.0, 150.0);
    release_at(&ui, 160.0, 150.0);
    assert!(ui.get_locked(), "a plain tap must not unlock the device");

    // Small jitter (a sloppy tap, ~10 px): must stay locked.
    press_at(&ui, 160.0, 200.0);
    move_to(&ui, 160.0, 192.0);
    release_at(&ui, 160.0, 190.0);
    assert!(ui.get_locked(), "sub-threshold drag must not unlock");

    // Real swipe up (>24 px): unlocks.
    press_at(&ui, 160.0, 210.0);
    move_to(&ui, 160.0, 150.0);
    release_at(&ui, 160.0, 140.0);
    assert!(!ui.get_locked(), "swipe up should unlock");
}
