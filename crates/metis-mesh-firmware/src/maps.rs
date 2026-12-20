//! Maps app (firmware): availability gate, SD tile store, viewport compositor.
//!
//! The gate is deliberately strict (product requirement): the map is usable
//! only while Wi-Fi is *connected* and at least one decoded tile exists on
//! the microSD card. Tiles are downloaded as PNGs by the Wi-Fi task,
//! decoded once here into raw RGB565 (`MAPS/{osm|topo}/{z}/{x}/{y}.565`,
//! 128 KiB each), and blitted into a 320×216 viewport on demand — never
//! per frame, and always through the shared-SPI2 `SdService` so LCD/LoRa
//! bus discipline is preserved.

use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use embassy_time::Instant;

use esp_println::println;
use metis_mesh_core::map_tiles;
use metis_mesh_core::png::decode_png_rgb565;
use metis_mesh_core::records::StoredContact;
use slint::{Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};

use metis_mesh_ui::{ContactItem, MapPin, MetisMeshWindow};

use crate::sd::SdService;
use crate::wireless;

/// Availability codes mirrored in `main.slint` / `map_view.slint`.
pub const AVAIL_READY: i32 = 0;
pub const AVAIL_NO_WIFI: i32 = 1;
pub const AVAIL_NO_SD: i32 = 2;
pub const AVAIL_NO_TILES: i32 = 3;
pub const AVAIL_NO_CENTER: i32 = 4;

const TILE_BYTES: usize = 256 * 256 * 2;

/// In-RAM Wardrive / Market trail overlay (~WadaMesh-sized ring).
pub const MAP_TRAIL_CAP: usize = 160;

#[derive(Clone, Copy)]
pub struct MapTrailPoint {
    pub lat_e6: i32,
    pub lon_e6: i32,
    pub accent: i32,
}

/// Trail points live in PSRAM via the global allocator; only touched on the UI core.
#[allow(static_mut_refs)]
fn trail_buf() -> &'static mut Vec<MapTrailPoint> {
    use core::sync::atomic::{AtomicBool, Ordering};
    static INIT: AtomicBool = AtomicBool::new(false);
    static mut BUF: core::mem::MaybeUninit<Vec<MapTrailPoint>> = core::mem::MaybeUninit::uninit();
    // SAFETY: single-threaded embassy main initializes once then mutates.
    unsafe {
        if !INIT.swap(true, Ordering::Relaxed) {
            BUF.write(Vec::with_capacity(MAP_TRAIL_CAP));
        }
        BUF.assume_init_mut()
    }
}

pub fn map_trail_clear() {
    trail_buf().clear();
}

pub fn map_trail_push(lat_e6: i32, lon_e6: i32, accent: i32) {
    let buf = trail_buf();
    if buf.len() >= MAP_TRAIL_CAP {
        buf.remove(0);
    }
    buf.push(MapTrailPoint {
        lat_e6,
        lon_e6,
        accent,
    });
}

fn map_trail_snapshot() -> Vec<MapTrailPoint> {
    trail_buf().clone()
}

pub struct MapState {
    pub was_open: bool,
    pub availability: i32,
    pub tiles_on_sd: u32,
    /// A tile landed (or a batch finished) since the last availability recount.
    pub tiles_dirty: bool,
    pub force_compose: bool,
    pub downloading: bool,
    pub download_total: u32,
    pub download_saved: u32,
    /// Map center as (lat, lon) degrees.
    pub center: Option<(f64, f64)>,
    /// Last composed (lat_e6, lon_e6, zoom, topo, night); MIN = never.
    composed_key: (i32, i32, i32, bool, bool),
    /// Located contacts backing the Contacts-on-Map overlay (unfiltered).
    pub located: Vec<ContactItem>,
    pub query: String,
    /// Last view (lat/lon ×10⁴, zoom, topo) an automatic tile fetch was
    /// started for, so a failed batch is never auto-retried in a loop —
    /// the on-screen Download button remains the manual retry.
    pub auto_view_key: Option<(i32, i32, i32, bool)>,
    /// Last GPS position with a fix; the center button falls back to it while the
    /// receiver has lost its fix (indoors the GPS keeps time but often no position).
    pub last_self: Option<(f64, f64)>,
}

