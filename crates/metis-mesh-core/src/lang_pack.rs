//! External Language Pack (`.lpk`) codec for Metis Mesh OS.
//!
//! Language packs live in `/flash/LANG/` (internal LittleFS) with `/sd/LANG/` fallback on
//! microSD. English remains built-in as the zero-dependency fallback; any key missing from a
//! loaded pack automatically keeps its English default, and unknown keys are ignored so older
//! packs keep working across OS upgrades.
//!
//! Binary layout (`MLPK` v1, little-endian):
//! - `0..4`:   magic `b"MLPK"`
//! - `4..6`:   format version (`1`)
//! - `6..8`:   flags (`0`)
//! - `8..12`:  CRC32 over bytes `12..`
//! - `12..`:   body:
//!   - `code_len: u8`, UTF-8 `code` (e.g. `"es"`)
//!   - `name_len: u8`, UTF-8 `name` (e.g. `"Español"`)
//!   - `count: u16`, repeated `count` times:
//!     - `key_len: u8`, UTF-8 `key`
//!     - `val_len: u16`, UTF-8 `value`

use alloc::string::String;
use alloc::vec::Vec;

use crate::crc::crc32;

/// File magic for Metis Language Packs.
pub const MAGIC: &[u8; 4] = b"MLPK";
/// Current wire format version.
pub const VERSION: u16 = 1;
/// Header size in bytes (`magic` + `version` + `flags` + `crc32`).
pub const HEADER_LEN: usize = 12;
/// Hard ceiling on pack size so a malformed file can never exhaust RAM.
pub const MAX_PACK_BYTES: usize = 64 * 1024;

/// A single key/value translation entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LangEntry {
    pub key: String,
    pub value: String,
}

/// Decoded external language pack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LangPack {
    /// Short BCP-47 / ISO-639 code (e.g. `"es"`, `"de"`, `"fr"`).
    pub code: String,
    /// Human-readable display name (e.g. `"Español"`).
    pub name: String,
    /// Key-value translation entries.
    pub entries: Vec<LangEntry>,
}

impl LangPack {
    /// Looks up a translation value by key.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|e| e.key == key)
            .map(|e| e.value.as_str())
    }
}

/// Errors returned while decoding a `.lpk` language pack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LangPackError {
    TooShort,
    TooLarge,
    BadMagic,
    UnsupportedVersion(u16),
    BadCrc,
    Truncated,
    InvalidUtf8,
}

/// Encodes a [`LangPack`] into a CRC32-protected `.lpk` binary blob.
pub fn encode(pack: &LangPack) -> Vec<u8> {
    let mut body = Vec::new();
    put_str_u8(&mut body, &pack.code);
    put_str_u8(&mut body, &pack.name);

    let count = pack.entries.len().min(u16::MAX as usize);
    body.extend_from_slice(&(count as u16).to_le_bytes());
    for entry in pack.entries.iter().take(count) {
        put_str_u8(&mut body, &entry.key);
        put_str_u16(&mut body, &entry.value);
    }

    let crc = crc32(&body);
    let mut out = Vec::with_capacity(HEADER_LEN + body.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&body);
    out
}

/// Decodes and CRC32-verifies a `.lpk` binary blob.
pub fn decode(raw: &[u8]) -> Result<LangPack, LangPackError> {
    if raw.len() < HEADER_LEN {
        return Err(LangPackError::TooShort);
    }
    if raw.len() > MAX_PACK_BYTES {
        return Err(LangPackError::TooLarge);
    }
    if &raw[0..4] != MAGIC {
        return Err(LangPackError::BadMagic);
    }
    let version = u16::from_le_bytes([raw[4], raw[5]]);
    if version != VERSION {
        return Err(LangPackError::UnsupportedVersion(version));
    }
    let expected_crc = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
    let body = &raw[HEADER_LEN..];
    if crc32(body) != expected_crc {
        return Err(LangPackError::BadCrc);
    }

    let mut off = 0usize;
    let code = take_str_u8(body, &mut off)?;
    let name = take_str_u8(body, &mut off)?;
    let count = take_u16(body, &mut off)? as usize;

    let mut entries = Vec::with_capacity(count.min(256));
    for _ in 0..count {
        let key = take_str_u8(body, &mut off)?;
        let value = take_str_u16(body, &mut off)?;
        entries.push(LangEntry { key, value });
    }

    Ok(LangPack {
        code,
        name,
        entries,
    })
}

