use std::f64::consts::PI;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use image::RgbaImage;
use slint::{Image, Rgb8Pixel, SharedPixelBuffer};

/// Viewport dimensions for MapView (`320x216`).
pub const MAP_W: u32 = 320;
pub const MAP_H: u32 = 216;
const TILE_SIZE: i32 = 256;

/// Converts (lat, lon, zoom) to fractional Web Mercator tile coordinates.
pub fn lat_lon_to_tile_f64(lat: f64, lon: f64, zoom: u32) -> (f64, f64) {
    let n = (1u64 << zoom) as f64;
    let x = (lon + 180.0) / 360.0 * n;
    let lat_rad = lat.clamp(-85.0511, 85.0511).to_radians();
    let y = (1.0 - (lat_rad.tan() + 1.0 / lat_rad.cos()).ln() / PI) / 2.0 * n;
    (x, y)
}

fn cache_path(topo: bool, zoom: u32, x: i32, y: i32) -> PathBuf {
    let style = if topo { "topo" } else { "osm" };
    PathBuf::from(".cache")
        .join("sd_maps")
        .join(style)
        .join(zoom.to_string())
        .join(x.to_string())
        .join(format!("{y}.png"))
}

fn load_or_fetch_tile(
    topo: bool,
    zoom: u32,
    x: i32,
    y: i32,
    allow_download: bool,
) -> Option<RgbaImage> {
    let max_tile = 1i32 << zoom;
    if y < 0 || y >= max_tile {
        return None;
    }
    let wx = x.rem_euclid(max_tile);
    let path = cache_path(topo, zoom, wx, y);

    // 1. Check local SD-simulated tile cache first (works offline!)
    if let Ok(bytes) = fs::read(&path) {
        if let Ok(img) = image::load_from_memory(&bytes) {
            return Some(img.to_rgba8());
        }
    }

    // 2. Only fetch over network when Wi-Fi is ON
    if !allow_download {
        return None;
    }

    let url = if topo {
        format!("https://a.tile.opentopomap.org/{zoom}/{wx}/{y}.png")
    } else {
        format!("https://tile.openstreetmap.org/{zoom}/{wx}/{y}.png")
    };

    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(4))
        .timeout_read(Duration::from_secs(6))
        .user_agent("MetisMeshOS-Simulator/0.1 (ESP32-S3 T-Deck Plus MeshCore)")
        .build();

    let resp = agent.get(&url).call().ok()?;
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut resp.into_reader(), &mut bytes).ok()?;

    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(&path, &bytes);

    image::load_from_memory(&bytes).ok().map(|img| img.to_rgba8())
}

/// Renders a `320x216` map viewport centered at `(lat, lon, zoom)` into a `slint::Image`.
/// Returns `(Option<Image>, tiles_loaded, from_network)`.
pub fn render_map_viewport(
    lat: f64,
    lon: f64,
    zoom: u32,
    topo: bool,
    night_mode: bool,
    wifi_on: bool,
) -> (Option<Image>, usize) {
    let z = zoom.clamp(2, 16);
    let (fx, fy) = lat_lon_to_tile_f64(lat, lon, z);
    let center_px_x = (fx * TILE_SIZE as f64).round() as i32;
    let center_px_y = (fy * TILE_SIZE as f64).round() as i32;

    let top_left_x = center_px_x - (MAP_W as i32) / 2;
    let top_left_y = center_px_y - (MAP_H as i32) / 2;

    let min_tx = top_left_x.div_euclid(TILE_SIZE);
    let max_tx = (top_left_x + MAP_W as i32 - 1).div_euclid(TILE_SIZE);
    let min_ty = top_left_y.div_euclid(TILE_SIZE);
    let max_ty = (top_left_y + MAP_H as i32 - 1).div_euclid(TILE_SIZE);

    let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(MAP_W, MAP_H);
    let pixels = buf.make_mut_slice();
    let bg = if night_mode {
        Rgb8Pixel::new(10, 20, 36)
    } else {
        Rgb8Pixel::new(220, 230, 242)
    };
    pixels.fill(bg);

    let mut loaded = 0usize;

    for ty in min_ty..=max_ty {
        for tx in min_tx..=max_tx {
            if let Some(tile) = load_or_fetch_tile(topo, z, tx, ty, wifi_on) {
                loaded += 1;
                let tile_origin_x = tx * TILE_SIZE - top_left_x;
                let tile_origin_y = ty * TILE_SIZE - top_left_y;

                for py in 0..TILE_SIZE {
                    let dst_y = tile_origin_y + py;
                    if dst_y < 0 || dst_y >= MAP_H as i32 {
                        continue;
                    }
                    for px in 0..TILE_SIZE {
                        let dst_x = tile_origin_x + px;
                        if dst_x < 0 || dst_x >= MAP_W as i32 {
                            continue;
                        }
                        let p = tile.get_pixel(px as u32, py as u32);
                        let (r, g, b) = if night_mode {
                            // Clean dark-mode map inversion with subtle midnight-blue tint
                            let ir = (255u8.saturating_sub(p[0]) as u16 * 78 / 100) as u8;
                            let ig = (255u8.saturating_sub(p[1]) as u16 * 85 / 100) as u8;
                            let ib = (255u8.saturating_sub(p[2]) as u16 * 96 / 100).min(255) as u8;
                            (ir, ig, ib)
                        } else {
                            (p[0], p[1], p[2])
                        };
                        let idx = (dst_y as u32 * MAP_W + dst_x as u32) as usize;
                        pixels[idx] = Rgb8Pixel::new(r, g, b);
                    }
                }
            }
        }
    }

    if loaded == 0 {
        (None, 0)
    } else {
        (Some(Image::from_rgb8(buf)), loaded)
    }
}