impl MapState {
    pub fn new() -> Self {
        Self {
            was_open: false,
            availability: AVAIL_NO_WIFI,
            tiles_on_sd: 0,
            tiles_dirty: true,
            force_compose: true,
            downloading: false,
            download_total: 0,
            download_saved: 0,
            center: None,
            composed_key: (i32::MIN, i32::MIN, 0, false, false),
            located: Vec::new(),
            query: String::new(),
            auto_view_key: None,
            last_self: None,
        }
    }
}

/// Strict gate: Wi-Fi connected first, then SD presence, then tiles, then a
/// center to download around. `READY` requires Wi-Fi *and* tiles.
pub fn availability_for(
    wifi_connected: bool,
    sd_mounted: bool,
    tiles_on_sd: u32,
    has_center: bool,
) -> i32 {
    if !wifi_connected {
        AVAIL_NO_WIFI
    } else if !sd_mounted {
        AVAIL_NO_SD
    } else if tiles_on_sd > 0 {
        AVAIL_READY
    } else if has_center {
        AVAIL_NO_TILES
    } else {
        AVAIL_NO_CENTER
    }
}

/// Counts decoded `.565` tiles under `MAPS/{osm,topo}/{z}/{x}/`.
#[inline(never)]
pub fn count_tiles_on_sd(sd: &mut SdService) -> u32 {
    let mut total: u32 = 0;
    for style in ["osm", "topo"] {
        let style_dir = format!("MAPS/{style}");
        let Ok(z_dirs) = sd.list_entries(&style_dir) else {
            continue;
        };
        for z in z_dirs.iter().filter(|e| e.is_dir) {
            let z_dir = format!("{style_dir}/{}", z.name);
            let Ok(x_dirs) = sd.list_entries(&z_dir) else {
                continue;
            };
            for x in x_dirs.iter().filter(|e| e.is_dir) {
                let x_dir = format!("{z_dir}/{}", x.name);
                if let Ok(files) = sd.list_dir(&x_dir) {
                    total += files
                        .iter()
                        .filter(|f| f.name.to_ascii_uppercase().ends_with(".565"))
                        .count() as u32;
                }
            }
        }
    }
    total
}

fn tile_exists(sd: &mut SdService, topo: bool, z: u32, x: i32, y: i32) -> bool {
    let path = map_tiles::sd_tile_rel_path(topo, z, x, y);
    let mut probe = [0u8; 4];
    matches!(sd.read_at(&path, 0, &mut probe), Ok(n) if n > 0)
}

/// Viewport tiles missing from SD, as wireless fetch requests.
#[inline(never)]
pub fn missing_viewport_tiles(
    sd: &mut SdService,
    center: (f64, f64),
    zoom: u32,
    topo: bool,
) -> Vec<crate::wireless::MapTileReq> {
    map_tiles::viewport_tiles(center.0, center.1, zoom, map_tiles::MAP_W, map_tiles::MAP_H)
        .iter()
        .filter(|p| !tile_exists(sd, topo, zoom, p.wrapped_x(zoom), p.ty))
        .map(|p| crate::wireless::MapTileReq {
            topo,
            z: zoom as u8,
            x: p.wrapped_x(zoom) as u32,
            y: p.ty,
        })
        .collect()
}

/// Decodes one downloaded PNG tile and stores it as raw RGB565 on SD.
#[inline(never)]
pub fn store_tile(
    sd: &mut SdService,
    topo: bool,
    z: u8,
    x: u32,
    y: i32,
    png_bytes: &[u8],
) -> Result<String, String> {
    let img = decode_png_rgb565(png_bytes).map_err(|e| format!("PNG decode failed: {e}"))?;
    if img.width != 256 || img.height != 256 {
        return Err(format!("unexpected tile size {}x{}", img.width, img.height));
    }
    let mut bytes = alloc::vec![0u8; TILE_BYTES];
    for (i, px) in img.rgb565.iter().enumerate() {
        bytes[i * 2] = (px & 0xFF) as u8;
        bytes[i * 2 + 1] = (px >> 8) as u8;
    }
    let path = map_tiles::sd_tile_rel_path(topo, u32::from(z), x as i32, y);
    sd.write_file(&path, &bytes)
        .map_err(|e| format!("SD write of {path} failed ({e:?})"))?;
    Ok(path)
}

