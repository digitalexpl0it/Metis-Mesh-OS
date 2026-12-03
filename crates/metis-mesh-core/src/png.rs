//! Compact PNG decoder for map tiles (no external crates — the firmware
//! flash budget cannot carry a general image library).
//!
//! Supports: zlib/DEFLATE inflate (stored, fixed-, and dynamic-Huffman
//! blocks), all five PNG reconstruction filters, color types 0 (gray),
//! 2 (RGB), 3 (palette), 4 (gray+alpha), 6 (RGBA) at 8/16-bit, plus
//! 1/2/4-bit palette and gray. Non-interlaced only (OSM / OpenTopoMap tiles
//! are never interlaced). Output is RGB565, ready to store on SD or blit.
//!
//! Everything fails closed with a typed error and hard size caps so a
//! corrupt or hostile tile can never allocate unbounded memory.

use alloc::vec::Vec;

/// Largest tile dimension accepted (real tiles are 256×256).
const MAX_DIM: u32 = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PngError {
    BadSignature,
    Truncated,
    BadChunk(&'static str),
    Unsupported(&'static str),
    Interlaced,
    MissingPalette,
    BadFilter(u8),
    BadInflate(&'static str),
    TooLarge,
}

impl core::fmt::Display for PngError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            PngError::BadSignature => write!(f, "not a PNG"),
            PngError::Truncated => write!(f, "truncated PNG"),
            PngError::BadChunk(what) => write!(f, "bad PNG chunk: {what}"),
            PngError::Unsupported(what) => write!(f, "unsupported PNG: {what}"),
            PngError::Interlaced => write!(f, "interlaced PNG not supported"),
            PngError::MissingPalette => write!(f, "palette PNG without PLTE"),
            PngError::BadFilter(v) => write!(f, "bad PNG filter {v}"),
            PngError::BadInflate(what) => write!(f, "inflate failed: {what}"),
            PngError::TooLarge => write!(f, "PNG exceeds size caps"),
        }
    }
}

/// A decoded image: `rgb565.len() == width * height`, row-major.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PngImage {
    pub width: u32,
    pub height: u32,
    pub rgb565: Vec<u16>,
}

fn rgb565(r: u8, g: u8, b: u8) -> u16 {
    ((u16::from(r >> 3)) << 11) | ((u16::from(g >> 2)) << 5) | u16::from(b >> 3)
}

// ---------------------------------------------------------------------------
// DEFLATE (RFC 1951) + zlib (RFC 1950) inflate
// ---------------------------------------------------------------------------

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bit_buf: u32,
    bit_cnt: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0, bit_buf: 0, bit_cnt: 0 }
    }

    fn bits(&mut self, count: u32) -> Result<u32, PngError> {
        while self.bit_cnt < count {
            let byte = *self
                .data
                .get(self.pos)
                .ok_or(PngError::BadInflate("deflate stream overrun"))?;
            self.pos += 1;
            self.bit_buf |= u32::from(byte) << self.bit_cnt;
            self.bit_cnt += 8;
        }
        let v = self.bit_buf & ((1u32 << count) - 1);
        self.bit_buf >>= count;
        self.bit_cnt -= count;
        Ok(v)
    }

    fn align_byte(&mut self) {
        self.bit_buf = 0;
        self.bit_cnt = 0;
    }
}

/// Canonical Huffman decoder (puff-style counting decode).
struct Huffman {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Huffman {
        let mut counts = [0u16; 16];
        for &l in lengths {
            counts[l as usize] += 1;
        }
        counts[0] = 0;
        let mut offs = [0u16; 16];
        for i in 1..16 {
            offs[i] = offs[i - 1] + counts[i - 1];
        }
        let mut symbols = alloc::vec![0u16; lengths.iter().filter(|&&l| l > 0).count()];
        for (sym, &l) in lengths.iter().enumerate() {
            if l > 0 {
                symbols[offs[l as usize] as usize] = sym as u16;
                offs[l as usize] += 1;
            }
        }
        Huffman { counts, symbols }
    }

