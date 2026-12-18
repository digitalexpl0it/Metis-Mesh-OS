//! MeshCore peer-link helpers shared by companion dispatch and firmware TX/RX:
//! DM plaintext layout, expected-ACK hash, PATH return framing, and send timeouts.
//!
//! Layouts follow MeshCore `BaseChatMesh::composeMsgPacket`, `onPeerDataRecv`,
//! `Mesh::createPathReturn` and `MyMesh::calc{Flood,Direct}TimeoutMillisFor`.

use alloc::vec::Vec;
use sha2::{Digest, Sha256};

use crate::meshcore::{RadioConfig, MAX_PATH_LEN, MESHCORE_SYNC_WORD};

/// `ContactInfo::out_path_len` sentinel: no known route, send Flood.
pub const OUT_PATH_UNKNOWN: u8 = 0xFF;
/// MeshCore `MAX_TEXT_LEN` for one DM / CLI text.
pub const MAX_TEXT_LEN: usize = 160;
/// Plain DM (expects an ACK).
pub const TXT_TYPE_PLAIN: u8 = 0;
/// CLI reply text from a repeater (no ACK).
pub const TXT_TYPE_CLI_DATA: u8 = 1;
/// Signed plain DM (room servers; 4-byte sender prefix precedes the text).
pub const TXT_TYPE_SIGNED_PLAIN: u8 = 2;
/// CLI command to a repeater (no ACK).
pub const TXT_TYPE_CLI_COMMAND: u8 = 3;

/// `REQ_TYPE_GET_TELEMETRY_DATA` (path discovery is a Flood telemetry request).
pub const REQ_TYPE_GET_TELEMETRY_DATA: u8 = 0x03;
/// Inverse permission mask asking only for base telemetry.
pub const TELEM_PERM_BASE: u8 = 0x01;

const SEND_TIMEOUT_BASE_MILLIS: u32 = 500;
const FLOOD_SEND_TIMEOUT_FACTOR: u32 = 16;
const DIRECT_SEND_PERHOP_FACTOR: u32 = 6;
const DIRECT_SEND_PERHOP_EXTRA_MILLIS: u32 = 250;

/// Path payload byte length for an encoded MeshCore `path_len` byte
/// (bits 6..8 = hash size − 1, bits 0..6 = hop count). `None` for unknown/invalid.
pub fn path_byte_len(encoded: u8) -> Option<usize> {
    if encoded == OUT_PATH_UNKNOWN {
        return None;
    }
    let mode = encoded >> 6;
    if mode == 3 {
        return None;
    }
    let len = usize::from(encoded & 0x3F) * (usize::from(mode) + 1);
    (len <= MAX_PATH_LEN).then_some(len)
}

/// Hash size in bytes (`1..=3`) encoded in a `path_len` byte.
pub fn path_hash_size(encoded: u8) -> u8 {
    ((encoded >> 6) & 0x03).min(2) + 1
}

/// Encodes `path` (whole hops of `hash_size` bytes) as a MeshCore `path_len` byte.
pub fn encode_path_len(path_bytes: usize, hash_size: u8) -> Option<u8> {
    let size = usize::from(hash_size.clamp(1, 3));
    if path_bytes % size != 0 || path_bytes > MAX_PATH_LEN {
        return None;
    }
    let hops = path_bytes / size;
    (hops <= 0x3F).then(|| (((size - 1) as u8) << 6) | hops as u8)
}

/// DM / CLI plaintext: `timestamp | (txt_type << 2) | (attempt & 3) | text` with the
/// extended attempt hidden after a NUL when `attempt > 3`. Returns `(bytes, ack_len)`
/// where `ack_len` covers `timestamp..text` (the expected-ACK hash input).
pub fn dm_plaintext(timestamp: u32, txt_type: u8, attempt: u8, text: &[u8]) -> (Vec<u8>, usize) {
    let mut out = Vec::with_capacity(7 + text.len());
    out.extend_from_slice(&timestamp.to_le_bytes());
    out.push(((txt_type & 0x3F) << 2) | (attempt & 0x03));
    out.extend_from_slice(text);
    let ack_len = out.len();
    if attempt > 3 {
        out.push(0);
        out.push(attempt);
    }
    (out, ack_len)
}