/// Composes the 320×216 viewport from SD tiles into the UI. Returns how many
/// tiles were drawn. Missing tiles leave the night/day background.
#[inline(never)]
pub fn compose_viewport(
    ui: &MetisMeshWindow,
    sd: &mut SdService,
    center: (f64, f64),
    zoom: u32,
    topo: bool,
    night: bool,
) -> u32 {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(
        map_tiles::MAP_W as u32,
        map_tiles::MAP_H as u32,
    );
    {
        let pixels = buf.make_mut_slice();
        let bg = if night {
            Rgba8Pixel::new(10, 20, 36, 255)
        } else {
            Rgba8Pixel::new(220, 230, 242, 255)
        };
        pixels.fill(bg);
        let placements =
            map_tiles::viewport_tiles(center.0, center.1, zoom, map_tiles::MAP_W, map_tiles::MAP_H);
        let mut drawn = 0u32;
        for p in &placements {
            let path = map_tiles::sd_tile_rel_path(topo, zoom, p.wrapped_x(zoom), p.ty);
            let Ok(Some(bytes)) = sd.read_file(&path) else {
                continue;
            };
            if bytes.len() != TILE_BYTES {
                continue;
            }
            drawn += 1;
            for ty in 0..256i32 {
                let dst_y = p.dst_y + ty;
                if dst_y < 0 || dst_y >= map_tiles::MAP_H {
                    continue;
                }
                for tx in 0..256i32 {
                    let dst_x = p.dst_x + tx;
                    if dst_x < 0 || dst_x >= map_tiles::MAP_W {
                        continue;
                    }
                    let src = ((ty * 256 + tx) * 2) as usize;
                    let v = u16::from_le_bytes([bytes[src], bytes[src + 1]]);
                    let (r5, g6, b5) = ((v >> 11) & 0x1F, (v >> 5) & 0x3F, v & 0x1F);
                    let (mut r, mut g, mut b) = (
                        ((r5 << 3) | (r5 >> 2)) as u8,
                        ((g6 << 2) | (g6 >> 4)) as u8,
                        ((b5 << 3) | (b5 >> 2)) as u8,
                    );
                    if night {
                        // Dim, don't invert: hues survive, so road colors
                        // and the freeway shields baked into the tiles stay
                        // legible (full inversion turned them to mush). The
                        // stronger blue channel keeps the night feel.
                        // (Simulator tiles.rs uses the same constants.)
                        r = (u16::from(r) * 52 / 100) as u8;
                        g = (u16::from(g) * 58 / 100) as u8;
                        b = (u16::from(b) * 72 / 100) as u8;
                    }
                    pixels[(dst_y * map_tiles::MAP_W + dst_x) as usize] =
                        Rgba8Pixel::new(r, g, b, 255);
                }
            }
        }
        if drawn > 0 {
            ui.set_map_tile_image(Image::from_rgba8(buf));
            ui.set_map_has_tile_image(true);
        } else {
            ui.set_map_has_tile_image(false);
        }
        let src = if topo { "OpenTopoMap" } else { "OSM" };
        if drawn > 0 {
            ui.set_map_tile_status(SharedString::from(
                format!("{src} Z{zoom} • {drawn} tile(s) in view").as_str(),
            ));
        } else {
            ui.set_map_tile_status(SharedString::from(
                "No tiles saved for this view — Download Tiles",
            ));
        }
        drawn
    }
}

