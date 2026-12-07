//! Contact-share QR rasterizer into `slint::Image`.
//!
//! Encodes the official MeshCore URI with `qrcodegen-no-heap` (no_std buffers)
//! and paints a white/black square suitable for the Settings share modal.

use alloc::vec;
use alloc::vec::Vec;
use qrcodegen_no_heap::{QrCode, QrCodeEcc, Version};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// Quiet-zone modules on each side (QR spec recommends 4; 2 is still scannable
/// at our 104 px modal size and leaves more module resolution).
const QUIET: i32 = 2;

/// Max QR version we allocate for. Version 12 holds ~366 byte-mode codewords
/// at ECC Medium — far above a contact URI even with a long display name.
const MAX_VER: Version = Version::new(12);

/// Renders `text` as a square black-on-white QR into an `out_px × out_px` image.
///
/// Returns `Image::default()` if encoding fails (empty / too long) or `out_px` is 0.
pub fn render_qr_image(text: &str, out_px: u32) -> Image {
    if text.is_empty() || out_px == 0 {
        return Image::default();
    }

    let buf_len = MAX_VER.buffer_len();
    let mut tempbuffer: Vec<u8> = vec![0u8; buf_len];
    let mut outbuffer: Vec<u8> = vec![0u8; buf_len];

    let Ok(qr) = QrCode::encode_text(
        text,
        &mut tempbuffer,
        &mut outbuffer,
        QrCodeEcc::Medium,
        Version::MIN,
        MAX_VER,
        None,
        true,
    ) else {
        return Image::default();
    };

    let modules = qr.size();
    let span = modules + QUIET * 2;
    if span <= 0 {
        return Image::default();
    }

    let scale = (out_px as i32 / span).max(1);
    let drawn = span * scale;
    let origin = ((out_px as i32) - drawn) / 2;

    let mut pixel_buf = SharedPixelBuffer::<Rgba8Pixel>::new(out_px, out_px);
    let data = pixel_buf.make_mut_slice();
    let white = Rgba8Pixel::new(255, 255, 255, 255);
    let black = Rgba8Pixel::new(0, 0, 0, 255);

    for px in data.iter_mut() {
        *px = white;
    }

    let w = out_px as i32;
    for my in 0..modules {
        for mx in 0..modules {
            if !qr.get_module(mx, my) {
                continue;
            }
            let x0 = origin + (mx + QUIET) * scale;
            let y0 = origin + (my + QUIET) * scale;
            for dy in 0..scale {
                let yy = y0 + dy;
                if yy < 0 || yy >= w {
                    continue;
                }
                let row = (yy as u32 * out_px) as usize;
                for dx in 0..scale {
                    let xx = x0 + dx;
                    if xx >= 0 && xx < w {
                        data[row + xx as usize] = black;
                    }
                }
            }
        }
    }

    Image::from_rgba8(pixel_buf)
}

/// Builds the official contact-share URI and renders its QR image.
pub fn render_contact_qr(name: &str, public_key_hex: &str, out_px: u32) -> (Image, alloc::string::String) {
    let uri = metis_mesh_core::contact_share::contact_share_uri(name, public_key_hex);
    let img = render_qr_image(&uri, out_px);
    (img, uri)
}
