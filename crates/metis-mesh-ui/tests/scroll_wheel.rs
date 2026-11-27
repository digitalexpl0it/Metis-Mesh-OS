//! Checks that Slint's `Flickable` reacts to `PointerScrolled` with the sign convention
//! the trackball roll-to-scroll path relies on: a negative `delta_y` reveals content
//! below (roll Down), a positive one reveals content above (roll Up), and the content
//! stays clamped to its bounds.

use i_slint_backend_testing::init_integration_test_with_system_time;
use slint::platform::WindowEvent;
use slint::{ComponentHandle, LogicalPosition};

slint::slint! {
    #[edition = "1.19"]
    export component ScrollHarness inherits Window {
        width: 320px;
        height: 240px;
        out property <length> offset: flick.content-y;
        flick := Flickable {
            width: 320px;
            height: 240px;
            content-width: 320px;
            content-height: 600px;
            Rectangle {
                width: 320px;
                height: 600px;
            }
        }
    }
}

fn wheel(ui: &ScrollHarness, delta_y: f32) {
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(160.0, 120.0),
        delta_x: 0.0,
        delta_y,
    });
}

#[test]
fn pointer_scroll_sign_and_clamp_match_trackball_path() {
    init_integration_test_with_system_time();
    let ui = ScrollHarness::new().expect("harness");
    ui.show().expect("show");

    // Roll Down: negative delta moves the content up, revealing what is below.
    wheel(&ui, -48.0);
    let after_down = ui.get_offset();
    assert!((after_down + 48.0).abs() < 0.5, "expected about -48 px, got {after_down}");

    // Roll Up: positive delta brings the content back down.
    wheel(&ui, 48.0);
    let after_up = ui.get_offset();
    assert!(after_up.abs() < 0.5, "expected back at the top, got {after_up}");

    // Scrolling above the top is clamped: the view cannot leave its bounds.
    wheel(&ui, 200.0);
    let clamped_top = ui.get_offset();
    assert!(clamped_top.abs() < 0.5, "top bound should clamp, got {clamped_top}");

    // Scrolling past the bottom (600 px content in a 240 px view) is clamped too.
    wheel(&ui, -2000.0);
    let clamped_bottom = ui.get_offset();
    assert!(
        (clamped_bottom + 360.0).abs() < 0.5,
        "bottom bound should be -360 px, got {clamped_bottom}"
    );
}
