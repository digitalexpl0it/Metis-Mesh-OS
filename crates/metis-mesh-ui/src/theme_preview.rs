//! Tiny RGBA canvas for the Display & Theme card previews.
//!
//! Drawing the miniature windows here (instead of ~25 Slint elements per card) keeps the
//! generated UI code small; each preview is a single image in PSRAM.

use metis_mesh_core::theme::{self, ResolvedTheme};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// Theme card preview: 66 px miniature window + a 12 px row of palette dots.
pub const THEME_PREVIEW_W: u32 = 114;
pub const THEME_PREVIEW_H: u32 = 78;
const WINDOW_H: u32 = 66;
/// Wallpaper card preview (also the wallpaper thumbnail size: a quarter of 320×240).
pub const WALL_PREVIEW_W: u32 = 80;
pub const WALL_PREVIEW_H: u32 = 60;

pub type Pixels = SharedPixelBuffer<Rgba8Pixel>;

struct Canvas {
    w: u32,
    h: u32,
    px: Pixels,
}

fn split(argb: u32) -> (u32, u32, u32, u32) {
    (argb >> 24, (argb >> 16) & 0xFF, (argb >> 8) & 0xFF, argb & 0xFF)
}

fn lerp(a: u32, b: u32, t: u32) -> u32 {
    // t in 0..=256
    let ch = |s: u32| -> u32 {
        let x = (a >> s) & 0xFF;
        let y = (b >> s) & 0xFF;
        ((x * (256 - t) + y * t) >> 8) & 0xFF
    };
    (ch(24) << 24) | (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

/// Approximates Slint's `brighter(0.45)` used for gradient cards.
pub(crate) fn brighter(argb: u32) -> u32 {
    let (a, r, g, b) = split(argb);
    let up = |c: u32| (c * 145 / 100 + 10).min(255);
    (a << 24) | (up(r) << 16) | (up(g) << 8) | up(b)
}

impl Canvas {
    fn new(w: u32, h: u32) -> Self {
        Self { w, h, px: SharedPixelBuffer::new(w, h) }
    }

    /// Source-over blend of one ARGB color onto a (possibly transparent) pixel.
    fn blend(&mut self, x: u32, y: u32, argb: u32) {
        if x >= self.w || y >= self.h {
            return;
        }
        let (sa, sr, sg, sb) = split(argb);
        if sa == 0 {
            return;
        }
        let i = (y * self.w + x) as usize;
        let d = self.px.make_mut_slice()[i];
        let da = u32::from(d.a) * (255 - sa) / 255;
        let oa = sa + da;
        let mix = |s: u32, dc: u8| ((s * sa + u32::from(dc) * da) / oa) as u8;
        self.px.make_mut_slice()[i] = Rgba8Pixel {
            r: mix(sr, d.r),
            g: mix(sg, d.g),
            b: mix(sb, d.b),
            a: oa as u8,
        };
    }

    #[inline(never)]
    fn fill(&mut self, x: u32, y: u32, w: u32, h: u32, argb: u32) {
        for yy in y..(y + h).min(self.h) {
            for xx in x..(x + w).min(self.w) {
                self.blend(xx, yy, argb);
            }
        }
    }

    /// Diagonal (top-left → bottom-right) gradient.
    #[inline(never)]
    fn diagonal(&mut self, x: u32, y: u32, w: u32, h: u32, a: u32, b: u32) {
        for dy in 0..h {
            for dx in 0..w {
                let t = (dx * 256 / w.max(1) + dy * 256 / h.max(1)) / 2;
                self.blend(x + dx, y + dy, lerp(a, b, t));
            }
        }
    }

    fn vertical(&mut self, x: u32, y: u32, w: u32, h: u32, a: u32, b: u32) {
        for dy in 0..h {
            let c = lerp(a, b, dy * 256 / h.max(1));
            self.fill(x, y + dy, w, 1, c);
        }
    }

    fn outline(&mut self, x: u32, y: u32, w: u32, h: u32, argb: u32) {
        self.fill(x, y, w, 1, argb);
        self.fill(x, y + h - 1, w, 1, argb);
        self.fill(x, y + 1, 1, h - 2, argb);
        self.fill(x + w - 1, y + 1, 1, h - 2, argb);
    }

    #[inline(never)]
    fn circle(&mut self, cx: i32, cy: i32, r: i32, argb: u32) {
        for dy in -r..=r {
            for dx in -r..=r {
                if dx * dx + dy * dy <= r * r + r / 2 {
                    let (x, y) = (cx + dx, cy + dy);
                    if x >= 0 && y >= 0 {
                        self.blend(x as u32, y as u32, argb);
                    }
                }
            }
        }
    }

    /// Nearest-neighbor copy of `src` into the given rectangle (opaque).
    #[inline(never)]
    fn blit(&mut self, src: &Pixels, x: u32, y: u32, w: u32, h: u32) {
        let (sw, sh) = (src.width(), src.height());
        if sw == 0 || sh == 0 {
            return;
        }
        let s = src.as_slice();
        for dy in 0..h.min(self.h.saturating_sub(y)) {
            let sy = dy * sh / h;
            for dx in 0..w.min(self.w.saturating_sub(x)) {
                let sx = dx * sw / w;
                let p = s[(sy * sw + sx) as usize];
                let i = ((y + dy) * self.w + x + dx) as usize;
                self.px.make_mut_slice()[i] = Rgba8Pixel { a: 255, ..p };
            }
        }
    }

    /// Makes the pixels outside an `r`-radius rounded rectangle transparent.
    #[inline(never)]
    fn round_corners(&mut self, x: u32, y: u32, w: u32, h: u32, r: u32) {
        let r = r.min(w / 2).min(h / 2) as i32;
        for dy in 0..r {
            for dx in 0..r {
                let (ox, oy) = (r - dx, r - dy);
                if ox * ox + oy * oy > r * r {
                    for (px, py) in [
                        (x + dx as u32, y + dy as u32),
                        (x + w - 1 - dx as u32, y + dy as u32),
                        (x + dx as u32, y + h - 1 - dy as u32),
                        (x + w - 1 - dx as u32, y + h - 1 - dy as u32),
                    ] {
                        if px < self.w && py < self.h {
                            self.px.make_mut_slice()[(py * self.w + px) as usize] = Rgba8Pixel::default();
                        }
                    }
                }
            }
        }
    }

    fn image(self) -> Image {
        Image::from_rgba8(self.px)
    }
}

/// Paints the desktop background of `r` (or `wallpaper`, when the theme shows an image).
#[inline(never)]
fn background(c: &mut Canvas, r: &ResolvedTheme, wallpaper: Option<&Pixels>, w: u32, h: u32) {
    match (r.bg_mode.as_str(), wallpaper) {
        (theme::bg::IMAGE, Some(px)) => c.blit(px, 0, 0, w, h),
        (theme::bg::BLACK, _) => c.fill(0, 0, w, h, 0xFF00_0000),
        (theme::bg::COLOR, _) => c.fill(0, 0, w, h, r.bg_solid | 0xFF00_0000),
        _ => c.diagonal(0, 0, w, h, r.bg_grad_start | 0xFF00_0000, r.bg_grad_end | 0xFF00_0000),
    }
}

/// A miniature window in the theme's colors (top bar, a card with text and an accent pill,
/// the dock) over its background, plus five palette dots underneath.
#[inline(never)]
pub fn theme_preview(r: &ResolvedTheme, wallpaper: Option<&Pixels>) -> Image {
    let (w, h) = (THEME_PREVIEW_W, WINDOW_H);
    let mut c = Canvas::new(THEME_PREVIEW_W, THEME_PREVIEW_H);
    background(&mut c, r, wallpaper, w, h);

    // Top bar: title stub + accent status pill.
    c.fill(0, 0, w, 9, r.bg_top_bar);
    c.fill(4, 3, 18, 3, r.text_primary);
    c.fill(w - 12, 2, 8, 4, r.accent);

    // Content card.
    let (cx, cy, cw, ch) = (7, 14, w - 14, 30);
    if r.card_gradient {
        c.vertical(cx, cy, cw, ch, brighter(r.card_tint), r.card_tint);
    } else {
        c.fill(cx, cy, cw, ch, r.card_tint);
    }
    c.outline(cx, cy, cw, ch, r.card_border);
    c.fill(cx + 6, cy + 7, 46, 4, r.text_primary);
    c.fill(cx + 6, cy + 16, 32, 3, r.text_secondary);
    let (px, py) = ((cx + cw - 26) as i32, (cy + 14) as i32);
    c.fill(px as u32 + 5, py as u32 - 5, 10, 11, r.accent);
    c.circle(px + 5, py, 5, r.accent);
    c.circle(px + 15, py, 5, r.accent);

    // Dock.
    c.fill(0, h - 14, w, 14, r.bg_top_bar);
    let mid = (w / 2) as i32;
    c.circle(mid - 14, h as i32 - 7, 3, r.accent);
    c.circle(mid, h as i32 - 7, 3, r.text_secondary);
    c.circle(mid + 14, h as i32 - 7, 3, r.text_secondary);
    c.round_corners(0, 0, w, h, 5);

    // Palette dots.
    let ring = if r.light_mode { 0x400F_172A } else { 0x40FF_FFFF };
    let dots = [
        if r.bg_mode == theme::bg::COLOR { r.bg_solid } else { r.bg_grad_start },
        r.card_tint | 0xFF00_0000,
        r.text_primary,
        r.text_secondary,
        r.accent,
    ];
    for (i, col) in dots.iter().enumerate() {
        let x = 6 + i as i32 * 12;
        let y = WINDOW_H as i32 + 6;
        c.circle(x, y, 5, ring);
        c.circle(x, y, 4, *col | 0xFF00_0000);
    }
    c.image()
}

/// Wallpaper strip preview: the theme background, black, or an image thumbnail.
#[inline(never)]
pub fn wallpaper_preview(r: Option<&ResolvedTheme>, thumb: Option<&Pixels>) -> Image {
    let (w, h) = (WALL_PREVIEW_W, WALL_PREVIEW_H);
    let mut c = Canvas::new(w, h);
    match (r, thumb) {
        (_, Some(px)) => c.blit(px, 0, 0, w, h),
        (Some(r), None) => background(&mut c, r, None, w, h),
        (None, None) => c.fill(0, 0, w, h, 0xFF00_0000),
    }
    c.round_corners(0, 0, w, h, 5);
    c.image()
}

/// Box-filtered [`WALL_PREVIEW_W`]×[`WALL_PREVIEW_H`] thumbnail from a full-screen RGB565
/// wallpaper. `None` when the buffer is smaller than `w * h` pixels.
#[inline(never)]
pub fn thumb_from_rgb565(rgb565: &[u16], w: u32, h: u32) -> Option<Pixels> {
    if w == 0 || h == 0 || rgb565.len() < (w as usize) * (h as usize) {
        return None;
    }
    let (tw, th) = (WALL_PREVIEW_W, WALL_PREVIEW_H);
    let sx = (w / tw).max(1);
    let sy = (h / th).max(1);
    let n = sx * sy;
    let mut buf = Pixels::new(tw, th);
    let out = buf.make_mut_slice();
    for ty in 0..th {
        for tx in 0..tw {
            let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
            for dy in 0..sy {
                let y = (ty * sy + dy).min(h - 1);
                for dx in 0..sx {
                    let x = (tx * sx + dx).min(w - 1);
                    let px = rgb565[(y * w + x) as usize];
                    r += u32::from((px >> 11) & 0x1F) << 3;
                    g += u32::from((px >> 5) & 0x3F) << 2;
                    b += u32::from(px & 0x1F) << 3;
                }
            }
            out[(ty * tw + tx) as usize] = Rgba8Pixel {
                r: (r / n) as u8,
                g: (g / n) as u8,
                b: (b / n) as u8,
                a: 255,
            };
        }
    }
    Some(buf)
}
