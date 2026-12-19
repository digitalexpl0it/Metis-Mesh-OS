//! RF Doctor end-to-end on the demo host: the packaged `RF.MAP` runs in the VM,
//! every tab renders through the Market host widgets with the software renderer,
//! and a one-tap fix updates the Settings UI.
//!
//! Set `RF_DOCTOR_SNAPSHOT_DIR=/some/dir` to also write PPM snapshots of each tab.

use std::rc::Rc;

use metis_mesh_ui::rf_doctor_demo::{RfDoctorDemo, APP_ID};
use metis_mesh_ui::MetisMeshWindow;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, WindowAdapter};
use slint::{ComponentHandle, Model, PhysicalSize, Rgb8Pixel, SharedString};

const RF_MAP: &[u8] = include_bytes!("../../../market/apps/RF.MAP");

struct TestPlatform {
    window: Rc<MinimalSoftwareWindow>,
    start: std::time::Instant,
}

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }
    fn duration_since_start(&self) -> core::time::Duration {
        self.start.elapsed() * 50
    }
}

fn frame(window: &MinimalSoftwareWindow) -> Vec<Rgb8Pixel> {
    let mut buf = vec![Rgb8Pixel::default(); 320 * 240];
    for _ in 0..3 {
        slint::platform::update_timers_and_animations();
        window.draw_if_needed(|r| {
            r.render(&mut buf, 320);
        });
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    window.request_redraw();
    window.draw_if_needed(|r| {
        r.render(&mut buf, 320);
    });
    buf
}

fn snapshot(name: &str, buf: &[Rgb8Pixel]) {
    let Some(dir) = std::env::var_os("RF_DOCTOR_SNAPSHOT_DIR") else { return };
    let mut out = String::from("P6\n320 240\n255\n").into_bytes();
    for p in buf {
        out.extend_from_slice(&[p.r, p.g, p.b]);
    }
    std::fs::write(std::path::Path::new(&dir).join(format!("{name}.ppm")), out).expect("write snapshot");
}

fn kinds(ui: &MetisMeshWindow) -> Vec<String> {
    ui.get_market_host_widgets().iter().map(|w| w.kind.to_string()).collect()
}

#[test]
fn rf_doctor_tabs_render_and_fix_applies() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    window.set_size(PhysicalSize::new(320, 240));
    slint::platform::set_platform(Box::new(TestPlatform { window: window.clone(), start: std::time::Instant::now() }))
        .expect("platform");

    let ui = MetisMeshWindow::new().expect("window");
    ui.set_booting(false);
    ui.set_locked(false);
    ui.set_wifi_on(true);
    ui.show().expect("show");
    ui.set_active_app(SharedString::from("market"));

    let mut app = RfDoctorDemo::new(RF_MAP).expect("RF.MAP decodes");
    app.open(&ui, 3).expect("live tab");
    assert_eq!(ui.get_market_active_app_id().as_str(), APP_ID);
    assert!(kinds(&ui).iter().any(|k| k == "graph"), "live tab draws the floor graph: {:?}", kinds(&ui));
    snapshot("1-live", &frame(&window));

    for (tab, name) in [(2, "2-noise"), (3, "3-reach"), (4, "4-verdict")] {
        app.tick(&ui, tab, 4).expect(name);
        assert!(ui.get_market_host_widgets().row_count() > 0, "{name} renders");
        snapshot(name, &frame(&window));
    }
    // Long card text scrolls (marquee) instead of eliding.
    for _ in 0..40 {
        std::thread::sleep(std::time::Duration::from_millis(3));
        slint::platform::update_timers_and_animations();
    }
    snapshot("4b-verdict-marquee", &frame(&window));

    // Verdict offers Wi-Fi off; one tap applies it to Settings and drops the finding.
    let fix_wifi = 20 + i32::from(metis_mesh_core::rf_diag::fix::WIFI_OFF);
    assert!(app.host().snapshot().offers_fix(fix_wifi - 20));
    app.tick(&ui, fix_wifi, 5).expect("apply");
    assert!(!ui.get_wifi_on(), "fix mirrored into Settings");
    assert!(ui.get_toast_visible());
    assert!(!app.host().snapshot().offers_fix(fix_wifi - 20));
    snapshot("5-verdict-fixed", &frame(&window));

    // Self-noise test runs, then the reach ping scans.
    app.tick(&ui, 10, 6).expect("selftest");
    app.tick(&ui, 0, 9).expect("progress");
    snapshot("6-noise-running", &frame(&window));
    app.tick(&ui, 12, 10).expect("ping");
    snapshot("7-reach-scanning", &frame(&window));
}
