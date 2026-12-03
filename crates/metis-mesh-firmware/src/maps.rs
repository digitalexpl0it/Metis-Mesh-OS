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
use alloc::string::String;
use alloc::vec::Vec;

use esp_println::println;
use metis_mesh_core::map_tiles;
use metis_mesh_core::png::decode_png_rgb565;
use metis_mesh_core::records::StoredContact;
use slint::{Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};

use metis_mesh_ui::{ContactItem, MapPin, MetisMeshWindow};

use crate::sd::SdService;

/// Availability codes mirrored in `main.slint` / `map_view.slint`.
pub const AVAIL_READY: i32 = 0;
pub const AVAIL_NO_WIFI: i32 = 1;
pub const AVAIL_NO_SD: i32 = 2;
pub const AVAIL_NO_TILES: i32 = 3;
pub const AVAIL_NO_CENTER: i32 = 4;

const TILE_BYTES: usize = 256 * 256 * 2;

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
