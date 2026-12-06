//! BLE contact-transfer wire envelope (Transfer app, T-Deck <-> T-Deck).
//!
//! A sender writes one envelope to the receiver's Xfer Contact characteristic.
//! The envelope wraps the existing [`StoredContact`] record codec in a small
//! header with a CRC32 so foreign, truncated, or corrupted writes fail closed
//! instead of creating garbage contacts:
//!
//! ```text
//! [ "MMXC" | version=2 | nonce[8] | payload_len u16 LE | record bytes | crc32 u32 LE ]
//! ```
//!
//! The CRC covers everything before it (magic through record bytes).
//! The 8-byte session nonce binds a mutual return-leg to the outbound
//! exchange so a third party cannot auto-inject a card during the listen window.
//! Received contacts are sanitized on decode: claim/favorite state and RF
//! metadata from the sender never cross devices; the receiver marks the
//! contact `saved` itself after the user confirms.

use alloc::vec::Vec;

use crate::crc::crc32;
use crate::records::{decode_stored_contact, encode_stored_contact, StoredContact};

/// Envelope magic ("MetisMesh Xfer Contact").
pub const XFER_MAGIC: [u8; 4] = *b"MMXC";
/// Current envelope version (v2 adds an 8-byte session nonce).
pub const XFER_VERSION: u8 = 2;
/// Session nonce length (binding outbound exchange to return-leg auto-save).
pub const XFER_NONCE_LEN: usize = 8;
/// Header bytes before the record: magic (4) + version (1) + nonce (8) + len (2).
const HEADER_LEN: usize = 4 + 1 + XFER_NONCE_LEN + 2;
/// Trailing CRC32 length.
const CRC_LEN: usize = 4;
/// Largest record we accept (a stored contact is ~60–110 B; generous headroom,
/// while keeping the whole envelope inside one 251-byte ATT write).
pub const MAX_RECORD_LEN: usize = 232;
/// Largest complete envelope on the wire.
pub const MAX_ENVELOPE_LEN: usize = HEADER_LEN + MAX_RECORD_LEN + CRC_LEN;

/// Receiver decision values carried by the Xfer Status characteristic.
pub const XFER_STATUS_PENDING: u8 = 0;
/// Receiver accepted and saved the contact.
pub const XFER_STATUS_ACCEPTED: u8 = 1;
/// Receiver declined (or never decided within the timeout).
pub const XFER_STATUS_DECLINED: u8 = 2;

