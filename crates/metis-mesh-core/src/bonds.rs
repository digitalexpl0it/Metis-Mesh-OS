//! Serialization of BLE bonding records (LTK, peer identity, IRK) for flash persistence.
//!
//! The firmware stores the blob through `flash_kv`, which already provides CRC and power-cut
//! safe writes. This module only defines the byte layout so it can be unit tested on the host.
//!
//! Layout (version 1):
//! `[MAGIC, VERSION, count]` followed by `count` records of [`RECORD_LEN`] bytes each:
//! `flags (1) | peer address (6, LSB first as stored by the stack) | LTK (16, LE) | IRK (16, LE)`.
//! `flags` bit 0 = random address, bit 1 = IRK present, bit 2 = authenticated (MITM-protected).

use alloc::vec::Vec;

/// First byte of every encoded bond blob.
pub const MAGIC: u8 = 0xB0;
/// Current layout version.
pub const VERSION: u8 = 1;
/// Header length in bytes (magic, version, count).
pub const HEADER_LEN: usize = 3;
/// Length of one encoded record.
pub const RECORD_LEN: usize = 1 + 6 + 16 + 16;
/// Maximum number of bonds kept (matches the BLE host's bond table size).
pub const MAX_BONDS: usize = 4;

const FLAG_RANDOM_ADDR: u8 = 0b001;
const FLAG_HAS_IRK: u8 = 0b010;
const FLAG_AUTHENTICATED: u8 = 0b100;

/// One bonded peer, in a stack-agnostic form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BondRecord {
    /// `true` for a random (LE random) peer address, `false` for a public one.
    pub random_addr: bool,
    /// Peer identity address bytes (least significant byte first, as the stack stores them).
    pub addr: [u8; 6],
    /// Long-term key.
    pub ltk: u128,
    /// Identity resolving key, if the peer distributed one.
    pub irk: Option<u128>,
    /// Whether the pairing was authenticated (passkey / MITM protected).
    pub authenticated: bool,
}

/// Errors when decoding a stored bond blob.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BondError {
    /// Blob is shorter than its header or record count claims.
    Truncated,
    /// Magic byte does not match.
    BadMagic,
    /// Layout version is newer than this firmware understands.
    UnsupportedVersion(u8),
    /// More records than [`MAX_BONDS`].
    TooMany(usize),
}

/// Encodes up to [`MAX_BONDS`] records. Extra records are dropped (oldest first is the caller's
/// responsibility; the firmware keeps the newest bonds at the front of the list).
pub fn encode_bonds(records: &[BondRecord]) -> Vec<u8> {
    let count = records.len().min(MAX_BONDS);
    let mut out = Vec::with_capacity(HEADER_LEN + count * RECORD_LEN);
    out.extend_from_slice(&[MAGIC, VERSION, count as u8]);
    for rec in &records[..count] {
        let mut flags = 0u8;
        if rec.random_addr {
            flags |= FLAG_RANDOM_ADDR;
        }
        if rec.irk.is_some() {
            flags |= FLAG_HAS_IRK;
        }
        if rec.authenticated {
            flags |= FLAG_AUTHENTICATED;
        }
        out.push(flags);
        out.extend_from_slice(&rec.addr);
        out.extend_from_slice(&rec.ltk.to_le_bytes());
        out.extend_from_slice(&rec.irk.unwrap_or(0).to_le_bytes());
    }
    out
}

