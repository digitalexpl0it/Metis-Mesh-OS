//! Parser and lookup engine for WADAMESH-compatible `emoji.pack` (`WMEP` v1) files.
//!
//! Layout (little-endian, matches `scripts/build/gen-emoji-pack.py` in `ALLFATHER-BV/wadamesh`):
//! - Header (32 bytes):
//!   - `0..4`:   magic `b"WMEP"`
//!   - `4..6`:   `version: u16` (`1`)
//!   - `6..8`:   `px: u16` (glyph width & height in pixels, typically `16`)
//!   - `8..12`:  `glyph_count: u32`
//!   - `12..16`: `index_count: u32`
//!   - `16..20`: `items_off: u32`
//!   - `20..24`: `items_len: u32`
//!   - `24..28`: `blob_off: u32`
//!   - `28..32`: `blob_len: u32`
//! - Index (`32 .. 32 + index_count * 12`), sorted ascending by `cp`:
//!   - `cp: u32` (Unicode scalar, or `FLAG_KEY_BASE + ...` for regional-indicator / tag flags)
//!   - `blob_offset: u32` (byte offset inside the blob section, or `0xFFFFFFFF` for joiner/skip)
//!   - `cat: u8`, `pad: [u8; 3]`
//! - Picker items (`items_off .. items_off + items_len`):
//!   - `count: u16`, followed by `count` entries of `[cat: u8, len: u8, utf8[len]]`
//! - Pixel blobs (`blob_off .. blob_off + blob_len`):
//!   - `px * px * 3` bytes per glyph in LVGL `RGB565A8` format:
//!     `px * px` little-endian `u16` RGB565 pixels followed by `px * px` `u8` alpha bytes.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

pub const MAGIC: &[u8; 4] = b"WMEP";
pub const VERSION: u16 = 1;
pub const HEADER_LEN: usize = 32;
pub const INDEX_ENTRY_LEN: usize = 12;
pub const ZERO_OFF: u32 = 0xFFFF_FFFF;
pub const MAX_PACK_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_INDEX_ENTRIES: usize = 8192;
pub const MAX_PICKER_ITEMS: usize = 4096;

