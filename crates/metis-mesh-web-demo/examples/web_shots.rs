//! Renders website images from the real UI: device screenshots of the demo session
//! (`web/img/screens/*.png`) and Settings-style theme cards for every theme pack
//! (`web/thumbs/themes/*.png`). Both are drawn with the software renderer the device uses,
//! at 2× for sharp display.
//!
//! ```text
//! cargo run -p metis-mesh-web-demo --example web_shots
//! ```

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use metis_mesh_core::{theme, theme_pack};
use metis_mesh_ui::theme_preview::theme_preview;
use metis_mesh_ui::MetisMeshWindow;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Model, PhysicalSize, Rgb8Pixel, SharedString};

const W: u32 = 320;
const H: u32 = 240;
const SCALE: u32 = 2;

struct ShotPlatform {
    window: Rc<MinimalSoftwareWindow>,
    start: Instant,
}

impl Platform for ShotPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }
    fn duration_since_start(&self) -> Duration {
        // Animations and boot timers finish quickly between frames.
        self.start.elapsed() * 40
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn write_png(path: &Path, w: u32, h: u32, rgba: &[u8]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let file = std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::High);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(rgba).map_err(|e| e.to_string())
}

/// Nearest-neighbour upscale keeps the pixel-exact device look.
fn upscale(src: &[[u8; 4]], w: u32, h: u32, s: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity((w * h * s * s * 4) as usize);
    for y in 0..h * s {
        for x in 0..w * s {
            out.extend_from_slice(&src[((y / s) * w + x / s) as usize]);
        }
    }
    out
}

fn pump(window: &MinimalSoftwareWindow, ms: u64) -> Vec<Rgb8Pixel> {
    let mut buf = vec![Rgb8Pixel::default(); (W * H) as usize];
    let until = Instant::now() + Duration::from_millis(ms);
    loop {
        slint::platform::update_timers_and_animations();
        window.draw_if_needed(|r| {
            r.render(&mut buf, W as usize);
        });
        if Instant::now() >= until {
            break;
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    window.request_redraw();
    window.draw_if_needed(|r| {
        r.render(&mut buf, W as usize);
    });
    buf
}

fn shot(window: &MinimalSoftwareWindow, name: &str, ms: u64) -> Result<(), String> {
    let buf = pump(window, ms);
    let px: Vec<[u8; 4]> = buf.iter().map(|p| [p.r, p.g, p.b, 255]).collect();
    let path = repo_root().join("web/img/screens").join(format!("{name}.png"));
    write_png(&path, W * SCALE, H * SCALE, &upscale(&px, W, H, SCALE))?;
    println!("wrote {}", path.display());
    Ok(())
}

fn scroll(ui: &MetisMeshWindow, dy: f32) {
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(160.0, 150.0),
        delta_x: 0.0,
        delta_y: dy,
    });
}

fn reset(ui: &MetisMeshWindow) {
    ui.set_shade_open(false);
    ui.set_drawer_open(false);
    ui.set_locked(false);
    ui.set_open_conversation_id(-1);
    ui.invoke_market_close_app();
}

fn screens(window: &MinimalSoftwareWindow) -> Result<(), String> {
    let session = metis_mesh_web_demo::build_demo().map_err(|e| format!("demo: {e:?}"))?;
    let ui = &session.ui;
    ui.show().map_err(|e| format!("show: {e:?}"))?;
    // Let the boot sequence and theme loading finish.
    pump(window, 400);
    ui.set_booting(false);

    ui.set_locked(true);
    shot(window, "lock", 150)?;

    reset(ui);
    ui.set_active_app(SharedString::from("home"));
    shot(window, "home", 150)?;

    ui.set_drawer_open(true);
    shot(window, "drawer", 150)?;

    reset(ui);
    ui.set_shade_open(true);
    shot(window, "shade", 150)?;

    reset(ui);
    ui.set_active_app(SharedString::from("chat"));
    shot(window, "chat-list", 150)?;
    let first = ui.get_channels().row_data(0).map(|c| c.id);
    if let Some(id) = first {
        ui.invoke_open_conversation(id);
        shot(window, "chat-thread", 200)?;
    }

    reset(ui);
    ui.set_active_app(SharedString::from("contacts"));
    shot(window, "contacts", 150)?;

    reset(ui);
    ui.set_active_app(SharedString::from("settings"));
    ui.set_settings_active_page(SharedString::from("display"));
    pump(window, 200);
    scroll(ui, -70.0);
    shot(window, "settings-themes", 250)?;

    reset(ui);
    ui.set_settings_active_page(SharedString::from(""));
    ui.set_active_app(SharedString::from("market"));
    shot(window, "market", 150)?;

    // RF Doctor runs its real RF.MAP against the simulated radio.
    ui.invoke_market_launch_app(SharedString::from("rf_doctor"));
    shot(window, "rf-doctor-live", 1200)?;
    scroll(ui, -110.0);
    shot(window, "rf-doctor-graph", 200)?;
    ui.invoke_market_app_action(2);
    shot(window, "rf-doctor-noise", 200)?;
    ui.invoke_market_app_action(4);
    shot(window, "rf-doctor-verdict", 200)?;
    reset(ui);
    Ok(())
}

fn theme_thumbs() -> Result<(), String> {
    let root = repo_root();
    let dirs = [
        root.join("crates/metis-mesh-firmware/assets/packs/THEMES"),
        root.join("market/packs/THEMES"),
    ];
    let out = root.join("web/thumbs/themes");
    for dir in dirs {
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("the")))
            .collect();
        files.sort();
        for file in files {
            let raw = std::fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
            let pack = theme_pack::decode(&raw).map_err(|e| format!("{}: {e:?}", file.display()))?;
            let img = theme_preview(&theme::resolve_pack(Some(&pack)), None);
            let buf = img.to_rgba8().ok_or_else(|| format!("{}: preview has no pixels", file.display()))?;
            let (w, h) = (buf.width(), buf.height());
            let px: Vec<[u8; 4]> = buf.as_slice().iter().map(|p| [p.r, p.g, p.b, p.a]).collect();
            let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("theme").to_ascii_lowercase();
            let path = out.join(format!("{stem}.png"));
            write_png(&path, w * SCALE, h * SCALE, &upscale(&px, w, h, SCALE))?;
            println!("wrote {} ({})", path.display(), pack.name);
        }
    }
    Ok(())
}

fn main() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    window.set_size(PhysicalSize::new(W, H));
    if let Err(e) = slint::platform::set_platform(Box::new(ShotPlatform { window: window.clone(), start: Instant::now() })) {
        eprintln!("platform: {e:?}");
        std::process::exit(1);
    }
    let result = theme_thumbs().and_then(|()| screens(&window));
    if let Err(e) = result {
        eprintln!("web_shots: {e}");
        std::process::exit(1);
    }
}
