//! Lightweight `no_std` polyline graph rasterizer into `slint::Image`.
//!
//! Replaces Slint's `Path` element (`slint/software-renderer-path` + `zeno`, ~120 KiB of
//! flash `.text`) with a tiny Bresenham line + subtle translucent area-fill renderer over
//! `"M x y L x y ..."` coordinate strings.

use alloc::vec::Vec;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// Default Metis accent cyan (`#38BDF8`, opaque) — matches Theme accent-name "Cyan".
pub const ACCENT_CYAN: [u8; 4] = [0x38, 0xBD, 0xF8, 0xFF];

/// Converts a Slint ARGB-encoded color to RGBA8 for [`render_polyline_image`].
#[inline]
pub fn rgba8_from_argb(argb: u32) -> [u8; 4] {
    [
        ((argb >> 16) & 0xff) as u8,
        ((argb >> 8) & 0xff) as u8,
        (argb & 0xff) as u8,
        ((argb >> 24) & 0xff) as u8,
    ]
}

/// Parses an SVG polyline path (`"M x y L x y ..."`) into `(x, y)` pixel coordinates.
fn parse_points(svg_path: &str) -> Vec<(i32, i32)> {
    let mut pts = Vec::new();
    let mut nums = svg_path
        .split(|c: char| c.is_ascii_whitespace() || c == ',' || c == 'M' || c == 'L' || c == 'm' || c == 'l')
        .filter(|tok| !tok.is_empty());
    while let (Some(xs), Some(ys)) = (nums.next(), nums.next()) {
        if let (Ok(xf), Ok(yf)) = (xs.parse::<f32>(), ys.parse::<f32>()) {
            // Manual round-to-nearest so we stay libm-free.
            let xi = if xf >= 0.0 { (xf + 0.5) as i32 } else { (xf - 0.5) as i32 };
            let yi = if yf >= 0.0 { (yf + 0.5) as i32 } else { (yf - 0.5) as i32 };
            pts.push((xi, yi));
        }
    }
    pts
}

#[inline]
fn put_pixel(buf: &mut [Rgba8Pixel], w: i32, h: i32, x: i32, y: i32, px: Rgba8Pixel) {
    if x >= 0 && x < w && y >= 0 && y < h {
        buf[(y * w + x) as usize] = px;
    }
}

/// Renders an SVG polyline (`"M x y L x y ..."`) into a `width x height` RGBA `slint::Image`.
///
/// Returns `Image::default()` when `svg_path` has fewer than 2 valid points or dimensions are 0.
/// `fill_alpha` (0..=255) paints a subtle translucent area fill beneath the line when non-zero.
pub fn render_polyline_image(
    svg_path: &str,
    width: u32,
    height: u32,
    stroke_rgba: [u8; 4],
    fill_alpha: u8,
) -> Image {
    if svg_path.is_empty() || width == 0 || height == 0 {
        return Image::default();
    }
    let pts = parse_points(svg_path);
    if pts.len() < 2 {
        return Image::default();
    }

    let w = width as i32;
    let h = height as i32;
    let mut pixel_buf = SharedPixelBuffer::<Rgba8Pixel>::new(width, height);
    let data = pixel_buf.make_mut_slice();

    let stroke = Rgba8Pixel::new(stroke_rgba[0], stroke_rgba[1], stroke_rgba[2], stroke_rgba[3]);

    // Optional subtle vertical area fill beneath each segment.
    if fill_alpha > 0 {
        let fill = Rgba8Pixel::new(stroke_rgba[0], stroke_rgba[1], stroke_rgba[2], fill_alpha);
        for seg in pts.windows(2) {
            let (x0, y0) = seg[0];
            let (x1, y1) = seg[1];
            let dx = x1 - x0;
            if dx == 0 {
                continue;
            }
            let (lx, ly, rx, ry) = if x0 < x1 { (x0, y0, x1, y1) } else { (x1, y1, x0, y0) };
            let span = (rx - lx).max(1);
            let start_x = lx.max(0);
            let end_x = rx.min(w - 1);
            for x in start_x..=end_x {
                let top_y = ly + ((ry - ly) * (x - lx)) / span;
                let y_from = top_y.clamp(0, h - 1);
                for y in y_from..h {
                    data[(y * w + x) as usize] = fill;
                }
            }
        }
    }

    // Crisp 2px Bresenham polyline.
    for seg in pts.windows(2) {
        let (mut x0, mut y0) = seg[0];
        let (x1, y1) = seg[1];
        let dx = (x1 - x0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let dy = -(y1 - y0).abs();
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;

        loop {
            put_pixel(data, w, h, x0, y0, stroke);
            put_pixel(data, w, h, x0, y0 + 1, stroke);
            if x0 == x1 && y0 == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x0 += sx;
            }
            if e2 <= dx {
                err += dx;
                y0 += sy;
            }
        }
    }

    Image::from_rgba8(pixel_buf)
}
