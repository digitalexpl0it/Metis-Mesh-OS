//! External Theme Pack (`.theme`) codec for Metis Mesh OS.
//!
//! Theme packs live in `/flash/THEMES/` (internal LittleFS) with `/sd/THEMES/` fallback on
//! microSD. Each file is a CRC32-protected TLV record so new theme tokens can be added in future
//! OS versions without breaking existing `.theme` files (unknown tags are skipped cleanly).
//!
//! Binary layout (`MTPK` v1, little-endian):
//! - `0..4`:   magic `b"MTPK"`
//! - `4..6`:   format version (`1`)
//! - `6..8`:   flags (`0`)
//! - `8..12`:  CRC32 over bytes `12..`
//! - `12..`:   body:
//!   - `name_len: u8`, UTF-8 `name`
//!   - `author_len: u8`, UTF-8 `author`
//!   - `tlv_count: u16`, repeated `tlv_count` times:
//!     - `tag: u8`, `len: u16`, `value: [u8; len]`

use alloc::string::String;
use alloc::vec::Vec;

use crate::crc::crc32;

/// File magic for Metis Theme Packs.
pub const MAGIC: &[u8; 4] = b"MTPK";
/// Current wire format version.
pub const VERSION: u16 = 1;
/// Header size in bytes.
pub const HEADER_LEN: usize = 12;
/// Hard ceiling on theme pack size.
pub const MAX_PACK_BYTES: usize = 16 * 1024;

/// TLV tags for theme pack properties.
pub mod tag {
    // ARGB8888 colors (u32 little-endian: 0xAARRGGBB)
    pub const BG_DEEP: u8 = 0x01;
    pub const BG_MID: u8 = 0x02;
    pub const BG_TOP_BAR: u8 = 0x03;
    pub const RAIL_GLASS: u8 = 0x04;
    pub const CARD_TINT: u8 = 0x05;
    pub const CARD_BG_HOVER: u8 = 0x06;
    pub const CARD_BORDER: u8 = 0x07;
    pub const DOCK_BG: u8 = 0x08;
    pub const DRAWER_BG: u8 = 0x09;
    pub const TEXT_PRIMARY: u8 = 0x0A;
    pub const TEXT_SECONDARY: u8 = 0x0B;
    pub const TEXT_MUTED: u8 = 0x0C;
    pub const ACCENT: u8 = 0x0D;
    pub const ACCENT_SOFT: u8 = 0x0E;
    pub const BG_SOLID: u8 = 0x0F;
    pub const BG_GRAD_START: u8 = 0x10;
    pub const BG_GRAD_END: u8 = 0x11;

    // Booleans (1 byte: 0 or 1)
    pub const LIGHT_MODE: u8 = 0x20;
    pub const HIGH_CONTRAST: u8 = 0x21;
    pub const CARD_GRADIENT: u8 = 0x22;

    // Strings (UTF-8)
    pub const BG_MODE: u8 = 0x30;
    pub const BG_IMAGE_NAME: u8 = 0x31;
}

/// Decoded external theme pack. Any `None` field keeps the OS built-in default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThemePack {
    pub name: String,
    pub author: String,
    pub light_mode: Option<bool>,
    pub high_contrast: Option<bool>,
    pub card_gradient: Option<bool>,
    pub bg_mode: Option<String>,
    pub bg_image_name: Option<String>,
    pub bg_deep: Option<u32>,
    pub bg_mid: Option<u32>,
    pub bg_top_bar: Option<u32>,
    pub rail_glass: Option<u32>,
    pub card_tint: Option<u32>,
    pub card_bg_hover: Option<u32>,
    pub card_border: Option<u32>,
    pub dock_bg: Option<u32>,
    pub drawer_bg: Option<u32>,
    pub text_primary: Option<u32>,
    pub text_secondary: Option<u32>,
    pub text_muted: Option<u32>,
    pub accent: Option<u32>,
    pub accent_soft: Option<u32>,
    pub bg_solid: Option<u32>,
    pub bg_grad_start: Option<u32>,
    pub bg_grad_end: Option<u32>,
}