/// Pushes availability + counters to the UI (only when changed).
pub fn push_availability(ui: &MetisMeshWindow, state: &mut MapState, availability: i32) {
    if state.availability != availability {
        state.availability = availability;
        ui.set_map_availability(availability);
        println!("map: availability → {availability} ({} tile(s) on SD)", state.tiles_on_sd);
    }
    ui.set_map_tiles_on_sd(state.tiles_on_sd as i32);
}

/// Rebuilds the located-contact list, applies the overlay search filter, and
/// projects pins for the current center/zoom.
#[inline(never)]
pub fn sync_contacts_and_pins(
    ui: &MetisMeshWindow,
    state: &mut MapState,
    heard: &[(StoredContact, ContactItem, Option<embassy_time::Instant>)],
    gps: Option<(f64, f64)>,
    zoom: u32,
) {
    state.located = heard
        .iter()
        .filter(|(c, _, _)| c.location_e6.is_some())
        .map(|(_, item, _)| item.clone())
        .collect();
    let q = state.query.trim().to_ascii_lowercase();
    let filtered: Vec<ContactItem> = state
        .located
        .iter()
        .filter(|item| q.is_empty() || item.name.to_ascii_lowercase().contains(&q))
        .cloned()
        .collect();
    ui.set_map_contacts(ModelRc::new(VecModel::from(filtered)));

    let Some(center) = state.center else {
        ui.set_map_pins(ModelRc::new(VecModel::from(Vec::<MapPin>::new())));
        return;
    };
    let mut pins: Vec<MapPin> = Vec::new();
    if let Some((lat, lon)) = gps {
        let (x, y) = map_tiles::project_to_viewport(
            center.0,
            center.1,
            lat,
            lon,
            zoom,
            map_tiles::MAP_W,
            map_tiles::MAP_H,
        );
        if (-20..=340).contains(&x) && (-20..=236).contains(&y) {
            pins.push(MapPin {
                name: SharedString::new(),
                x,
                y,
                favorite: false,
                is_self: true,
            });
        }
    }
    for (c, item, _) in heard.iter() {
        let Some((lat_e6, lon_e6)) = c.location_e6 else {
            continue;
        };
        let (x, y) = map_tiles::project_to_viewport(
            center.0,
            center.1,
            f64::from(lat_e6) / 1_000_000.0,
            f64::from(lon_e6) / 1_000_000.0,
            zoom,
            map_tiles::MAP_W,
            map_tiles::MAP_H,
        );
        if (-70..=390).contains(&x) && (-20..=236).contains(&y) {
            pins.push(MapPin {
                name: item.name.clone(),
                x,
                y,
                favorite: c.favorite,
                is_self: false,
            });
        }
    }
    let trail = map_trail_snapshot();
    let trail_n = trail.len();
    for (i, pt) in trail.into_iter().enumerate() {
        let (x, y) = map_tiles::project_to_viewport(
            center.0,
            center.1,
            f64::from(pt.lat_e6) / 1_000_000.0,
            f64::from(pt.lon_e6) / 1_000_000.0,
            zoom,
            map_tiles::MAP_W,
            map_tiles::MAP_H,
        );
        if (-70..=390).contains(&x) && (-20..=236).contains(&y) {
            // Prefer trailing dots over contact names; latest gets a short label.
            let name = if i + 1 == trail_n {
                SharedString::from("•")
            } else {
                SharedString::new()
            };
            let _ = pt.accent; // reserved for colored trail when MapPin gains accent
            pins.push(MapPin {
                name,
                x,
                y,
                favorite: false,
                is_self: false,
            });
        }
    }
    ui.set_map_pins(ModelRc::new(VecModel::from(pins)));
}