/// Decodes a blob produced by [`encode_bonds`].
pub fn decode_bonds(data: &[u8]) -> Result<Vec<BondRecord>, BondError> {
    if data.len() < HEADER_LEN {
        return Err(BondError::Truncated);
    }
    if data[0] != MAGIC {
        return Err(BondError::BadMagic);
    }
    if data[1] != VERSION {
        return Err(BondError::UnsupportedVersion(data[1]));
    }
    let count = usize::from(data[2]);
    if count > MAX_BONDS {
        return Err(BondError::TooMany(count));
    }
    if data.len() < HEADER_LEN + count * RECORD_LEN {
        return Err(BondError::Truncated);
    }
    let mut out = Vec::with_capacity(count);
    for chunk in data[HEADER_LEN..HEADER_LEN + count * RECORD_LEN].chunks_exact(RECORD_LEN) {
        let flags = chunk[0];
        let mut addr = [0u8; 6];
        addr.copy_from_slice(&chunk[1..7]);
        let mut ltk_bytes = [0u8; 16];
        ltk_bytes.copy_from_slice(&chunk[7..23]);
        let mut irk_bytes = [0u8; 16];
        irk_bytes.copy_from_slice(&chunk[23..39]);
        out.push(BondRecord {
            random_addr: flags & FLAG_RANDOM_ADDR != 0,
            addr,
            ltk: u128::from_le_bytes(ltk_bytes),
            irk: (flags & FLAG_HAS_IRK != 0).then(|| u128::from_le_bytes(irk_bytes)),
            authenticated: flags & FLAG_AUTHENTICATED != 0,
        });
    }
    Ok(out)
}

/// Decodes a blob read from flash. A blank slot (no bonds ever saved, so the slot is empty) is
/// a normal state and yields no bonds; any non-empty blob goes through the strict
/// [`decode_bonds`] so real corruption is still reported.
pub fn decode_stored(data: &[u8]) -> Result<Vec<BondRecord>, BondError> {
    if data.is_empty() {
        return Ok(Vec::new());
    }
    decode_bonds(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(n: u8) -> BondRecord {
        BondRecord {
            random_addr: n % 2 == 0,
            addr: [n, 2, 3, 4, 5, 6],
            ltk: 0x0102_0304_0506_0708_090A_0B0C_0D0E_0F00 + u128::from(n),
            irk: if n % 3 == 0 { None } else { Some(0xFFEE_DDCC_BBAA_9988_7766_5544_3322_1100 + u128::from(n)) },
            authenticated: n % 2 == 1,
        }
    }

    #[test]
    fn round_trip_preserves_every_field() {
        let records = [sample(1), sample(2), sample(3)];
        let blob = encode_bonds(&records);
        assert_eq!(blob.len(), HEADER_LEN + 3 * RECORD_LEN);
        assert_eq!(decode_bonds(&blob).unwrap(), records.to_vec());
    }

    #[test]
    fn empty_list_round_trips() {
        let blob = encode_bonds(&[]);
        assert_eq!(blob, alloc::vec![MAGIC, VERSION, 0]);
        assert!(decode_bonds(&blob).unwrap().is_empty());
    }

    #[test]
    fn excess_records_are_capped_on_encode() {
        let many: Vec<BondRecord> = (0..10).map(sample).collect();
        let decoded = decode_bonds(&encode_bonds(&many)).unwrap();
        assert_eq!(decoded.len(), MAX_BONDS);
        assert_eq!(decoded[0], many[0]);
    }

    #[test]
    fn corrupt_headers_are_rejected() {
        assert_eq!(decode_bonds(&[]), Err(BondError::Truncated));
        assert_eq!(decode_bonds(&[0x00, VERSION, 0]), Err(BondError::BadMagic));
        assert_eq!(decode_bonds(&[MAGIC, 9, 0]), Err(BondError::UnsupportedVersion(9)));
        assert_eq!(decode_bonds(&[MAGIC, VERSION, 5]), Err(BondError::TooMany(5)));
        let mut blob = encode_bonds(&[sample(1)]);
        blob.truncate(blob.len() - 1);
        assert_eq!(decode_bonds(&blob), Err(BondError::Truncated));
    }

    #[test]
    fn blank_slot_is_empty_not_corrupt() {
        assert_eq!(decode_stored(&[]), Ok(Vec::new()));
        let blob = encode_bonds(&[sample(7)]);
        assert_eq!(decode_stored(&blob).unwrap(), alloc::vec![sample(7)]);
        assert_eq!(decode_stored(&[0x00, VERSION, 0]), Err(BondError::BadMagic));
        assert_eq!(decode_stored(&[MAGIC]), Err(BondError::Truncated));
    }
}