impl ThemePack {
    /// Captures a fully resolved palette as a standalone pack ("Save as theme").
    pub fn from_resolved(name: &str, author: &str, r: &crate::theme::ResolvedTheme) -> Self {
        let image = r.bg_mode == "Image" && !r.bg_image_name.is_empty();
        Self {
            name: String::from(name),
            author: String::from(author),
            light_mode: Some(r.light_mode),
            high_contrast: Some(r.high_contrast),
            card_gradient: Some(r.card_gradient),
            bg_mode: Some(String::from(r.bg_mode.as_str())),
            bg_image_name: image.then(|| r.bg_image_name.clone()),
            bg_deep: Some(r.bg_deep),
            bg_mid: Some(r.bg_mid),
            bg_top_bar: Some(r.bg_top_bar),
            rail_glass: Some(r.rail_glass),
            card_tint: Some(r.card_tint),
            card_bg_hover: Some(r.card_bg_hover),
            card_border: Some(r.card_border),
            dock_bg: Some(r.dock_bg),
            drawer_bg: Some(r.drawer_bg),
            text_primary: Some(r.text_primary),
            text_secondary: Some(r.text_secondary),
            text_muted: Some(r.text_muted),
            accent: Some(r.accent),
            accent_soft: Some(r.accent_soft),
            bg_solid: Some(r.bg_solid),
            bg_grad_start: Some(r.bg_grad_start),
            bg_grad_end: Some(r.bg_grad_end),
        }
    }
}

/// Errors returned while decoding a `.theme` pack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemePackError {
    TooShort,
    TooLarge,
    BadMagic,
    UnsupportedVersion(u16),
    BadCrc,
    Truncated,
    InvalidUtf8,
}

/// Encodes a [`ThemePack`] into a CRC32-protected `.theme` binary blob.
pub fn encode(pack: &ThemePack) -> Vec<u8> {
    let mut tlvs = Vec::new();
    let mut count = 0u16;

    macro_rules! put_c {
        ($t:expr, $v:expr) => {
            if let Some(c) = $v {
                tlvs.push($t);
                tlvs.extend_from_slice(&4u16.to_le_bytes());
                tlvs.extend_from_slice(&c.to_le_bytes());
                count += 1;
            }
        };
    }
    macro_rules! put_b {
        ($t:expr, $v:expr) => {
            if let Some(b) = $v {
                tlvs.push($t);
                tlvs.extend_from_slice(&1u16.to_le_bytes());
                tlvs.push(u8::from(b));
                count += 1;
            }
        };
    }
    macro_rules! put_s {
        ($t:expr, $v:expr) => {
            if let Some(ref s) = $v {
                let bytes = s.as_bytes();
                let len = bytes.len().min(u16::MAX as usize);
                tlvs.push($t);
                tlvs.extend_from_slice(&(len as u16).to_le_bytes());
                tlvs.extend_from_slice(&bytes[..len]);
                count += 1;
            }
        };
    }

    put_b!(tag::LIGHT_MODE, pack.light_mode);
    put_b!(tag::HIGH_CONTRAST, pack.high_contrast);
    put_b!(tag::CARD_GRADIENT, pack.card_gradient);
    put_s!(tag::BG_MODE, pack.bg_mode);
    put_s!(tag::BG_IMAGE_NAME, pack.bg_image_name);
    put_c!(tag::BG_DEEP, pack.bg_deep);
    put_c!(tag::BG_MID, pack.bg_mid);
    put_c!(tag::BG_TOP_BAR, pack.bg_top_bar);
    put_c!(tag::RAIL_GLASS, pack.rail_glass);
    put_c!(tag::CARD_TINT, pack.card_tint);
    put_c!(tag::CARD_BG_HOVER, pack.card_bg_hover);
    put_c!(tag::CARD_BORDER, pack.card_border);
    put_c!(tag::DOCK_BG, pack.dock_bg);
    put_c!(tag::DRAWER_BG, pack.drawer_bg);
    put_c!(tag::TEXT_PRIMARY, pack.text_primary);
    put_c!(tag::TEXT_SECONDARY, pack.text_secondary);
    put_c!(tag::TEXT_MUTED, pack.text_muted);
    put_c!(tag::ACCENT, pack.accent);
    put_c!(tag::ACCENT_SOFT, pack.accent_soft);
    put_c!(tag::BG_SOLID, pack.bg_solid);
    put_c!(tag::BG_GRAD_START, pack.bg_grad_start);
    put_c!(tag::BG_GRAD_END, pack.bg_grad_end);

    let mut body = Vec::with_capacity(2 + pack.name.len() + pack.author.len() + 2 + tlvs.len());
    put_str_u8(&mut body, &pack.name);
    put_str_u8(&mut body, &pack.author);
    body.extend_from_slice(&count.to_le_bytes());
    body.extend_from_slice(&tlvs);

    let crc = crc32(&body);
    let mut out = Vec::with_capacity(HEADER_LEN + body.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&body);
    out
}