pub const RI_FIRST: u32 = 0x1F1E6;
pub const RI_LAST: u32 = 0x1F1FF;
pub const FLAG_KEY_BASE: u32 = 0xF0000;
pub const RI_FLAG_KEY_COUNT: u32 = 26 * 26;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmojiPackError {
    TooShort,
    TooLarge,
    BadMagic,
    UnsupportedVersion(u16),
    BadDimensions(u16),
    OutOfBounds,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerItem {
    pub category: u8,
    pub utf8: String,
    pub key: u32,
}

/// Loaded WADAMESH `emoji.pack` backed by a single contiguous heap allocation
/// (lives in the T-Deck's 8 MB PSRAM).
pub struct EmojiPack {
    data: Vec<u8>,
    px: u16,
    glyph_count: u32,
    index_count: usize,
    items_off: usize,
    items_len: usize,
    blob_off: usize,
    blob_len: usize,
}

impl EmojiPack {
    /// Validates and wraps a raw `emoji.pack` buffer loaded from microSD.
    pub fn from_bytes(data: Vec<u8>) -> Result<Self, EmojiPackError> {
        if data.len() < HEADER_LEN {
            return Err(EmojiPackError::TooShort);
        }
        if data.len() > MAX_PACK_BYTES {
            return Err(EmojiPackError::TooLarge);
        }
        if &data[0..4] != MAGIC {
            return Err(EmojiPackError::BadMagic);
        }
        let version = read_u16(&data, 4);
        if version != VERSION {
            return Err(EmojiPackError::UnsupportedVersion(version));
        }
        let px = read_u16(&data, 6);
        if !(8..=32).contains(&px) {
            return Err(EmojiPackError::BadDimensions(px));
        }
        let glyph_count = read_u32(&data, 8);
        let index_count = read_u32(&data, 12) as usize;
        let items_off = read_u32(&data, 16) as usize;
        let items_len = read_u32(&data, 20) as usize;
        let blob_off = read_u32(&data, 24) as usize;
        let blob_len = read_u32(&data, 28) as usize;

        if index_count > MAX_INDEX_ENTRIES {
            return Err(EmojiPackError::OutOfBounds);
        }
        let index_end = HEADER_LEN
            .checked_add(index_count.saturating_mul(INDEX_ENTRY_LEN))
            .ok_or(EmojiPackError::OutOfBounds)?;
        let items_end = items_off
            .checked_add(items_len)
            .ok_or(EmojiPackError::OutOfBounds)?;
        let blob_end = blob_off
            .checked_add(blob_len)
            .ok_or(EmojiPackError::OutOfBounds)?;

        if index_end > data.len() || items_end > data.len() || blob_end > data.len() {
            return Err(EmojiPackError::OutOfBounds);
        }

        Ok(Self {
            data,
            px,
            glyph_count,
            index_count,
            items_off,
            items_len,
            blob_off,
            blob_len,
        })
    }

    pub fn px(&self) -> u16 {
        self.px
    }

    pub fn glyph_count(&self) -> u32 {
        self.glyph_count
    }

    pub fn byte_len(&self) -> usize {
        self.data.len()
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }

    /// Binary-searches the sorted index for `key` and returns the byte offset inside `blobs`.
    pub fn lookup_blob_offset(&self, key: u32) -> Option<usize> {
        let mut lo = 0usize;
        let mut hi = self.index_count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let entry_off = HEADER_LEN + mid * INDEX_ENTRY_LEN;
            let cp = read_u32(&self.data, entry_off);
            if cp < key {
                lo = mid + 1;
            } else if cp > key {
                hi = mid;
            } else {
                let blob_rel = read_u32(&self.data, entry_off + 4);
                if blob_rel == ZERO_OFF {
                    return None;
                }
                return Some(blob_rel as usize);
            }
        }
        None
    }

    /// Decodes a glyph's `RGB565A8` blob into tightly packed `RGBA8888` bytes (`px * px * 4`).
    pub fn decode_rgba8(&self, key: u32) -> Option<(u16, Vec<u8>)> {
        let rel = self.lookup_blob_offset(key)?;
        let px = self.px as usize;
        let pixels = px * px;
        let blob_size = pixels * 3;
        if rel.checked_add(blob_size)? > self.blob_len {
            return None;
        }
        let start = self.blob_off + rel;
        let blob = &self.data[start..start + blob_size];

        // WADAMESH `emoji.pack` stores interleaved `[rgb565_lo, rgb565_hi, alpha]` per pixel.
        let mut out = vec![0u8; pixels * 4];
        for i in 0..pixels {
            let p = i * 3;
            let c = u16::from_le_bytes([blob[p], blob[p + 1]]);
            let r5 = ((c >> 11) & 0x1F) as u8;
            let g6 = ((c >> 5) & 0x3F) as u8;
            let b5 = (c & 0x1F) as u8;
            out[i * 4] = (r5 << 3) | (r5 >> 2);
            out[i * 4 + 1] = (g6 << 2) | (g6 >> 4);
            out[i * 4 + 2] = (b5 << 3) | (b5 >> 2);
            out[i * 4 + 3] = blob[p + 2];
        }
        Some((self.px, out))
    }

    /// Parses picker items for a given category (or all categories if `filter_cat` is `None`),
    /// capped at `limit` entries to keep UI models fast on embedded hardware.
    pub fn picker_items(&self, filter_cat: Option<u8>, limit: usize) -> Vec<PickerItem> {
        let mut out = Vec::new();
        if self.items_len < 2 {
            return out;
        }
        let count = (read_u16(&self.data, self.items_off) as usize).min(MAX_PICKER_ITEMS);
        let mut pos = self.items_off + 2;
        let end = self.items_off + self.items_len;

        for _ in 0..count {
            if pos + 2 > end {
                break;
            }
            let cat = self.data[pos];
            let len = self.data[pos + 1] as usize;
            pos += 2;
            if pos + len > end {
                break;
            }
            if filter_cat.map_or(true, |wanted| wanted == cat) {
                if let Ok(s) = core::str::from_utf8(&self.data[pos..pos + len]) {
                    if let Some(key) = lead_key_for_str(s) {
                        out.push(PickerItem {
                            category: cat,
                            utf8: String::from(s),
                            key,
                        });
                        if out.len() >= limit {
                            break;
                        }
                    }
                }
            }
            pos += len;
        }
        out
    }
}