/// Truncated SHA-256 the recipient echoes back as its ACK: `sha256(msg ‖ pubkey)[..4]` (LE u32).
pub fn expected_ack(msg: &[u8], pubkey: &[u8; 32]) -> u32 {
    let mut h = Sha256::new();
    h.update(msg);
    h.update(pubkey);
    let d = h.finalize();
    u32::from_le_bytes([d[0], d[1], d[2], d[3]])
}

/// Text bytes of a phone `SEND_TXT_MSG` (C-string semantics: stops at the first NUL).
pub fn c_text(raw: &[u8]) -> &[u8] {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    &raw[..end]
}

/// Parsed decrypted `TxtMsg` plaintext (zero padding stripped).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DmPlain<'a> {
    pub timestamp: u32,
    pub txt_type: u8,
    pub attempt: u8,
    /// Signed-plain sender prefix (`txt_type == 2`), else empty.
    pub extra: &'a [u8],
    pub text: &'a [u8],
    /// Bytes covered by the ACK hash (`timestamp..text` incl. signed prefix).
    pub ack_input: &'a [u8],
}

/// Splits a decrypted DM plaintext. `None` when too short.
pub fn parse_dm_plain(data: &[u8]) -> Option<DmPlain<'_>> {
    if data.len() < 5 {
        return None;
    }
    let flags = data[4];
    let txt_type = flags >> 2;
    let text_ofs = if txt_type == TXT_TYPE_SIGNED_PLAIN { 9 } else { 5 };
    if data.len() < text_ofs {
        return None;
    }
    let rest = &data[text_ofs..];
    let text_len = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
    let mut attempt = flags & 0x03;
    // Extended attempt byte sits right after the terminating NUL.
    if let Some(&ext) = rest.get(text_len + 1) {
        if ext > 3 {
            attempt = ext;
        }
    }
    Some(DmPlain {
        timestamp: u32::from_le_bytes([data[0], data[1], data[2], data[3]]),
        txt_type,
        attempt,
        extra: &data[5..text_ofs],
        text: &rest[..text_len],
        ack_input: &data[..text_ofs + text_len],
    })
}

/// PATH return plaintext: `path_len | path | extra_type | extra` (or a random filler).
pub fn path_return_plain(path_len: u8, path: &[u8], extra_type: Option<u8>, extra: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + path.len() + extra.len().max(4));
    out.push(path_len);
    out.extend_from_slice(path);
    match extra_type {
        Some(t) => {
            out.push(t);
            out.extend_from_slice(extra);
        }
        None => {
            out.push(0xFF);
            out.extend_from_slice(extra);
        }
    }
    out
}

/// Decoded PATH return.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathReturn<'a> {
    /// Encoded `path_len` byte (hash size bits + hop count).
    pub path_len: u8,
    pub path: &'a [u8],
    /// Low nibble payload type of the piggy-backed extra (`0x0F` = filler).
    pub extra_type: u8,
    pub extra: &'a [u8],
}

pub fn parse_path_return(plain: &[u8]) -> Option<PathReturn<'_>> {
    let path_len = *plain.first()?;
    let n = path_byte_len(path_len)?;
    let path = plain.get(1..1 + n)?;
    let extra_type = plain.get(1 + n).map(|t| t & 0x0F).unwrap_or(0x0F);
    let extra = plain.get(2 + n..).unwrap_or(&[]);
    Some(PathReturn {
        path_len,
        path,
        extra_type,
        extra,
    })
}

/// LoRa wire size of a peer datagram (`header | path_len | path | dest | src | mac | cipher`).
pub fn datagram_wire_len(plain_len: usize, path_bytes: usize) -> usize {
    2 + path_bytes + 2 + crate::mesh_crypto::CIPHER_MAC_LEN + plain_len.max(1).div_ceil(16) * 16
}

/// MeshCore companion send timeout for one packet of `airtime_ms` over `out_path_len`.
pub fn est_timeout_ms(airtime_ms: u32, out_path_len: u8) -> u32 {
    if out_path_len == OUT_PATH_UNKNOWN {
        SEND_TIMEOUT_BASE_MILLIS.saturating_add(FLOOD_SEND_TIMEOUT_FACTOR.saturating_mul(airtime_ms))
    } else {
        let hops = u32::from(out_path_len & 0x3F);
        let per_hop = airtime_ms
            .saturating_mul(DIRECT_SEND_PERHOP_FACTOR)
            .saturating_add(DIRECT_SEND_PERHOP_EXTRA_MILLIS);
        SEND_TIMEOUT_BASE_MILLIS.saturating_add(per_hop.saturating_mul(hops + 1))
    }
}