/// Decides whether a (re)compose is needed and performs it. Returns true
/// when a new viewport was composed (pins should be re-projected).
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn compose_if_needed(
    ui: &MetisMeshWindow,
    state: &mut MapState,
    sd: &mut Option<SdService>,
    zoom: u32,
    topo: bool,
    night: bool,
) -> bool {
    let Some(center) = state.center else {
        return false;
    };
    let key = (
        (center.0 * 1_000_000.0) as i32,
        (center.1 * 1_000_000.0) as i32,
        zoom as i32,
        topo,
        night,
    );
    if !state.force_compose && state.composed_key == key {
        return false;
    }
    state.force_compose = false;
    state.composed_key = key;
    let Some(service) = sd.as_mut().filter(|s| s.is_mounted()) else {
        return false;
    };
    let drawn = compose_viewport(ui, service, center, zoom, topo, night);
    println!(
        "map: composed Z{zoom} at {:.4},{:.4} ({drawn} tile(s))",
        center.0, center.1
    );
    true
}

// ---- Main-loop pumps / wiring (extracted from main.rs) ----

/// Registers the Maps app callbacks (intent flags only). Out of the main
/// task body for Xtensa L32R literal-range headroom.
#[inline(never)]
pub fn wire_map_callbacks(
    ui: &MetisMeshWindow,
    download: &Rc<Cell<bool>>,
    refresh: &Rc<Cell<bool>>,
    filter: &Rc<RefCell<alloc::string::String>>,
    pan: &Rc<RefCell<(f32, f32)>>,
    recenter: &Rc<Cell<bool>>,
) {
    let recenter = recenter.clone();
    ui.on_recenter_map(move || recenter.set(true));
    let download = download.clone();
    ui.on_download_map_tiles(move || download.set(true));
    let refresh = refresh.clone();
    ui.on_refresh_map_tiles(move || refresh.set(true));
    let filter = filter.clone();
    ui.on_filter_map_contacts(move |q| {
        *filter.borrow_mut() = alloc::string::String::from(q.as_str());
    });
    let pan = pan.clone();
    ui.on_pan_map(move |dx, dy| {
        let mut acc = pan.borrow_mut();
        acc.0 += dx;
        acc.1 += dy;
    });
}

/// One downloaded tile PNG arrived: decode + store on SD, update progress.
/// Kept out of the main task body for Xtensa L32R literal-range headroom.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn handle_map_tile_fetched(
    ui: &MetisMeshWindow,
    state: &mut MapState,
    sd: &mut Option<SdService>,
    topo: bool,
    z: u8,
    x: u32,
    y: i32,
    bytes: &[u8],
) {
    state.download_saved += 1;
    let saved = state.download_saved;
    let total = state.download_total;
    let detail = match sd.as_mut().filter(|s| s.is_mounted()) {
        Some(service) => match store_tile(service, topo, z, x, y, bytes) {
            Ok(path) => {
                state.tiles_dirty = true;
                println!("map: tile saved to {path}");
                format!("Saving tiles {saved}/{total}…")
            }
            Err(e) => {
                println!("map: tile z{z} {x}/{y} not saved: {e}");
                format!("Tile save failed: {e}")
            }
        },
        None => alloc::string::String::from("SD card removed during download"),
    };
    ui.set_map_download_detail(SharedString::from(detail.as_str()));
}

/// A tile batch finished: clear the downloading flag and report the tally.
#[inline(never)]
pub fn handle_map_tiles_done(ui: &MetisMeshWindow, state: &mut MapState, ok: u32, failed: u32) {
    state.downloading = false;
    ui.set_map_downloading(false);
    state.tiles_dirty = true;
    state.force_compose = true;
    let detail = if ok == 0 && failed > 0 {
        format!("Download failed ({failed} tile(s)) — check Wi-Fi")
    } else if failed > 0 {
        format!("Saved {ok} tile(s) on SD • {failed} failed")
    } else {
        format!("Saved {ok} tile(s) on SD")
    };
    ui.set_map_download_detail(SharedString::from(detail.as_str()));
    // No toast: batches fire automatically on open/pan/zoom, so a popup per
    // batch is spam. Progress/result lives in the Maps detail line above,
    // and the serial log keeps the full record.
    println!("map: download batch done ({detail})");
}

