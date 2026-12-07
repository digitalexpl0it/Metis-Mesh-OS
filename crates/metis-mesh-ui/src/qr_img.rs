//! Contact-share QR rasterizer into `slint::Image`.
//!
//! Encodes the official MeshCore URI with `qrcodegen-no-heap` (no_std buffers)
//! and paints a white/black square suitable for the Settings share modal.

use alloc::vec;
use alloc::vec::Vec;
use qrcodegen_no_heap::{QrCode, QrCodeEcc, Version};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// Quiet-zone modules on each side (QR spec recommends 4; 2 is still scannable
/// at our modal size and keeps more of the canvas for data modules).
const QUIET: i32 = 2;

/// Max QR version we allocate for. Version 12 holds ~366 byte-mode codewords
/// at ECC Medium — far above a contact URI even with a long display name.
const MAX_VER: Version = Version::new(12);

/// Renders `text` as a square black-on-white QR into an `out_px × out_px` image.
///
/// Modules are stretched to fill the full canvas (including quiet zone), so the
/// image matches its Slint placeholder without letterboxing from integer scale.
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

    let mut pixel_buf = SharedPixelBuffer::<Rgba8Pixel>::new(out_px, out_px);
    let data = pixel_buf.make_mut_slice();
    let white = Rgba8Pixel::new(255, 255, 255, 255);
    let black = Rgba8Pixel::new(0, 0, 0, 255);

    for px in data.iter_mut() {
        *px = white;
    }

    let out = out_px as i32;
    // Map each module (and quiet cells) onto a contiguous pixel range so the
    // symbol fills `out_px` exactly — integer floor/ceil avoids a shrunken
    // centered QR with large unused borders.
    for my in 0..modules {
        let y0 = ((my + QUIET) * out) / span;
        let y1 = ((my + QUIET + 1) * out) / span;
        if y1 <= y0 {
            continue;
        }
        for mx in 0..modules {
            if !qr.get_module(mx, my) {
                continue;
            }
            let x0 = ((mx + QUIET) * out) / span;
            let x1 = ((mx + QUIET + 1) * out) / span;
            if x1 <= x0 {
                continue;
            }
            for yy in y0..y1 {
                let row = (yy as u32 * out_px) as usize;
                for xx in x0..x1 {
                    data[row + xx as usize] = black;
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
