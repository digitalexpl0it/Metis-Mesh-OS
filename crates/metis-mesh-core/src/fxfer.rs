//! BLE chunked file-transfer wire framing (`perm::BLE_XFER`, API v2.3).
//!
//! Distinct from Contact Exchange (`transfer.rs` / `MMXC`). Frames use magic
//! `MMXF` with a CRC32 trailer. Control messages ride the Control GATT char;
//! chunk payloads ride the Data char as `[seq u16 LE | bytes]`.

use alloc::string::String;
use alloc::vec::Vec;

use crate::crc::crc32;
use sha2::{Digest, Sha256};

/// Frame magic ("MetisMesh Xfer File").
pub const FXFER_MAGIC: [u8; 4] = *b"MMXF";
pub const FXFER_VERSION: u8 = 1;

pub const FXFER_TYPE_OFFER: u8 = 1;
pub const FXFER_TYPE_ACK: u8 = 2;
pub const FXFER_TYPE_NACK: u8 = 3;
pub const FXFER_TYPE_DONE: u8 = 4;
pub const FXFER_TYPE_CANCEL: u8 = 5;

pub const FXFER_NACK_DECLINED: u8 = 1;
pub const FXFER_NACK_BUSY: u8 = 2;
pub const FXFER_NACK_BAD: u8 = 3;
pub const FXFER_NACK_NOSD: u8 = 4;
pub const FXFER_NACK_TOO_LARGE: u8 = 5;
pub const FXFER_NACK_IO: u8 = 6;

/// Max basename length in an Offer.
pub const FXFER_MAX_NAME: usize = 32;
/// Max file size (256 KiB).
pub const FXFER_MAX_FILE: u32 = 256 * 1024;
/// Payload bytes per Data characteristic write (fits typical ATT MTU − overhead).
pub const FXFER_CHUNK_PAYLOAD: usize = 200;
/// Largest control frame we accept.
pub const FXFER_MAX_CTRL: usize = 4 + 1 + 1 + 2 + 1 + FXFER_MAX_NAME + 4 + 32 + 2 + 4;
/// Largest data frame: seq(2) + payload.
pub const FXFER_MAX_DATA: usize = 2 + FXFER_CHUNK_PAYLOAD;