/// Radio model the companion snapshot reports (bandwidth field carries Hz).
pub fn snapshot_radio(freq_khz: u32, bw_hz: u32, sf: u8, cr: u8) -> RadioConfig {
    RadioConfig {
        freq_hz: freq_khz.saturating_mul(1000),
        bw_hz,
        sf,
        cr,
        tx_dbm: 0,
        preamble_len: 16,
        sync_word: MESHCORE_SYNC_WORD,
    }
}

/// Cayenne LPP voltage record for self telemetry (`channel | 116 | u16 BE 0.01 V`).
pub fn lpp_self_voltage(millivolts: u16) -> [u8; 4] {
    let v = (millivolts / 10).to_be_bytes();
    [1, 116, v[0], v[1]]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_len_encoding_roundtrips() {
        assert_eq!(path_byte_len(OUT_PATH_UNKNOWN), None);
        assert_eq!(path_byte_len(0), Some(0));
        assert_eq!(path_byte_len(0x03), Some(3));
        assert_eq!(path_byte_len(0x42), Some(4));
        assert_eq!(path_byte_len(0xC1), None);
        assert_eq!(encode_path_len(4, 2), Some(0x42));
        assert_eq!(encode_path_len(3, 2), None);
        assert_eq!(path_hash_size(0x42), 2);
    }

    #[test]
    fn ack_hash_covers_text_and_sender_key() {
        let key = [0x42u8; 32];
        let (plain, ack_len) = dm_plaintext(0x2A, TXT_TYPE_PLAIN, 1, b"dm-hi");
        assert_eq!(ack_len, 10);
        assert_eq!(&plain[..5], &[0x2A, 0, 0, 0, 1]);
        let a = expected_ack(&plain[..ack_len], &key);
        let mut h = Sha256::new();
        h.update([0x2A, 0, 0, 0, 1]);
        h.update(b"dm-hi");
        h.update(key);
        let d = h.finalize();
        assert_eq!(a, u32::from_le_bytes([d[0], d[1], d[2], d[3]]));
        assert_ne!(a, expected_ack(&plain[..ack_len], &[0x43; 32]));
    }

    #[test]
    fn extended_attempt_is_hidden_after_nul_and_parsed_back() {
        let (plain, ack_len) = dm_plaintext(7, TXT_TYPE_PLAIN, 5, b"yo");
        assert_eq!(&plain[ack_len..], &[0, 5]);
        let mut padded = plain.clone();
        padded.resize(16, 0);
        let p = parse_dm_plain(&padded).expect("parse");
        assert_eq!(p.text, b"yo");
        assert_eq!(p.attempt, 5);
        assert_eq!(p.ack_input, &plain[..ack_len]);
    }

    #[test]
    fn signed_plain_exposes_sender_prefix() {
        let mut data = alloc::vec![1, 0, 0, 0, TXT_TYPE_SIGNED_PLAIN << 2, 9, 8, 7, 6];
        data.extend_from_slice(b"room\0\0\0");
        let p = parse_dm_plain(&data).expect("parse");
        assert_eq!(p.extra, &[9, 8, 7, 6]);
        assert_eq!(p.text, b"room");
    }

    #[test]
    fn path_return_roundtrip() {
        let plain = path_return_plain(0x02, &[0xA1, 0xB2], Some(3), &[1, 2, 3, 4, 5, 6]);
        let mut padded = plain.clone();
        padded.resize(16, 0);
        let p = parse_path_return(&padded).expect("parse");
        assert_eq!(p.path_len, 2);
        assert_eq!(p.path, &[0xA1, 0xB2]);
        assert_eq!(p.extra_type, 3);
        assert_eq!(&p.extra[..6], &[1, 2, 3, 4, 5, 6]);
        assert!(parse_path_return(&[0x05, 1]).is_none());
    }

    #[test]
    fn timeouts_match_meshcore_factors() {
        assert_eq!(est_timeout_ms(100, OUT_PATH_UNKNOWN), 500 + 1600);
        assert_eq!(est_timeout_ms(100, 0), 500 + 850);
        assert_eq!(est_timeout_ms(100, 2), 500 + 850 * 3);
        assert_eq!(datagram_wire_len(10, 0), 2 + 2 + 2 + 16);
        assert_eq!(datagram_wire_len(17, 3), 2 + 3 + 2 + 2 + 32);
    }
}
