//! Market cards for apps this firmware can't run: the reason replaces the
//! description and the action button turns into a muted "Locked".
//!
//! Set `MARKET_SNAPSHOT_DIR=/some/dir` to also write a PPM snapshot.

use std::rc::Rc;

use metis_mesh_core::mapp::os_api_block_reason;
use metis_mesh_ui::{MarketAppItem, MetisMeshWindow};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, WindowAdapter};
use slint::{ComponentHandle, Model, ModelRc, PhysicalSize, Rgb8Pixel, SharedString, VecModel};

struct TestPlatform {
    window: Rc<MinimalSoftwareWindow>,
}

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }
}

fn item(id: &str, name: &str, needs: &str) -> MarketAppItem {
    MarketAppItem {
        id: id.into(),
        name: name.into(),
        version: "1.0.0".into(),
        author: "Metis".into(),
        description: "Radio diagnostics".into(),
        icon: id.into(),
        storage: "GitHub".into(),
        size_label: "6 KB".into(),
        installed: false,
        can_move: false,
        needs: needs.into(),
    }
}

#[test]
fn locked_market_card_shows_firmware_requirement() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    window.set_size(PhysicalSize::new(320, 240));
    slint::platform::set_platform(Box::new(TestPlatform { window: window.clone() })).expect("platform");

    let ui = MetisMeshWindow::new().expect("window");
    ui.set_booting(false);
    ui.set_locked(false);
    ui.show().expect("show");

    let needs = os_api_block_reason(u16::MAX - 1, "0.2.0").expect("too new");
    assert_eq!(needs, "Needs firmware v0.2.0+");
    ui.set_active_app(SharedString::from("market"));
    ui.set_market_category(SharedString::from("Applications"));
    ui.set_market_online_apps(ModelRc::new(VecModel::from(vec![
        item("rf_doctor", "RF Doctor", &needs),
        item("spectrum", "Spectrum", ""),
    ])));
    assert_eq!(ui.get_market_online_apps().row_count(), 2);

    let mut buf = vec![Rgb8Pixel::default(); 320 * 240];
    for _ in 0..3 {
        slint::platform::update_timers_and_animations();
        window.request_redraw();
        window.draw_if_needed(|r| {
            r.render(&mut buf, 320);
        });
    }
    if let Some(dir) = std::env::var_os("MARKET_SNAPSHOT_DIR") {
        let mut out = String::from("P6\n320 240\n255\n").into_bytes();
        for p in &buf {
            out.extend_from_slice(&[p.r, p.g, p.b]);
        }
        std::fs::write(std::path::Path::new(&dir).join("market-locked.ppm"), out).expect("write snapshot");
    }
}
