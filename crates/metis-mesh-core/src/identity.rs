//! Persistent Ed25519 node identity (`no_std` + `alloc`).
//!
//! Each T-Deck generates a 32-byte Ed25519 seed once on first boot and stores it in a
//! CRC-checked `MMID` record in internal flash (`kv` partition). The public key is the
//! node's MeshCore identity; its first byte is the 1-byte hop hash used in routing paths.
//!
//! ```text
//! magic "MMID" (4) | version u8 (1) | seed [u8; 32] | crc32 LE (4)  => 41 bytes
//! ```

use alloc::string::String;
use ed25519_compact::{KeyPair, PublicKey, Seed, Signature};

use crate::crc::crc32;

pub const IDENTITY_MAGIC: [u8; 4] = *b"MMID";
pub const IDENTITY_VERSION: u8 = 1;
pub const IDENTITY_RECORD_LEN: usize = 4 + 1 + 32 + 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityError {
    BadLength,
    BadMagic,
    BadCrc,
    TooNew(u8),
}

/// Device's MeshCore Ed25519 identity.
pub struct NodeIdentity {
    seed: [u8; 32],
    keypair: KeyPair,
}

impl NodeIdentity {
    /// Derives the Ed25519 keypair from a 32-byte random seed.
    pub fn from_seed(seed: [u8; 32]) -> Self {
        let keypair = KeyPair::from_seed(Seed::new(seed));
        Self { seed, keypair }
    }

    /// 32-byte Ed25519 public key.
    pub fn public_key_bytes(&self) -> [u8; 32] {
        *self.keypair.pk
    }

    /// First byte of the public key, used by MeshCore for 1-byte path hashes.
    pub fn short_prefix(&self) -> u8 {
        self.keypair.pk[0]
    }

    /// Full 64-character uppercase hex public key.
    pub fn public_key_hex(&self) -> String {
        bytes_to_hex_upper(&self.public_key_bytes())
    }

    /// First 16 bytes (32 uppercase hex chars) for compact UI display.
    pub fn public_key_short_hex(&self) -> String {
        bytes_to_hex_upper(&self.public_key_bytes()[..16])
    }

    /// Signs a message with the node's Ed25519 private key.
    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        let sig = self.keypair.sk.sign(message, None);
        let mut out = [0u8; 64];
        out.copy_from_slice(sig.as_ref());
        out
    }

    /// Raw Ed25519 seed (needed for claim-password key derivation).
    pub fn seed_bytes(&self) -> [u8; 32] {
        self.seed
    }

    /// MeshCore peer ECDH shared secret with `peer_public_key`.
    pub fn calc_shared_secret(
        &self,
        peer_public_key: &[u8; 32],
    ) -> Result<[u8; 32], crate::mesh_crypto::MeshCryptoError> {
        crate::mesh_crypto::calc_shared_secret(&self.keypair.sk, peer_public_key)
    }

    /// Verifies an Ed25519 signature from another node.
    pub fn verify(public_key: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
        let Ok(pk) = PublicKey::from_slice(public_key) else {
            return false;
        };
        let Ok(sig) = Signature::from_slice(signature) else {
            return false;
        };
        pk.verify(message, &sig).is_ok()
    }

    /// Serialises the identity seed into a self-checking 41-byte `MMID` record.
    pub fn encode(&self) -> [u8; IDENTITY_RECORD_LEN] {
        let mut out = [0u8; IDENTITY_RECORD_LEN];
        out[0..4].copy_from_slice(&IDENTITY_MAGIC);
        out[4] = IDENTITY_VERSION;
        out[5..37].copy_from_slice(&self.seed);
        let crc = crc32(&out[..37]);
        out[37..41].copy_from_slice(&crc.to_le_bytes());
        out
    }

    /// Parses and checks an `MMID` record from flash.
    pub fn decode(bytes: &[u8]) -> Result<Self, IdentityError> {
        if bytes.len() != IDENTITY_RECORD_LEN {
            return Err(IdentityError::BadLength);
        }
        if bytes[0..4] != IDENTITY_MAGIC {
            return Err(IdentityError::BadMagic);
        }
        let stored_crc = u32::from_le_bytes([bytes[37], bytes[38], bytes[39], bytes[40]]);
        if crc32(&bytes[..37]) != stored_crc {
            return Err(IdentityError::BadCrc);
        }
        let version = bytes[4];
        if version > IDENTITY_VERSION {
            return Err(IdentityError::TooNew(version));
        }
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&bytes[5..37]);
        Ok(Self::from_seed(seed))
    }
}

/// Formats bytes as uppercase hex without pulling in `core::fmt` formatting tables.
pub fn bytes_to_hex_upper(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_round_trip_and_sign_verify() {
        let id = NodeIdentity::from_seed([0x42; 32]);
        let rec = id.encode();
        let restored = NodeIdentity::decode(&rec).expect("valid record");
        assert_eq!(id.public_key_bytes(), restored.public_key_bytes());
        assert_eq!(id.public_key_hex().len(), 64);
        assert_eq!(id.public_key_short_hex().len(), 32);

        let msg = b"meshcore-test-advert";
        let sig = restored.sign(msg);
        assert!(NodeIdentity::verify(&id.public_key_bytes(), msg, &sig));
        assert!(!NodeIdentity::verify(&id.public_key_bytes(), b"tampered", &sig));
    }

    #[test]
    fn corrupt_crc_or_bad_magic_is_rejected() {
        let id = NodeIdentity::from_seed([0x11; 32]);
        let mut rec = id.encode();
        rec[10] ^= 0xFF;
        assert_eq!(NodeIdentity::decode(&rec).err(), Some(IdentityError::BadCrc));

        let mut bad_magic = id.encode();
        bad_magic[0] = b'X';
        assert_eq!(
            NodeIdentity::decode(&bad_magic).err(),
            Some(IdentityError::BadMagic)
        );
    }
}