/// Encodes one contact as a transfer envelope ready for a single GATT write.
///
/// `session_nonce` is an 8-byte TRNG value shared across the outbound card and
/// the peer's return card so auto-save can refuse unbound injections.
pub fn encode_contact_envelope(contact: &StoredContact, session_nonce: &[u8; 8]) -> Vec<u8> {
    let record = encode_stored_contact(contact);
    let mut out = Vec::with_capacity(HEADER_LEN + record.len() + CRC_LEN);
    out.extend_from_slice(&XFER_MAGIC);
    out.push(XFER_VERSION);
    out.extend_from_slice(session_nonce);
    out.extend_from_slice(&(record.len() as u16).to_le_bytes());
    out.extend_from_slice(&record);
    let crc = crc32(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

/// Decodes and validates an envelope, returning a sanitized `saved` contact and
/// the session nonce. `None` on bad magic/version, length mismatch, CRC failure,
/// or a record that does not decode — callers treat that as an automatic decline.
pub fn decode_contact_envelope(bytes: &[u8]) -> Option<(StoredContact, [u8; 8])> {
    if bytes.len() < HEADER_LEN + CRC_LEN || bytes.len() > MAX_ENVELOPE_LEN {
        return None;
    }
    if bytes[..4] != XFER_MAGIC || bytes[4] != XFER_VERSION {
        return None;
    }
    let mut nonce = [0u8; 8];
    nonce.copy_from_slice(&bytes[5..13]);
    let record_len = usize::from(u16::from_le_bytes([bytes[13], bytes[14]]));
    if record_len == 0 || record_len > MAX_RECORD_LEN {
        return None;
    }
    if bytes.len() != HEADER_LEN + record_len + CRC_LEN {
        return None;
    }
    let (body, crc_bytes) = bytes.split_at(HEADER_LEN + record_len);
    let expected = u32::from_le_bytes([crc_bytes[0], crc_bytes[1], crc_bytes[2], crc_bytes[3]]);
    if crc32(body) != expected {
        return None;
    }
    let mut contact = decode_stored_contact(&body[HEADER_LEN..]).ok()?;
    if contact.deleted {
        return None;
    }
    // Nothing about the sender's local state crosses devices.
    contact.claimed = false;
    contact.favorite = false;
    contact.saved = true;
    contact.rssi_dbm = 0;
    contact.snr_x10 = 0;
    contact.hops = 0;
    contact.last_seen_ts = 0;
    Some((contact, nonce))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    fn sample() -> StoredContact {
        StoredContact {
            public_key: [0xAB; 32],
            name: "Ridge Repeater ✓".to_string(),
            role: 1,
            favorite: true,
            saved: false,
            claimed: true,
            deleted: false,
            rssi_dbm: -61,
            snr_x10: 92,
            hops: 2,
            last_seen_ts: 12345,
            location_e6: Some((38_752_100, -121_288_000)),
        }
    }

    #[test]
    fn envelope_round_trips_and_sanitizes() {
        let nonce = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        let wire = encode_contact_envelope(&sample(), &nonce);
        assert!(wire.len() <= MAX_ENVELOPE_LEN);
        let (back, got_nonce) = decode_contact_envelope(&wire).expect("valid envelope");
        assert_eq!(got_nonce, nonce);
        assert_eq!(back.public_key, [0xAB; 32]);
        assert_eq!(back.name, "Ridge Repeater ✓");
        assert_eq!(back.role, 1);
        assert_eq!(back.location_e6, Some((38_752_100, -121_288_000)));
        // Sender-local state is stripped; receiver owns the saved flag.
        assert!(!back.claimed && !back.favorite && back.saved && !back.deleted);
        assert_eq!((back.rssi_dbm, back.snr_x10, back.hops), (0, 0, 0));
    }

    #[test]
    fn tampered_or_truncated_envelopes_are_rejected() {
        let nonce = [9u8; 8];
        let wire = encode_contact_envelope(&sample(), &nonce);
        // Flip a record bit.
        let mut bad = wire.clone();
        bad[HEADER_LEN] ^= 0x01;
        assert!(decode_contact_envelope(&bad).is_none());
        // Flip a CRC bit.
        let mut bad_crc = wire.clone();
        let last = bad_crc.len() - 1;
        bad_crc[last] ^= 0x80;
        assert!(decode_contact_envelope(&bad_crc).is_none());
        // Truncations and trailing garbage.
        assert!(decode_contact_envelope(&wire[..wire.len() - 1]).is_none());
        assert!(decode_contact_envelope(&wire[..4]).is_none());
        let mut long = wire.clone();
        long.push(0);
        assert!(decode_contact_envelope(&long).is_none());
        // Bad magic / version.
        let mut bad_magic = wire.clone();
        bad_magic[0] = b'X';
        assert!(decode_contact_envelope(&bad_magic).is_none());
        let mut bad_ver = wire.clone();
        bad_ver[4] = XFER_VERSION + 1;
        assert!(decode_contact_envelope(&bad_ver).is_none());
        // Legacy v1 envelopes are rejected (nonce binding is mandatory).
        let mut v1 = wire.clone();
        v1[4] = 1;
        assert!(decode_contact_envelope(&v1).is_none());
    }

    #[test]
    fn empty_and_foreign_payloads_are_rejected() {
        assert!(decode_contact_envelope(&[]).is_none());
        assert!(decode_contact_envelope(b"hello world, not an envelope").is_none());
    }
}