/// Decodes and CRC32-verifies a `.theme` binary blob.
pub fn decode(raw: &[u8]) -> Result<ThemePack, ThemePackError> {
    if raw.len() < HEADER_LEN {
        return Err(ThemePackError::TooShort);
    }
    if raw.len() > MAX_PACK_BYTES {
        return Err(ThemePackError::TooLarge);
    }
    if &raw[0..4] != MAGIC {
        return Err(ThemePackError::BadMagic);
    }
    let version = u16::from_le_bytes([raw[4], raw[5]]);
    if version != VERSION {
        return Err(ThemePackError::UnsupportedVersion(version));
    }
    let expected_crc = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
    let body = &raw[HEADER_LEN..];
    if crc32(body) != expected_crc {
        return Err(ThemePackError::BadCrc);
    }

    let mut off = 0usize;
    let name = take_str_u8(body, &mut off)?;
    let author = take_str_u8(body, &mut off)?;
    let count = take_u16(body, &mut off)? as usize;

    let mut pack = ThemePack {
        name,
        author,
        ..ThemePack::default()
    };

    for _ in 0..count {
        if off + 3 > body.len() {
            return Err(ThemePackError::Truncated);
        }
        let t = body[off];
        let len = u16::from_le_bytes([body[off + 1], body[off + 2]]) as usize;
        off += 3;
        if off + len > body.len() {
            return Err(ThemePackError::Truncated);
        }
        let v = &body[off..off + len];
        off += len;

        match t {
            tag::LIGHT_MODE => set_bool(&mut pack.light_mode, v),
            tag::HIGH_CONTRAST => set_bool(&mut pack.high_contrast, v),
            tag::CARD_GRADIENT => set_bool(&mut pack.card_gradient, v),
            tag::BG_MODE => pack.bg_mode = Some(parse_utf8(v)?),
            tag::BG_IMAGE_NAME => pack.bg_image_name = Some(parse_utf8(v)?),
            tag::BG_DEEP => set_u32(&mut pack.bg_deep, v),
            tag::BG_MID => set_u32(&mut pack.bg_mid, v),
            tag::BG_TOP_BAR => set_u32(&mut pack.bg_top_bar, v),
            tag::RAIL_GLASS => set_u32(&mut pack.rail_glass, v),
            tag::CARD_TINT => set_u32(&mut pack.card_tint, v),
            tag::CARD_BG_HOVER => set_u32(&mut pack.card_bg_hover, v),
            tag::CARD_BORDER => set_u32(&mut pack.card_border, v),
            tag::DOCK_BG => set_u32(&mut pack.dock_bg, v),
            tag::DRAWER_BG => set_u32(&mut pack.drawer_bg, v),
            tag::TEXT_PRIMARY => set_u32(&mut pack.text_primary, v),
            tag::TEXT_SECONDARY => set_u32(&mut pack.text_secondary, v),
            tag::TEXT_MUTED => set_u32(&mut pack.text_muted, v),
            tag::ACCENT => set_u32(&mut pack.accent, v),
            tag::ACCENT_SOFT => set_u32(&mut pack.accent_soft, v),
            tag::BG_SOLID => set_u32(&mut pack.bg_solid, v),
            tag::BG_GRAD_START => set_u32(&mut pack.bg_grad_start, v),
            tag::BG_GRAD_END => set_u32(&mut pack.bg_grad_end, v),
            // Unknown tags are ignored for forward compatibility.
            _ => {}
        }
    }

    Ok(pack)
}

fn set_bool(slot: &mut Option<bool>, v: &[u8]) {
    if v.len() == 1 {
        *slot = Some(v[0] != 0);
    }
}

fn set_u32(slot: &mut Option<u32>, v: &[u8]) {
    if v.len() == 4 {
        *slot = Some(u32::from_le_bytes([v[0], v[1], v[2], v[3]]));
    }
}

fn parse_utf8(v: &[u8]) -> Result<String, ThemePackError> {
    core::str::from_utf8(v)
        .map(String::from)
        .map_err(|_| ThemePackError::InvalidUtf8)
}

