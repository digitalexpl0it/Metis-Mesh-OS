//! Lock-screen unlock gestures: only a real swipe-up (touch) or the 3 s
//! trackball hold (covered in focus_navigation.rs) may unlock. A plain tap
//! must never unlock — it existed only as a demo/testing shortcut.

use i_slint_backend_testing::init_integration_test_with_system_time;
use metis_mesh_ui::unlock::UnlockController;
use metis_mesh_ui::MetisMeshWindow;
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, SharedString};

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

fn type_text(ui: &MetisMeshWindow, text: &str) {
    for ch in text.chars() {
        let s = SharedString::from(ch.to_string().as_str());
        ui.window().dispatch_event(WindowEvent::KeyPressed { text: s.clone() });
        ui.window().dispatch_event(WindowEvent::KeyReleased { text: s });
        slint::platform::update_timers_and_animations();
    }
}

fn press_key(ui: &MetisMeshWindow, key: Key) {
    let text: SharedString = key.into();
    ui.window().dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window().dispatch_event(WindowEvent::KeyReleased { text });
    slint::platform::update_timers_and_animations();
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

    // With a PIN configured, gestures stop working and a passcode of letters,
    // numbers and symbols (what the Q10 actually emits) unlocks instead.
    let unlock = UnlockController::attach(&ui);
    let hash = metis_mesh_core::settings::unlock_pin_hash("aB3!x");
    ui.set_pin_lock_enabled(true);
    ui.set_unlock_pin_hash(SharedString::from(hash.as_str()));
    unlock.set_pin_lock(true, &hash);
    ui.set_locked(true);
    let _ = i_slint_backend_testing::ElementQuery::from_root(&ui).find_all().len();

    press_at(&ui, 160.0, 210.0);
    move_to(&ui, 160.0, 150.0);
    release_at(&ui, 160.0, 140.0);
    assert!(ui.get_locked(), "swipe must not bypass a required PIN");

    // Wrong passcode: stays locked and says so.
    type_text(&ui, "zz9?");
    press_key(&ui, Key::Return);
    assert!(ui.get_locked(), "wrong passcode must not unlock");
    assert_eq!(ui.get_pin_message().as_str(), "Wrong PIN");

    // Correct mixed passcode: dots track entry, Enter submits, device unlocks.
    type_text(&ui, "aB3!x");
    assert_eq!(ui.get_pin_dots().as_str(), "●●●●●");
    press_key(&ui, Key::Return);
    assert!(!ui.get_locked(), "letters/symbols passcode should unlock");
}