    fn decode(&self, br: &mut BitReader<'_>) -> Result<u16, PngError> {
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: i32 = 0;
        for len in 1..16usize {
            code |= br.bits(1)? as i32;
            let count = i32::from(self.counts[len]);
            if code - first < count {
                let idx = (index + (code - first)) as usize;
                return self
                    .symbols
                    .get(idx)
                    .copied()
                    .ok_or(PngError::BadInflate("huffman index"));
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err(PngError::BadInflate("invalid huffman code"))
    }
}

const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u32; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u32; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn inflate_block(
    br: &mut BitReader<'_>,
    lit: &Huffman,
    dist: &Huffman,
    out: &mut Vec<u8>,
    max_len: usize,
) -> Result<bool, PngError> {
    loop {
        let sym = lit.decode(br)?;
        match sym {
            0..=255 => {
                out.push(sym as u8);
                if out.len() > max_len {
                    return Err(PngError::TooLarge);
                }
            }
            256 => return Ok(true),
            257..=285 => {
                let idx = (sym - 257) as usize;
                let len = usize::from(LENGTH_BASE[idx]) + br.bits(LENGTH_EXTRA[idx])? as usize;
                let dsym = dist.decode(br)?;
                if dsym > 29 {
                    return Err(PngError::BadInflate("distance symbol"));
                }
                let d = usize::from(DIST_BASE[dsym as usize])
                    + br.bits(DIST_EXTRA[dsym as usize])? as usize;
                if d > out.len() {
                    return Err(PngError::BadInflate("distance too far"));
                }
                let start = out.len() - d;
                for i in 0..len {
                    let b = out[start + i];
                    out.push(b);
                }
                if out.len() > max_len {
                    return Err(PngError::TooLarge);
                }
            }
            _ => return Err(PngError::BadInflate("length symbol")),
        }
    }
}

fn fixed_tables() -> (Huffman, Huffman) {
    let mut lit_lengths = [0u8; 288];
    for (i, l) in lit_lengths.iter_mut().enumerate() {
        *l = match i {
            0..=143 => 8,
            144..=255 => 9,
            256..=279 => 7,
            _ => 8,
        };
    }
    let dist_lengths = [5u8; 30];
    (
        Huffman::new(&lit_lengths),
        Huffman::new(&dist_lengths),
    )
}

fn dynamic_tables(br: &mut BitReader<'_>) -> Result<(Huffman, Huffman), PngError> {
    const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
    let hlit = br.bits(5)? as usize + 257;
    let hdist = br.bits(5)? as usize + 1;
    let hclen = br.bits(4)? as usize + 4;
    if hlit > 288 || hdist > 32 {
        return Err(PngError::BadInflate("dynamic table size"));
    }
    let mut cl_lengths = [0u8; 19];
    for i in 0..hclen {
        cl_lengths[ORDER[i]] = br.bits(3)? as u8;
    }
    let cl = Huffman::new(&cl_lengths);
    let total = hlit + hdist;
    let mut lengths = alloc::vec![0u8; total];
    let mut i = 0;
    while i < total {
        let sym = cl.decode(br)?;
        match sym {
            0..=15 => {
                lengths[i] = sym as u8;
                i += 1;
            }
            16 => {
                if i == 0 {
                    return Err(PngError::BadInflate("repeat without previous"));
                }
                let prev = lengths[i - 1];
                let rep = 3 + br.bits(2)? as usize;
                for _ in 0..rep {
                    if i >= total {
                        return Err(PngError::BadInflate("repeat overrun"));
                    }
                    lengths[i] = prev;
                    i += 1;
                }
            }
            17 => {
                let rep = 3 + br.bits(3)? as usize;
                i += rep;
                if i > total {
                    return Err(PngError::BadInflate("zero repeat overrun"));
                }
            }
            18 => {
                let rep = 11 + br.bits(7)? as usize;
                i += rep;
                if i > total {
                    return Err(PngError::BadInflate("zero repeat overrun"));
                }
            }
            _ => return Err(PngError::BadInflate("code length symbol")),
        }
    }
    Ok((
        Huffman::new(&lengths[..hlit]),
        Huffman::new(&lengths[hlit..]),
    ))
}

/// Inflates a zlib stream (RFC 1950 header + DEFLATE body), capping the
/// output at `max_len` bytes.
pub fn inflate_zlib(data: &[u8], max_len: usize) -> Result<Vec<u8>, PngError> {
    if data.len() < 2 {
        return Err(PngError::Truncated);
    }
    // zlib header: CMF must be deflate with 32K window; FCHECK must validate.
    let cmf = data[0];
    let flg = data[1];
    if (cmf & 0x0F) != 8 || (u16::from(cmf) * 256 + u16::from(flg)) % 31 != 0 {
        return Err(PngError::BadInflate("zlib header"));
    }
    let mut br = BitReader::new(&data[2..]);
    let mut out: Vec<u8> = Vec::new();
    loop {
        let bfinal = br.bits(1)?;
        match br.bits(2)? {
            0 => {
                br.align_byte();
                let rest = &br.data[br.pos..];
                if rest.len() < 4 {
                    return Err(PngError::Truncated);
                }
                let len = usize::from(u16::from_le_bytes([rest[0], rest[1]]));
                let nlen = usize::from(u16::from_le_bytes([rest[2], rest[3]]));
                if len != (!nlen & 0xFFFF) {
                    return Err(PngError::BadInflate("stored length check"));
                }
                if rest.len() < 4 + len {
                    return Err(PngError::Truncated);
                }
                out.extend_from_slice(&rest[4..4 + len]);
                if out.len() > max_len {
                    return Err(PngError::TooLarge);
                }
                br.pos += 4 + len;
            }
            1 => {
                let (lit, dist) = fixed_tables();
                inflate_block(&mut br, &lit, &dist, &mut out, max_len)?;
            }
            2 => {
                let (lit, dist) = dynamic_tables(&mut br)?;
                inflate_block(&mut br, &lit, &dist, &mut out, max_len)?;
            }
            _ => return Err(PngError::BadInflate("block type")),
        }
        if bfinal == 1 {
            break;
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// PNG container
// ---------------------------------------------------------------------------

/// Decodes a PNG (map tile) into RGB565 pixels.
pub fn decode_png_rgb565(data: &[u8]) -> Result<PngImage, PngError> {
    const SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if data.len() < 8 || &data[..8] != SIG {
        return Err(PngError::BadSignature);
    }
    let mut pos = 8usize;
    let mut ihdr: Option<(u32, u32, u8, u8, u8)> = None;
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut idat: Vec<u8> = Vec::new();
    while pos + 8 <= data.len() {
        let len = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
        let ctype = &data[pos + 4..pos + 8];
        let body_start = pos + 8;
        let body_end = body_start
            .checked_add(len as usize)
            .filter(|&e| e <= data.len())
            .ok_or(PngError::Truncated)?;
        let body = &data[body_start..body_end];
        match ctype {
            b"IHDR" => {
                if body.len() < 13 {
                    return Err(PngError::BadChunk("IHDR"));
                }
                let w = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                let h = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                ihdr = Some((w, h, body[8], body[9], body[12]));
            }
            b"PLTE" => {
                if body.len() % 3 != 0 {
                    return Err(PngError::BadChunk("PLTE"));
                }
                palette = body.chunks_exact(3).map(|c| [c[0], c[1], c[2]]).collect();
            }
            b"IDAT" => idat.extend_from_slice(body),
            b"IEND" => break,
            _ => {}
        }
        pos = body_end + 4; // skip CRC (TLS + SD storage already integrity-check the tile)
    }
    let (width, height, bit_depth, color_type, interlace) =
        ihdr.ok_or(PngError::BadChunk("missing IHDR"))?;
    if width == 0 || height == 0 || width > MAX_DIM || height > MAX_DIM {
        return Err(PngError::TooLarge);
    }
    if interlace != 0 {
        return Err(PngError::Interlaced);
    }
    let channels: u32 = match color_type {
        0 => 1,
        2 => 3,
        3 => 1,
        4 => 2,
        6 => 4,
        _ => return Err(PngError::Unsupported("color type")),
    };
    let depth_ok = match color_type {
        3 => matches!(bit_depth, 1 | 2 | 4 | 8),
        0 => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
        _ => matches!(bit_depth, 8 | 16),
    };
    if !depth_ok {
        return Err(PngError::Unsupported("bit depth"));
    }
    if color_type == 3 && palette.is_empty() {
        return Err(PngError::MissingPalette);
    }

    let bits_per_px = channels * u32::from(bit_depth);
    let row_bytes = ((width * bits_per_px + 7) / 8) as usize;
    let filter_bpp = ((bits_per_px + 7) / 8).max(1) as usize;
    let expected = (row_bytes + 1) * height as usize;
    let raw = inflate_zlib(&idat, expected)?;
    if raw.len() < expected {
        return Err(PngError::Truncated);
    }

    // Unfilter.
    let mut pixels = alloc::vec![0u8; row_bytes * height as usize];
    for row in 0..height as usize {
        let filter = raw[row * (row_bytes + 1)];
        let src = &raw[row * (row_bytes + 1) + 1..row * (row_bytes + 1) + 1 + row_bytes];
        let dst_off = row * row_bytes;
        match filter {
            0 => pixels[dst_off..dst_off + row_bytes].copy_from_slice(src),
            1..=4 => {
                for i in 0..row_bytes {
                    let a = if i >= filter_bpp { pixels[dst_off + i - filter_bpp] } else { 0 };
                    let b = if row > 0 { pixels[dst_off - row_bytes + i] } else { 0 };
                    let c = if row > 0 && i >= filter_bpp {
                        pixels[dst_off - row_bytes + i - filter_bpp]
                    } else {
                        0
                    };
                    let pred = match filter {
                        1 => a,
                        2 => b,
                        3 => ((u16::from(a) + u16::from(b)) / 2) as u8,
                        _ => paeth(a, b, c),
                    };
                    pixels[dst_off + i] = src[i].wrapping_add(pred);
                }
            }
            other => return Err(PngError::BadFilter(other)),
        }
    }

    // Expand to RGB565.
    let mut out = alloc::vec![0u16; (width * height) as usize];
    for y in 0..height as usize {
        let row = &pixels[y * row_bytes..(y + 1) * row_bytes];
        for x in 0..width as usize {
            let sample = |ch: usize| -> u8 {
                sample_at(row, x, ch, bit_depth, channels as usize)
            };
            let (r, g, b) = match color_type {
                0 => {
                    let mut v = sample(0);
                    if bit_depth < 8 {
                        // Scale sub-byte gray levels to the full 0..=255 range.
                        let max = ((1u16 << bit_depth) - 1) as u8;
                        v = (u16::from(v) * 255 / u16::from(max)) as u8;
                    }
                    (v, v, v)
                }
                2 | 6 => (sample(0), sample(1), sample(2)),
                3 => {
                    let idx = sample(0) as usize;
                    let p = palette.get(idx).copied().unwrap_or([0, 0, 0]);
                    (p[0], p[1], p[2])
                }
                4 => {
                    let v = sample(0);
                    (v, v, v)
                }
                _ => unreachable!(),
            };
            out[y * width as usize + x] = rgb565(r, g, b);
        }
    }
    Ok(PngImage { width, height, rgb565: out })
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let (a, b, c) = (i32::from(a), i32::from(b), i32::from(c));
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

/// Reads one 8-bit sample (channel `ch` of pixel `x`) from an unfiltered row,
/// handling 16-bit (high byte) and sub-8-bit unpacking.
fn sample_at(row: &[u8], x: usize, ch: usize, bit_depth: u8, channels: usize) -> u8 {
    match bit_depth {
        8 => row[x * channels + ch],
        16 => row[(x * channels + ch) * 2],
        1 | 2 | 4 => {
            // Sub-byte samples only occur for single-channel (gray/palette).
            let bit_pos = x * usize::from(bit_depth);
            let byte = row[bit_pos / 8];
            let shift = 8 - bit_depth - (bit_pos % 8) as u8;
            let mask = (1u16 << bit_depth) - 1;
            let v = (u16::from(byte >> shift) & mask) as u8;
            // Scale gray to full range (palette indices must NOT be scaled).
            v
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let b = s.as_bytes();
        let mut i = 0;
        while i + 2 <= b.len() {
            let hi = char::from(b[i]).to_digit(16).unwrap() as u8;
            let lo = char::from(b[i + 1]).to_digit(16).unwrap() as u8;
            out.push((hi << 4) | lo);
            i += 2;
        }
        out
    }

    // 2x2 RGB8: [red, green] / [blue, white]
    const RGB_2X2: &str = "89504e470d0a1a0a0000000d4948445200000002000000020802000000fdd49a730000001249444154789c63f8cfc0c000c20cff8100001fee05fb0bd9688b0000000049454e44ae426082";
    // 4x1 palette (2-bit): [black, red, green, blue]
    const PAL_4X1: &str = "89504e470d0a1a0a0000000d49484452000000040000000102030000008452e75e0000000c504c5445000000ff000000ff000000ff9bc013dc0000000a49444154789c63900600001d001c8ef4f5210000000049454e44ae426082";
    // 3x2 RGB8 with Sub + Up filters: row0 (10,20,30)(40,50,60)(70,80,90), row1 (11,22,33)(44,55,66)(77,88,99)
    const FILT_3X2: &str = "89504e470d0a1a0a0000000d49484452000000030000000208020000001216f14d0000001749444154789c63e41291830026462666165636760e4e000e83012113999a260000000049454e44ae426082";

    #[test]
    fn inflate_known_answer() {
        let stream = unhex("789cf34d2dc92cf64d2dce5028c9cc495548cd4bcfcc4b0500573e07f4");
        let out = inflate_zlib(&stream, 1024).expect("inflate");
        assert_eq!(out, b"MetisMesh tile engine");
    }

    #[test]
    fn decodes_rgb_tile() {
        let img = decode_png_rgb565(&unhex(RGB_2X2)).expect("decode");
        assert_eq!((img.width, img.height), (2, 2));
        assert_eq!(img.rgb565, alloc::vec![0xF800, 0x07E0, 0x001F, 0xFFFF]);
    }

    #[test]
    fn decodes_palette_tile() {
        let img = decode_png_rgb565(&unhex(PAL_4X1)).expect("decode");
        assert_eq!((img.width, img.height), (4, 1));
        assert_eq!(img.rgb565, alloc::vec![0x0000, 0xF800, 0x07E0, 0x001F]);
    }

    #[test]
    fn decodes_filtered_rows() {
        let img = decode_png_rgb565(&unhex(FILT_3X2)).expect("decode");
        assert_eq!((img.width, img.height), (3, 2));
        assert_eq!(img.rgb565[0], 0x08A3); // (10,20,30)
        assert_eq!(img.rgb565[3], 0x08A4); // (11,22,33)
        assert_eq!(img.rgb565[5], rgb565(77, 88, 99));
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(decode_png_rgb565(b"not a png at all"), Err(PngError::BadSignature));
        assert_eq!(decode_png_rgb565(&unhex(RGB_2X2)[..20]), Err(PngError::Truncated));
    }
}