/// Computes the WADAMESH `emoji.pack` lookup key for a regional-indicator flag pair.
pub fn flag_pair_key(first: u32, second: u32) -> Option<u32> {
    if (RI_FIRST..=RI_LAST).contains(&first) && (RI_FIRST..=RI_LAST).contains(&second) {
        Some(FLAG_KEY_BASE + (first - RI_FIRST) * 26 + (second - RI_FIRST))
    } else {
        None
    }
}

/// Computes the primary lookup key for an emoji UTF-8 string (e.g. a picker item).
pub fn lead_key_for_str(s: &str) -> Option<u32> {
    let mut chars = s.chars();
    let first = chars.next()? as u32;
    if (RI_FIRST..=RI_LAST).contains(&first) {
        if let Some(second) = chars.next() {
            if let Some(fk) = flag_pair_key(first, second as u32) {
                return Some(fk);
            }
        }
    }
    Some(first)
}

#[inline]
fn read_u16(data: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([data[off], data[off + 1]])
}

#[inline]
fn read_u32(data: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_test_pack(px: u16, cp: u32, cat: u8, utf8: &str, rgb565: u16, alpha: u8) -> Vec<u8> {
        let pixels = (px as usize) * (px as usize);
        let mut blob = Vec::with_capacity(pixels * 3);
        let le = rgb565.to_le_bytes();
        for _ in 0..pixels {
            blob.push(le[0]);
            blob.push(le[1]);
            blob.push(alpha);
        }

        let mut index = Vec::new();
        index.extend_from_slice(&cp.to_le_bytes());
        index.extend_from_slice(&0u32.to_le_bytes());
        index.push(cat);
        index.extend_from_slice(&[0, 0, 0]);

        let mut items = Vec::new();
        items.extend_from_slice(&1u16.to_le_bytes());
        items.push(cat);
        items.push(utf8.len() as u8);
        items.extend_from_slice(utf8.as_bytes());

        let items_off = (HEADER_LEN + index.len()) as u32;
        let blob_off = items_off + items.len() as u32;

        let mut pack = Vec::new();
        pack.extend_from_slice(MAGIC);
        pack.extend_from_slice(&VERSION.to_le_bytes());
        pack.extend_from_slice(&px.to_le_bytes());
        pack.extend_from_slice(&1u32.to_le_bytes());
        pack.extend_from_slice(&1u32.to_le_bytes());
        pack.extend_from_slice(&items_off.to_le_bytes());
        pack.extend_from_slice(&(items.len() as u32).to_le_bytes());
        pack.extend_from_slice(&blob_off.to_le_bytes());
        pack.extend_from_slice(&(blob.len() as u32).to_le_bytes());
        pack.extend_from_slice(&index);
        pack.extend_from_slice(&items);
        pack.extend_from_slice(&blob);
        pack
    }

    #[test]
    fn parses_header_lookup_and_decodes_rgb565a8() {
        // Pure red in RGB565 = 0xF800, alpha = 200
        let raw = build_test_pack(16, 0x1F44D, 1, "👍", 0xF800, 200);
        let pack = EmojiPack::from_bytes(raw).expect("valid pack");
        assert_eq!(pack.px(), 16);
        assert_eq!(pack.glyph_count(), 1);
        assert_eq!(pack.lookup_blob_offset(0x1F44D), Some(0));
        assert_eq!(pack.lookup_blob_offset(0x1F600), None);

        let (px, rgba) = pack.decode_rgba8(0x1F44D).expect("decoded");
        assert_eq!(px, 16);
        assert_eq!(rgba.len(), 16 * 16 * 4);
        assert_eq!(&rgba[0..4], &[255, 0, 0, 200]);

        let items = pack.picker_items(Some(1), 16);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].utf8, "👍");
        assert_eq!(items[0].key, 0x1F44D);
    }

    #[test]
    fn rejects_bad_magic_and_short_buffer() {
        assert_eq!(EmojiPack::from_bytes(vec![0; 10]).err(), Some(EmojiPackError::TooShort));
        let mut bad = vec![0u8; 64];
        bad[0..4].copy_from_slice(b"NOPE");
        assert_eq!(EmojiPack::from_bytes(bad).err(), Some(EmojiPackError::BadMagic));
    }

    #[test]
    fn computes_flag_pair_key_matching_wadamesh() {
        // US flag: U+1F1FA U+1F1F8
        let key = lead_key_for_str("🇺🇸").unwrap();
        assert_eq!(key, FLAG_KEY_BASE + 20 * 26 + 18);
    }
}