/// Session state codes exposed via `FXFER_STATE`.
pub const STATE_IDLE: i32 = 0;
pub const STATE_SCANNING: i32 = 1;
pub const STATE_OFFERING: i32 = 2;
pub const STATE_SENDING: i32 = 3;
pub const STATE_RECV_PENDING: i32 = 4;
pub const STATE_RECEIVING: i32 = 5;
pub const STATE_DONE: i32 = 6;
pub const STATE_ERROR: i32 = 7;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FxferOffer {
    pub name: String,
    pub size: u32,
    pub sha256: [u8; 32],
    pub chunk_size: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FxferCtrl {
    Offer(FxferOffer),
    Ack { next_seq: u16 },
    Nack { reason: u8 },
    Done { ok: bool },
    Cancel { reason: u8 },
}

fn push_header(out: &mut Vec<u8>, typ: u8, payload_len: u16) {
    out.extend_from_slice(&FXFER_MAGIC);
    out.push(FXFER_VERSION);
    out.push(typ);
    out.extend_from_slice(&payload_len.to_le_bytes());
}

fn finalize_crc(out: &mut Vec<u8>) {
    let crc = crc32(out);
    out.extend_from_slice(&crc.to_le_bytes());
}

/// Encode a control frame (magic..payload + CRC32).
pub fn encode_ctrl(msg: &FxferCtrl) -> Vec<u8> {
    let mut payload = Vec::new();
    let typ = match msg {
        FxferCtrl::Offer(o) => {
            let name = truncate_name(o.name.as_str());
            payload.push(name.len() as u8);
            payload.extend_from_slice(name.as_bytes());
            payload.extend_from_slice(&o.size.to_le_bytes());
            payload.extend_from_slice(&o.sha256);
            payload.extend_from_slice(&o.chunk_size.to_le_bytes());
            FXFER_TYPE_OFFER
        }
        FxferCtrl::Ack { next_seq } => {
            payload.extend_from_slice(&next_seq.to_le_bytes());
            FXFER_TYPE_ACK
        }
        FxferCtrl::Nack { reason } => {
            payload.push(*reason);
            FXFER_TYPE_NACK
        }
        FxferCtrl::Done { ok } => {
            payload.push(u8::from(*ok));
            FXFER_TYPE_DONE
        }
        FxferCtrl::Cancel { reason } => {
            payload.push(*reason);
            FXFER_TYPE_CANCEL
        }
    };
    let mut out = Vec::with_capacity(12 + payload.len());
    push_header(&mut out, typ, payload.len() as u16);
    out.extend_from_slice(&payload);
    finalize_crc(&mut out);
    out
}

/// Decode a control frame. `None` on bad magic/version/CRC/length.
pub fn decode_ctrl(bytes: &[u8]) -> Option<FxferCtrl> {
    if bytes.len() < 4 + 1 + 1 + 2 + 4 || bytes.len() > FXFER_MAX_CTRL {
        return None;
    }
    if bytes[..4] != FXFER_MAGIC || bytes[4] != FXFER_VERSION {
        return None;
    }
    let typ = bytes[5];
    let plen = u16::from_le_bytes([bytes[6], bytes[7]]) as usize;
    if bytes.len() != 8 + plen + 4 {
        return None;
    }
    let body = &bytes[..8 + plen];
    let want = u32::from_le_bytes([
        bytes[8 + plen],
        bytes[9 + plen],
        bytes[10 + plen],
        bytes[11 + plen],
    ]);
    if crc32(body) != want {
        return None;
    }
    let p = &bytes[8..8 + plen];
    match typ {
        FXFER_TYPE_OFFER => {
            if p.is_empty() {
                return None;
            }
            let nlen = p[0] as usize;
            if nlen == 0 || nlen > FXFER_MAX_NAME || p.len() < 1 + nlen + 4 + 32 + 2 {
                return None;
            }
            let name = String::from(core::str::from_utf8(&p[1..1 + nlen]).ok()?);
            let mut o = 1 + nlen;
            let size = u32::from_le_bytes(p[o..o + 4].try_into().ok()?);
            o += 4;
            let mut sha256 = [0u8; 32];
            sha256.copy_from_slice(&p[o..o + 32]);
            o += 32;
            let chunk_size = u16::from_le_bytes(p[o..o + 2].try_into().ok()?);
            if size == 0 || size > FXFER_MAX_FILE || chunk_size == 0 {
                return None;
            }
            Some(FxferCtrl::Offer(FxferOffer {
                name,
                size,
                sha256,
                chunk_size,
            }))
        }
        FXFER_TYPE_ACK => {
            if p.len() < 2 {
                return None;
            }
            Some(FxferCtrl::Ack {
                next_seq: u16::from_le_bytes([p[0], p[1]]),
            })
        }
        FXFER_TYPE_NACK => {
            if p.is_empty() {
                return None;
            }
            Some(FxferCtrl::Nack { reason: p[0] })
        }
        FXFER_TYPE_DONE => {
            if p.is_empty() {
                return None;
            }
            Some(FxferCtrl::Done { ok: p[0] != 0 })
        }
        FXFER_TYPE_CANCEL => {
            if p.is_empty() {
                return None;
            }
            Some(FxferCtrl::Cancel { reason: p[0] })
        }
        _ => None,
    }
}

/// Encode a Data characteristic payload: `seq u16 LE` + bytes.
pub fn encode_chunk(seq: u16, data: &[u8]) -> Option<Vec<u8>> {
    if data.len() > FXFER_CHUNK_PAYLOAD {
        return None;
    }
    let mut out = Vec::with_capacity(2 + data.len());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(data);
    Some(out)
}

/// Decode a Data characteristic payload.
pub fn decode_chunk(bytes: &[u8]) -> Option<(u16, &[u8])> {
    if bytes.len() < 2 || bytes.len() > FXFER_MAX_DATA {
        return None;
    }
    let seq = u16::from_le_bytes([bytes[0], bytes[1]]);
    Some((seq, &bytes[2..]))
}

/// SHA-256 of file bytes (offer / verify).
pub fn file_sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

/// Sanitize a relative path under the app `xfer/` tree.
///
/// Accepts `foo.bin` or `xfer/foo.bin`; rejects `..`, absolute paths, and empty.
/// Returns the basename-only relative path used under `APPS_DATA/<id>/xfer/`.
pub fn sanitize_xfer_relpath(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t.starts_with('/') || t.contains('\\') {
        return None;
    }
    let stripped = t
        .strip_prefix("xfer/")
        .or_else(|| t.strip_prefix("./xfer/"))
        .unwrap_or(t);
    if stripped.is_empty() || stripped.contains('/') || stripped.contains("..") {
        return None;
    }
    // FAT-ish basename: printable ASCII, no control chars.
    if stripped.len() > FXFER_MAX_NAME
        || !stripped
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b'/' && b != b'\\' && b != b':')
    {
        return None;
    }
    Some(String::from(stripped))
}