/// Queues a fetch for the viewport tiles missing from SD around `center`.
/// Returns true when a fetch was started. Cache-first: tiles already on SD
/// are never re-fetched. Shared by the Download button and the automatic
/// on-open download so both paths behave identically.
#[inline(never)]
pub fn start_map_tile_download(
    ui: &MetisMeshWindow,
    state: &mut MapState,
    sd: &mut Option<SdService>,
    center: (f64, f64),
    zoom: u32,
    topo: bool,
) -> bool {
    let missing = sd
        .as_mut()
        .map(|service| missing_viewport_tiles(service, center, zoom, topo))
        .unwrap_or_default();
    if missing.is_empty() {
        return false;
    }
    state.downloading = true;
    state.download_total = missing.len() as u32;
    state.download_saved = 0;
    ui.set_map_downloading(true);
    ui.set_map_download_detail(SharedString::from(
        format!("Downloading {} tile(s)…", missing.len()).as_str(),
    ));
    println!(
        "map: downloading {} viewport tile(s) at Z{zoom} ({:.4},{:.4})",
        missing.len(),
        center.0,
        center.1
    );
    wireless::send_cmd(wireless::WirelessCmd::MapTilesFetch { tiles: missing });
    true
}

/// Screen distance (Manhattan px) of `to` from the viewport center at `from`.
fn px_offset(from: (f64, f64), to: (f64, f64), zoom: u32) -> i32 {
    let (x, y) = map_tiles::project_to_viewport(
        from.0,
        from.1,
        to.0,
        to.1,
        zoom,
        map_tiles::MAP_W,
        map_tiles::MAP_H,
    );
    (x - map_tiles::MAP_W / 2).abs() + (y - map_tiles::MAP_H / 2).abs()
}

