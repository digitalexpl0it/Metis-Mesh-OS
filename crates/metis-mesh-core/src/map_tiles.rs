//! Web-Mercator tile math shared by the firmware Maps app and the simulator.
//!
//! Tiles are 256×256; the map viewport is 320×216 px. All coordinates use the
//! standard slippy-map projection (same formulas the simulator shipped with).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// Tile edge length in pixels.
pub const TILE_PX: i32 = 256;
/// Map viewport size in pixels.
pub const MAP_W: i32 = 320;
pub const MAP_H: i32 = 216;
/// Zoom limits offered by the UI.
pub const MIN_ZOOM: u32 = 6;
pub const MAX_ZOOM: u32 = 16;

/// A tile intersecting the viewport, with the viewport pixel position of the
/// tile's top-left corner (may be negative — the tile is clipped).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TilePlacement {
    /// Tile X, unwrapped (may fall outside `0..2^z` at the antimeridian).
    pub tx: i32,
    /// Tile Y, always within `0..2^z`.
    pub ty: i32,
    pub dst_x: i32,
    pub dst_y: i32,
}

impl TilePlacement {
    /// Tile X wrapped into `0..2^z` (the fetchable tile identity).
    pub fn wrapped_x(&self, zoom: u32) -> i32 {
        self.tx.rem_euclid(1 << zoom)
    }
}

/// Converts (lat, lon, zoom) to fractional tile coordinates.
pub fn lat_lon_to_tile_f64(lat: f64, lon: f64, zoom: u32) -> (f64, f64) {
    let n = (1u64 << zoom) as f64;
    let x = (lon + 180.0) / 360.0 * n;
    let lat_rad = lat.clamp(-85.0511, 85.0511).to_radians_f64();
    let y = (1.0 - libm::log(libm::tan(lat_rad) + 1.0 / libm::cos(lat_rad)) / core::f64::consts::PI)
        / 2.0
        * n;
    (x, y)
}

/// Global pixel coordinates of (lat, lon) at `zoom` (tile coords × 256).
pub fn lat_lon_to_world_px(lat: f64, lon: f64, zoom: u32) -> (f64, f64) {
    let (fx, fy) = lat_lon_to_tile_f64(lat, lon, zoom);
    (fx * TILE_PX as f64, fy * TILE_PX as f64)
}

/// Tiles needed to fill a `view_w`×`view_h` viewport centered at (lat, lon),
/// in row-major order. Y is clamped to the valid tile range; X is unwrapped
/// (use [`TilePlacement::wrapped_x`] for fetches).
pub fn viewport_tiles(
    center_lat: f64,
    center_lon: f64,
    zoom: u32,
    view_w: i32,
    view_h: i32,
) -> Vec<TilePlacement> {
    let z = zoom.clamp(2, MAX_ZOOM);
    let (cx, cy) = lat_lon_to_world_px(center_lat, center_lon, z);
    let center_px_x = libm::round(cx) as i32;
    let center_px_y = libm::round(cy) as i32;
    let top_left_x = center_px_x - view_w / 2;
    let top_left_y = center_px_y - view_h / 2;
    let min_tx = top_left_x.div_euclid(TILE_PX);
    let max_tx = (top_left_x + view_w - 1).div_euclid(TILE_PX);
    let min_ty = top_left_y.div_euclid(TILE_PX);
    let max_ty = (top_left_y + view_h - 1).div_euclid(TILE_PX);
    let max_valid_y = (1i32 << z) - 1;
    let mut out = Vec::new();
    for ty in min_ty..=max_ty {
        if ty < 0 || ty > max_valid_y {
            continue;
        }
        for tx in min_tx..=max_tx {
            out.push(TilePlacement {
                tx,
                ty,
                dst_x: tx * TILE_PX - top_left_x,
                dst_y: ty * TILE_PX - top_left_y,
            });
        }
    }
    out
}

/// Projects (lat, lon) into viewport pixel coordinates for the same center.
/// The result may fall outside the viewport; callers clip.
pub fn project_to_viewport(
    center_lat: f64,
    center_lon: f64,
    lat: f64,
    lon: f64,
    zoom: u32,
    view_w: i32,
    view_h: i32,
) -> (i32, i32) {
    let z = zoom.clamp(2, MAX_ZOOM);
    let (cx, cy) = lat_lon_to_world_px(center_lat, center_lon, z);
    let (px, py) = lat_lon_to_world_px(lat, lon, z);
    (
        libm::round(px - cx) as i32 + view_w / 2,
        libm::round(py - cy) as i32 + view_h / 2,
    )
}

/// SD-relative path of a decoded RGB565 tile: `MAPS/{osm|topo}/{z}/{x}/{y}.565`
/// (the `.565` extension keeps every component inside FAT 8.3 limits).
pub fn sd_tile_rel_path(topo: bool, zoom: u32, x: i32, y: i32) -> String {
    let style = if topo { "topo" } else { "osm" };
    format!("MAPS/{style}/{zoom}/{x}/{y}.565")
}

/// HTTPS URL for a tile PNG on the public tile servers.
pub fn tile_url(topo: bool, zoom: u32, x: i32, y: i32) -> String {
    if topo {
        format!("https://a.tile.opentopomap.org/{zoom}/{x}/{y}.png")
    } else {
        format!("https://tile.openstreetmap.org/{zoom}/{x}/{y}.png")
    }
}

/// Small helper trait shim: `f64::to_radians` is not in `core` for no_std.
trait ToRadiansF64 {
    fn to_radians_f64(self) -> f64;
}
impl ToRadiansF64 for f64 {
    fn to_radians_f64(self) -> f64 {
        self * (core::f64::consts::PI / 180.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_tile_for_san_francisco_z12() {
        // San Francisco (37.7749, -122.4194) at z12 is tile (655, 1583).
        let (fx, fy) = lat_lon_to_tile_f64(37.7749, -122.4194, 12);
        assert_eq!(fx as i32, 655, "fx {fx}");
        assert_eq!(fy as i32, 1583, "fy {fy}");
    }

    #[test]
    fn viewport_covers_with_six_or_fewer_tiles() {
        let tiles = viewport_tiles(37.7749, -122.4194, 12, MAP_W, MAP_H);
        assert!(!tiles.is_empty() && tiles.len() <= 6, "{} tiles", tiles.len());
        // Every placement must intersect the viewport.
        for t in &tiles {
            assert!(t.dst_x > -TILE_PX && t.dst_x < MAP_W);
            assert!(t.dst_y > -TILE_PX && t.dst_y < MAP_H);
        }
    }

    #[test]
    fn center_projects_to_viewport_center() {
        let (x, y) = project_to_viewport(37.7749, -122.4194, 37.7749, -122.4194, 12, MAP_W, MAP_H);
        assert_eq!((x, y), (MAP_W / 2, MAP_H / 2));
    }

    #[test]
    fn paths_and_urls() {
        assert_eq!(sd_tile_rel_path(false, 12, 655, 1583), "MAPS/osm/12/655/1583.565");
        assert_eq!(sd_tile_rel_path(true, 9, 1, 2), "MAPS/topo/9/1/2.565");
        assert!(tile_url(false, 12, 655, 1583).ends_with("/12/655/1583.png"));
        assert!(tile_url(true, 12, 655, 1583).contains("opentopomap.org"));
    }
}
