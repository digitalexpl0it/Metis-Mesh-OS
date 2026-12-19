//! Display & Theme picker end-to-end: real built-in `.THE` packs and Market wallpapers go
//! through `ThemeController`, the Display page is rendered with the software renderer (the
//! renderer the device uses), and customize / select / reset are checked for live apply.
//!
//! Set `THEME_SNAPSHOT_DIR=/some/dir` to also write PPM snapshots of the page, and
//! `THEME_TAP_CUSTOMIZE=x,y` (currently `150,151`) to tap the Customize row before the
//! panel snapshots.

use std::rc::Rc;

use metis_mesh_core::theme_pack;
use metis_mesh_core::wallpaper::{self, WALLPAPER_H, WALLPAPER_W};
use metis_mesh_ui::theme_catalog::{self, ThemeController, ThemeEntryInfo, WallpaperInfo};
use metis_mesh_ui::{MetisMeshWindow, Theme, ThemeSettings};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Model, PhysicalSize, Rgb8Pixel, SharedString};

const BUILTIN: &[(&str, &[u8])] = &[
    ("CYAN.THE", include_bytes!("../../metis-mesh-firmware/assets/packs/THEMES/CYAN.THE")),
    ("AMBER.THE", include_bytes!("../../metis-mesh-firmware/assets/packs/THEMES/AMBER.THE")),
    ("DAYLIGHT.THE", include_bytes!("../../metis-mesh-firmware/assets/packs/THEMES/DAYLIGHT.THE")),
    ("HICON.THE", include_bytes!("../../metis-mesh-firmware/assets/packs/THEMES/HICON.THE")),
    ("SOLAR.THE", include_bytes!("../../metis-mesh-firmware/assets/packs/THEMES/SOLAR.THE")),
    ("NORDIC.THE", include_bytes!("../../metis-mesh-firmware/assets/packs/THEMES/NORDIC.THE")),
    ("EMERALD.THE", include_bytes!("../../metis-mesh-firmware/assets/packs/THEMES/EMERALD.THE")),
];

struct TestPlatform {
    window: Rc<MinimalSoftwareWindow>,
    start: std::time::Instant,
}

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }
    fn duration_since_start(&self) -> core::time::Duration {
        // Run animations to completion quickly between frames.
        self.start.elapsed() * 50
    }
}

fn frame(ui: &MetisMeshWindow, ctl: &mut ThemeController, window: &MinimalSoftwareWindow) -> Vec<Rgb8Pixel> {
    let mut buf = vec![Rgb8Pixel::default(); 320 * 240];
    for _ in 0..4 {
        ctl.sync(ui);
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
    let Some(dir) = std::env::var_os("THEME_SNAPSHOT_DIR") else { return };
    let mut out = format!("P6\n320 240\n255\n").into_bytes();
    for p in buf {
        out.extend_from_slice(&[p.r, p.g, p.b]);
    }
    std::fs::write(std::path::Path::new(&dir).join(format!("{name}.ppm")), out).expect("write snapshot");
}

fn scroll(ui: &MetisMeshWindow, dy: f32) {
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(160.0, 140.0),
        delta_x: 0.0,
        delta_y: dy,
    });
}

fn tap(ui: &MetisMeshWindow, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    ui.window().dispatch_event(WindowEvent::PointerMoved { position });
    ui.window().dispatch_event(WindowEvent::PointerPressed { position, button: PointerEventButton::Left });
    // Flickable holds a press back briefly to tell taps from drags.
    for _ in 0..3 {
        std::thread::sleep(std::time::Duration::from_millis(10));
        slint::platform::update_timers_and_animations();
    }
    ui.window().dispatch_event(WindowEvent::PointerReleased { position, button: PointerEventButton::Left });
    slint::platform::update_timers_and_animations();
}

fn load_wallpapers() -> (Vec<WallpaperInfo>, Vec<(String, Vec<u16>)>) {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../market/packs/WPAPER");
    let mut infos = Vec::new();
    let mut pixels = Vec::new();
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().to_ascii_uppercase()).collect())
        .unwrap_or_default();
    names.sort();
    for file in names.into_iter().filter(|n| n.ends_with(".PNG")) {
        // Every Market wallpaper must pass the device's size + 320x240 + PNG decoder gates.
        let raw = std::fs::read(dir.join(&file)).unwrap_or_else(|e| panic!("{file}: {e}"));
        let img = wallpaper::decode_wallpaper_rgb565(&raw).unwrap_or_else(|e| panic!("{file}: {e}"));
        assert_ne!(wallpaper::pretty_label(&file), file.trim_end_matches(".PNG"), "{file} needs a pretty label");
        infos.push(WallpaperInfo { label: wallpaper::pretty_label(&file), file: file.clone() });
        pixels.push((file, img.rgb565));
    }
    (infos, pixels)
}