fn put_str_u8(out: &mut Vec<u8>, s: &str) {
    let bytes = if s.len() <= u8::MAX as usize {
        s.as_bytes()
    } else {
        let mut end = u8::MAX as usize;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        &s.as_bytes()[..end]
    };
    out.push(bytes.len() as u8);
    out.extend_from_slice(bytes);
}

fn take_u16(buf: &[u8], off: &mut usize) -> Result<u16, ThemePackError> {
    if *off + 2 > buf.len() {
        return Err(ThemePackError::Truncated);
    }
    let v = u16::from_le_bytes([buf[*off], buf[*off + 1]]);
    *off += 2;
    Ok(v)
}

fn take_str_u8(buf: &[u8], off: &mut usize) -> Result<String, ThemePackError> {
    if *off + 1 > buf.len() {
        return Err(ThemePackError::Truncated);
    }
    let len = buf[*off] as usize;
    *off += 1;
    if *off + len > buf.len() {
        return Err(ThemePackError::Truncated);
    }
    let slice = &buf[*off..*off + len];
    *off += len;
    parse_utf8(slice)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_theme_pack() {
        let pack = ThemePack {
            name: String::from("Solar Amber"),
            author: String::from("Metis"),
            light_mode: Some(false),
            card_gradient: Some(true),
            bg_mode: Some(String::from("Gradient")),
            accent: Some(0xFFF59E0B),
            accent_soft: Some(0x33D97706),
            bg_grad_start: Some(0xFF2B1B0E),
            bg_grad_end: Some(0xFF0C0804),
            ..ThemePack::default()
        };
        let raw = encode(&pack);
        let decoded = decode(&raw).expect("decode valid theme pack");
        assert_eq!(decoded, pack);
    }

    #[test]
    fn round_trip_market_terminal_green_palette() {
        let pack = ThemePack {
            name: String::from("Terminal Green"),
            author: String::from("Metis"),
            light_mode: Some(false),
            card_gradient: Some(false),
            bg_mode: Some(String::from("Solid")),
            bg_deep: Some(0xFF050805),
            bg_solid: Some(0xFF050805),
            card_border: Some(0xFF22FF66),
            text_primary: Some(0xFF33FF77),
            accent: Some(0xFF22FF66),
            accent_soft: Some(0x3322FF66),
            ..ThemePack::default()
        };
        let raw = encode(&pack);
        assert!(raw.len() < MAX_PACK_BYTES);
        assert_eq!(decode(&raw).expect("decode"), pack);
    }

    #[test]
    fn saved_theme_reproduces_resolved_palette() {
        use crate::theme::{resolve, resolve_pack, ov, ThemePrefs};
        let prefs = ThemePrefs {
            override_mask: ov::ACCENT,
            accent_name: String::from("Teal"),
            ..ThemePrefs::default()
        };
        let resolved = resolve(None, &prefs);
        let saved = ThemePack::from_resolved("My Teal", "Me", &resolved);
        let back = decode(&encode(&saved)).expect("decode saved theme");
        assert_eq!(resolve_pack(Some(&back)), resolved);
    }

    #[test]
    fn ignores_unknown_tlv_tags_and_rejects_bad_crc() {
        let pack = ThemePack {
            name: String::from("Nord"),
            accent: Some(0xFF88C0D0),
            ..ThemePack::default()
        };
        let mut raw = encode(&pack);

        let mut bad_crc = raw.clone();
        *bad_crc.last_mut().unwrap() ^= 0x55;
        assert_eq!(decode(&bad_crc), Err(ThemePackError::BadCrc));

        // Append an unknown tag 0xFE with 2-byte payload and update tlv_count + CRC.
        let count_off = HEADER_LEN + 1 + pack.name.len() + 1 + pack.author.len();
        let old_count = u16::from_le_bytes([raw[count_off], raw[count_off + 1]]);
        raw[count_off..count_off + 2].copy_from_slice(&(old_count + 1).to_le_bytes());
        raw.push(0xFE);
        raw.extend_from_slice(&2u16.to_le_bytes());
        raw.extend_from_slice(&[0xAA, 0xBB]);
        let new_crc = crc32(&raw[HEADER_LEN..]);
        raw[8..12].copy_from_slice(&new_crc.to_le_bytes());

        let decoded = decode(&raw).expect("unknown tag should be skipped");
        assert_eq!(decoded, pack);
    }
}