fn truncate_name(name: &str) -> &str {
    if name.len() <= FXFER_MAX_NAME {
        return name;
    }
    let mut end = FXFER_MAX_NAME;
    while end > 0 && !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offer_round_trip() {
        let offer = FxferOffer {
            name: String::from("notes.txt"),
            size: 1234,
            sha256: [0xAB; 32],
            chunk_size: FXFER_CHUNK_PAYLOAD as u16,
        };
        let enc = encode_ctrl(&FxferCtrl::Offer(offer.clone()));
        assert!(enc.len() <= FXFER_MAX_CTRL);
        match decode_ctrl(&enc).unwrap() {
            FxferCtrl::Offer(o) => assert_eq!(o, offer),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn ack_nack_done_cancel() {
        for msg in [
            FxferCtrl::Ack { next_seq: 7 },
            FxferCtrl::Nack {
                reason: FXFER_NACK_DECLINED,
            },
            FxferCtrl::Done { ok: true },
            FxferCtrl::Cancel { reason: 9 },
        ] {
            let enc = encode_ctrl(&msg);
            assert_eq!(decode_ctrl(&enc).unwrap(), msg);
        }
    }

    #[test]
    fn chunk_round_trip() {
        let enc = encode_chunk(3, b"hello").unwrap();
        let (seq, data) = decode_chunk(&enc).unwrap();
        assert_eq!(seq, 3);
        assert_eq!(data, b"hello");
    }

    #[test]
    fn bad_crc_rejected() {
        let mut enc = encode_ctrl(&FxferCtrl::Ack { next_seq: 1 });
        let last = enc.len() - 1;
        enc[last] ^= 0xFF;
        assert!(decode_ctrl(&enc).is_none());
    }

    #[test]
    fn path_sandbox() {
        assert_eq!(
            sanitize_xfer_relpath("notes.txt").as_deref(),
            Some("notes.txt")
        );
        assert_eq!(
            sanitize_xfer_relpath("xfer/notes.txt").as_deref(),
            Some("notes.txt")
        );
        assert!(sanitize_xfer_relpath("../etc/passwd").is_none());
        assert!(sanitize_xfer_relpath("/abs").is_none());
        assert!(sanitize_xfer_relpath("a/b").is_none());
        assert!(sanitize_xfer_relpath("").is_none());
    }

    #[test]
    fn sha256_known() {
        // empty SHA-256
        assert_eq!(
            file_sha256(b""),
            [
                0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f,
                0xb9, 0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b,
                0x78, 0x52, 0xb8, 0x55
            ]
        );
    }
}