#[test]
fn display_page_theme_and_wallpaper_strips() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    window.set_size(PhysicalSize::new(320, 240));
    slint::platform::set_platform(Box::new(TestPlatform { window: window.clone(), start: std::time::Instant::now() }))
        .expect("platform");

    let ui = MetisMeshWindow::new().expect("window");
    ui.set_booting(false);
    ui.set_locked(false);
    theme_catalog::wire_customize(&ui);
    ui.show().expect("show");

    let mut ctl = ThemeController::new();
    let themes: Vec<ThemeEntryInfo> = BUILTIN
        .iter()
        .map(|(file, raw)| ThemeEntryInfo {
            pack: theme_pack::decode(raw).unwrap_or_else(|e| panic!("{file}: {e:?}")),
            source: "Built-in",
        })
        .collect();
    let theme_count = themes.len();
    ctl.set_themes(themes);
    let (walls, pixels) = load_wallpapers();
    let wall_count = walls.len();
    ctl.set_wallpapers(walls);
    while let Some(file) = ctl.next_missing_thumb() {
        let thumb = pixels
            .iter()
            .find(|(f, _)| *f == file)
            .and_then(|(_, px)| theme_catalog::thumb_from_rgb565(px, WALLPAPER_W, WALLPAPER_H));
        ctl.set_thumb(&file, thumb);
    }

    ui.set_active_app(SharedString::from("settings"));
    ui.set_settings_active_page(SharedString::from("display"));
    let ts = ui.global::<ThemeSettings>();
    let theme = ui.global::<Theme>();

    let buf = frame(&ui, &mut ctl, &window);
    snapshot("1-themes", &buf);

    // Models: every theme + the default selected; Theme, Black and every image wallpaper.
    assert_eq!(ts.get_cards().row_count(), theme_count);
    let selected: Vec<String> = ts
        .get_cards()
        .iter()
        .filter(|c| c.selected)
        .map(|c| c.key.to_string())
        .collect();
    assert_eq!(selected, vec![String::from("Cyan Steel")]);
    assert_eq!(ts.get_wallpapers().row_count(), wall_count + 2);
    assert_eq!(ts.get_accent_swatches().row_count(), 7);
    assert_eq!(theme.get_accent().as_argb_encoded(), 0xFF38_BDF8);

    // Selecting a theme applies live and clears overrides.
    ts.invoke_customize(SharedString::from("accent"), 3);
    frame(&ui, &mut ctl, &window);
    assert_eq!(theme.get_accent().as_argb_encoded(), 0xFFA8_55F7, "violet accent override");
    assert!(ts.get_edited());
    assert!(ts.get_cards().iter().any(|c| c.selected && c.label.ends_with('*')));
    ts.invoke_select_theme(SharedString::from("Daylight Crisp"));
    frame(&ui, &mut ctl, &window);
    assert!(theme.get_light_mode(), "daylight is a light theme");
    assert!(!ts.get_edited(), "selecting a theme clears overrides");
    assert_eq!(ts.get_theme_index(), 2, "strip re-centers on the selection");

    // Wallpaper pick + high contrast accessibility override.
    if let Some(file) = pixels.first().map(|(f, _)| f.clone()) {
        ts.invoke_select_wallpaper(SharedString::from(file.as_str()));
        frame(&ui, &mut ctl, &window);
        assert_eq!(theme.get_bg_mode().as_str(), "Image");
        assert_eq!(theme.get_bg_image_name().as_str(), file);
        assert_eq!(ts.get_wallpaper_label().as_str(), wallpaper::pretty_label(&file));
    }
    ts.invoke_select_theme(SharedString::from("Amber Night"));
    let buf = frame(&ui, &mut ctl, &window);
    snapshot("2-amber-wallpaper", &buf);
    ts.set_high_contrast(true);
    frame(&ui, &mut ctl, &window);
    assert!(theme.get_high_contrast());
    assert_eq!(theme.get_text_primary().as_argb_encoded(), 0xFFFF_FFFF);
    ts.set_high_contrast(false);
    ts.invoke_select_wallpaper(SharedString::from("@theme"));
    ts.invoke_select_theme(SharedString::from("Cyan Steel"));

    // Scroll down to the wallpaper strip and open Customize.
    scroll(&ui, -110.0);
    let buf = frame(&ui, &mut ctl, &window);
    snapshot("3-wallpapers", &buf);
    scroll(&ui, -150.0);
    let buf = frame(&ui, &mut ctl, &window);
    snapshot("4-customize-closed", &buf);
    if let Some((x, y)) = std::env::var("THEME_TAP_CUSTOMIZE")
        .ok()
        .and_then(|v| v.split_once(',').map(|(x, y)| (x.parse().unwrap_or(0.0), y.parse().unwrap_or(0.0))))
    {
        tap(&ui, x, y);
    }
    let buf = frame(&ui, &mut ctl, &window);
    snapshot("5-customize", &buf);
    scroll(&ui, -150.0);
    let buf = frame(&ui, &mut ctl, &window);
    snapshot("6-customize-more", &buf);

    // Customize -> Reset restores the theme exactly.
    ts.invoke_customize(SharedString::from("bg-solid"), 1);
    ts.invoke_customize(SharedString::from("tint"), 4);
    frame(&ui, &mut ctl, &window);
    assert_eq!(theme.get_bg_mode().as_str(), "Color");
    ts.invoke_customize(SharedString::from("reset"), 0);
    frame(&ui, &mut ctl, &window);
    assert_eq!(theme.get_bg_mode().as_str(), "Gradient");
    assert!(!ts.get_edited());

    // Market hub tiles (icon chips) render under the same theme.
    ui.set_market_category(SharedString::new());
    ui.set_active_app(SharedString::from("market"));
    let buf = frame(&ui, &mut ctl, &window);
    snapshot("7-market-hub", &buf);
}