/// Maps app pump: keeps the availability gate honest (Wi-Fi connected + SD
/// tiles), starts viewport tile downloads, and recomposes/pins on change.
/// Runs cheap checks only while the Map app is open.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn pump_map(
    ui: &MetisMeshWindow,
    state: &mut MapState,
    sd: &mut Option<SdService>,
    heard: &[(StoredContact, ContactItem, Option<Instant>)],
    gps: Option<(f64, f64)>,
    download_flag: &Cell<bool>,
    refresh_flag: &Cell<bool>,
    filter: &RefCell<alloc::string::String>,
    focus: &RefCell<Option<(f64, f64)>>,
    pan: &RefCell<(f32, f32)>,
    recenter: &Cell<bool>,
) {
    if gps.is_some() {
        state.last_self = gps;
    }
    let open = ui.get_active_app().as_str() == "map";
    let open_edge = open && !state.was_open;
    state.was_open = open;
    if !open {
        let _ = download_flag.replace(false);
        let _ = refresh_flag.replace(false);
        let _ = pan.replace((0.0, 0.0));
        let _ = recenter.replace(false);
        return;
    }

    let wifi_connected = ui.get_wifi_status().as_str().starts_with("Connected:");
    let sd_mounted = sd.as_ref().is_some_and(|s| s.is_mounted());

    let zoom = ui.get_map_zoom().clamp(6, 16) as u32;
    let follow = ui.get_map_auto_follow();
    let tapped = recenter.replace(false);
    if tapped {
        let _ = pan.replace((0.0, 0.0));
    }

    // Center: explicit focus (GPS chip / Contacts-on-Map) wins, then GPS
    // follow, then any located contact so the app opens somewhere real.
    if let Some(f) = focus.borrow_mut().take() {
        state.center = Some(f);
        state.force_compose = true;
        println!("map: center focused at {:.4},{:.4}", f.0, f.1);
    } else if follow {
        match state.last_self {
            // Follow ignores sub-3 px GPS jitter so a parked device doesn't recompose
            // from SD every second; a tap on the center button always snaps.
            Some(me) if tapped || state.center.map_or(true, |c| px_offset(c, me, zoom) >= 3) => {
                state.center = Some(me);
                state.force_compose = true;
            }
            None if tapped => {
                let msg = if ui.get_gps_on() {
                    "No GPS fix yet. The map will center on you once it locks."
                } else {
                    "GPS is off. Turn it on in Settings to center on you."
                };
                crate::show_toast(ui, "info", "My location", msg);
            }
            _ => {}
        }
    }
    if state.center.is_none() {
        state.center = heard.iter().find_map(|(c, _, _)| {
            c.location_e6
                .map(|(la, lo)| (f64::from(la) / 1_000_000.0, f64::from(lo) / 1_000_000.0))
        });
    }

    if state.tiles_dirty {
        state.tiles_on_sd = if sd_mounted {
            sd.as_mut().map(count_tiles_on_sd).unwrap_or(0)
        } else {
            0
        };
        state.tiles_dirty = false;
        state.force_compose = true;
    }
    let avail = availability_for(
        wifi_connected,
        sd_mounted,
        state.tiles_on_sd,
        state.center.is_some(),
    );
    let prev_avail = state.availability;
    push_availability(ui, state, avail);

    let topo = ui.get_map_topo();
    let night = ui.get_map_night_mode();

    if download_flag.replace(false) && !state.downloading {
        if !wifi_connected {
            ui.set_map_download_detail(SharedString::from("Wi-Fi is not connected"));
        } else if !sd_mounted {
            ui.set_map_download_detail(SharedString::from("No microSD card mounted"));
        } else if let Some(center) = state.center {
            if !start_map_tile_download(ui, state, sd, center, zoom, topo) {
                ui.set_map_download_detail(SharedString::from("This view is already saved on SD"));
                state.force_compose = true;
            }
        } else {
            ui.set_map_download_detail(SharedString::from(
                "Waiting for GPS fix or a located contact",
            ));
        }
    }

    // Pan: the UI reports each drag's pixel offset; shift the center by it
    // so the newly exposed area is composed (and auto-downloaded below)
    // like any other view change. Tiles already on SD are reused — the
    // compositor reads them fresh each time and RAM only ever holds the
    // single 320x216 frame, so panning back costs no network at all.
    let (pan_dx, pan_dy) = pan.replace((0.0, 0.0));
    if pan_dx.abs() >= 6.0 || pan_dy.abs() >= 6.0 {
        if let Some(center) = state.center {
            let shifted = metis_mesh_core::map_tiles::shift_center_px(
                center.0,
                center.1,
                zoom,
                f64::from(pan_dx),
                f64::from(pan_dy),
            );
            if shifted != center {
                state.center = Some(shifted);
                state.force_compose = true;
                println!("map: panned to {:.4},{:.4}", shifted.0, shifted.1);
            }
        }
    }

    // Auto-download: when Maps opens (or the view/center/style changes, or
    // the gate newly reaches the no-tiles state) with Wi-Fi connected, an SD
    // card mounted, and a known center, fetch the missing viewport tiles
    // right away so the map appears around the current position without a
    // tap. Each view is auto-fetched at most once — a failed batch is left
    // for the manual Download button instead of retrying in a loop.
    let view_key = state.center.map(|(lat, lon)| {
        (
            (lat * 10_000.0) as i32,
            (lon * 10_000.0) as i32,
            zoom as i32,
            topo,
        )
    });
    let became_tileless = avail == AVAIL_NO_TILES && prev_avail != AVAIL_NO_TILES;
    if (open_edge || became_tileless || view_key != state.auto_view_key)
        && wifi_connected
        && sd_mounted
        && !state.downloading
    {
        state.auto_view_key = view_key;
        if let Some(center) = state.center {
            if start_map_tile_download(ui, state, sd, center, zoom, topo) {
                println!("map: auto-download started for the current view");
            }
        }
    }

    if refresh_flag.replace(false) {
        state.force_compose = true;
    }
    if let Some((lat, lon)) = state.center {
        ui.set_map_coords_label(SharedString::from(format!("{lat:.4}, {lon:.4}").as_str()));
    }

    let query = filter.borrow().clone();
    let query_changed = query != state.query;
    if query_changed {
        state.query = query;
    }

    let composed = compose_if_needed(ui, state, sd, zoom, topo, night);
    if open_edge || composed || query_changed {
        let me = state.last_self;
        sync_contacts_and_pins(ui, state, heard, me, zoom);
    }
}