fn put_str_u8(out: &mut Vec<u8>, s: &str) {
    let bytes = truncate_utf8(s, u8::MAX as usize);
    out.push(bytes.len() as u8);
    out.extend_from_slice(bytes);
}

fn put_str_u16(out: &mut Vec<u8>, s: &str) {
    let bytes = truncate_utf8(s, u16::MAX as usize);
    out.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &[u8] {
    if s.len() <= max_bytes {
        return s.as_bytes();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s.as_bytes()[..end]
}

fn take_u16(buf: &[u8], off: &mut usize) -> Result<u16, LangPackError> {
    if *off + 2 > buf.len() {
        return Err(LangPackError::Truncated);
    }
    let v = u16::from_le_bytes([buf[*off], buf[*off + 1]]);
    *off += 2;
    Ok(v)
}

fn take_str_u8(buf: &[u8], off: &mut usize) -> Result<String, LangPackError> {
    if *off + 1 > buf.len() {
        return Err(LangPackError::Truncated);
    }
    let len = buf[*off] as usize;
    *off += 1;
    take_utf8(buf, off, len)
}

fn take_str_u16(buf: &[u8], off: &mut usize) -> Result<String, LangPackError> {
    let len = take_u16(buf, off)? as usize;
    take_utf8(buf, off, len)
}

fn take_utf8(buf: &[u8], off: &mut usize, len: usize) -> Result<String, LangPackError> {
    if *off + len > buf.len() {
        return Err(LangPackError::Truncated);
    }
    let slice = &buf[*off..*off + len];
    *off += len;
    core::str::from_utf8(slice)
        .map(String::from)
        .map_err(|_| LangPackError::InvalidUtf8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn round_trip_pack() {
        let pack = LangPack {
            code: String::from("es"),
            name: String::from("Español"),
            entries: vec![
                LangEntry {
                    key: String::from("settings"),
                    value: String::from("Ajustes"),
                },
                LangEntry {
                    key: String::from("chats"),
                    value: String::from("Mensajes"),
                },
            ],
        };
        let encoded = encode(&pack);
        let decoded = decode(&encoded).expect("decode valid pack");
        assert_eq!(decoded, pack);
        assert_eq!(decoded.get("settings"), Some("Ajustes"));
        assert_eq!(decoded.get("missing"), None);
    }

    #[test]
    fn rejects_bad_magic_version_crc_and_truncation() {
        let pack = LangPack {
            code: String::from("de"),
            name: String::from("Deutsch"),
            entries: vec![LangEntry {
                key: String::from("map"),
                value: String::from("Karte"),
            }],
        };
        let mut raw = encode(&pack);

        assert_eq!(decode(&raw[..4]), Err(LangPackError::TooShort));

        let mut bad_magic = raw.clone();
        bad_magic[0] = b'X';
        assert_eq!(decode(&bad_magic), Err(LangPackError::BadMagic));

        let mut bad_ver = raw.clone();
        bad_ver[4] = 99;
        assert_eq!(decode(&bad_ver), Err(LangPackError::UnsupportedVersion(99)));

        let mut bad_crc = raw.clone();
        *bad_crc.last_mut().unwrap() ^= 0xFF;
        assert_eq!(decode(&bad_crc), Err(LangPackError::BadCrc));

        // Truncated body with recomputed CRC
        raw.pop();
        let new_crc = crc32(&raw[HEADER_LEN..]);
        raw[8..12].copy_from_slice(&new_crc.to_le_bytes());
        assert_eq!(decode(&raw), Err(LangPackError::Truncated));
    }
}
