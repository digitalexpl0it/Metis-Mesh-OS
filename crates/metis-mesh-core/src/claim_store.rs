//! Encrypted admin-password table for claimed repeaters (internal flash DualSlot blob).
//!
//! Blob layout:
//! ```text
//! magic "MMCT" | version u8 | count u16 LE | entries…
//! entry: pubkey[32] | nonce[12] | ct_len u16 LE | ciphertext[ct_len]
//! ```
//! Per-entry ciphertext is ChaCha20-Poly1305 with AAD = magic|ver|pubkey and
//! key = SHA256("metis-claim-v1" || identity_seed).

use alloc::string::String;
use alloc::vec::Vec;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use sha2::{Digest, Sha256};

pub const CLAIMS_MAGIC: [u8; 4] = *b"MMCT";
pub const CLAIMS_VERSION: u8 = 1;
pub const CLAIM_NONCE_LEN: usize = 12;
const CLAIM_KEY_DOMAIN: &[u8] = b"metis-claim-v1";

#[derive(Clone, PartialEq, Eq)]
pub struct ClaimEntry {
    pub pubkey: [u8; 32],
    pub password: String,
}

impl core::fmt::Debug for ClaimEntry {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ClaimEntry")
            .field("pubkey", &self.pubkey)
            .field("password", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimStoreError {
    Truncated,
    BadMagic,
    UnsupportedVersion(u8),
    Crypto,
    TooMany,
}

fn derive_key(identity_seed: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(CLAIM_KEY_DOMAIN);
    h.update(identity_seed);
    h.finalize().into()
}

fn encrypt_password(
    identity_seed: &[u8; 32],
    pubkey: &[u8; 32],
    password: &str,
    nonce: &[u8; CLAIM_NONCE_LEN],
) -> Result<Vec<u8>, ClaimStoreError> {
    let key_bytes = derive_key(identity_seed);
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key_bytes));
    let mut aad = Vec::with_capacity(4 + 1 + 32);
    aad.extend_from_slice(&CLAIMS_MAGIC);
    aad.push(CLAIMS_VERSION);
    aad.extend_from_slice(pubkey);
    cipher
        .encrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: password.as_bytes(),
                aad: &aad,
            },
        )
        .map_err(|_| ClaimStoreError::Crypto)
}

fn decrypt_password(
    identity_seed: &[u8; 32],
    pubkey: &[u8; 32],
    nonce: &[u8; CLAIM_NONCE_LEN],
    ct: &[u8],
) -> Result<String, ClaimStoreError> {
    let key_bytes = derive_key(identity_seed);
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key_bytes));
    let mut aad = Vec::with_capacity(4 + 1 + 32);
    aad.extend_from_slice(&CLAIMS_MAGIC);
    aad.push(CLAIMS_VERSION);
    aad.extend_from_slice(pubkey);
    let pt = cipher
        .decrypt(
            Nonce::from_slice(nonce),
            Payload { msg: ct, aad: &aad },
        )
        .map_err(|_| ClaimStoreError::Crypto)?;
    Ok(String::from_utf8_lossy(&pt).into_owned())
}

fn entry_nonce(pubkey: &[u8; 32], salt: u8) -> [u8; CLAIM_NONCE_LEN] {
    let mut h = Sha256::new();
    h.update(b"metis-claim-nonce");
    h.update(pubkey);
    h.update([salt]);
    let dig = h.finalize();
    let mut n = [0u8; CLAIM_NONCE_LEN];
    n.copy_from_slice(&dig[..CLAIM_NONCE_LEN]);
    n
}

/// Encodes the full claims table for DualSlot persistence.
///
/// `nonce_salt` diversifies ChaCha nonces (firmware should bump on each save).
pub fn encode_claims_blob(
    identity_seed: &[u8; 32],
    entries: &[ClaimEntry],
    nonce_salt: u8,
) -> Result<Vec<u8>, ClaimStoreError> {
    if entries.len() > u16::MAX as usize {
        return Err(ClaimStoreError::TooMany);
    }
    let mut out = Vec::with_capacity(7 + entries.len() * 64);
    out.extend_from_slice(&CLAIMS_MAGIC);
    out.push(CLAIMS_VERSION);
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    for e in entries {
        let nonce = entry_nonce(&e.pubkey, nonce_salt);
        let ct = encrypt_password(identity_seed, &e.pubkey, &e.password, &nonce)?;
        out.extend_from_slice(&e.pubkey);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&(ct.len() as u16).to_le_bytes());
        out.extend_from_slice(&ct);
    }
    Ok(out)
}

/// Decodes a DualSlot claims blob into plaintext passwords (RAM only).
pub fn decode_claims_blob(
    identity_seed: &[u8; 32],
    blob: &[u8],
) -> Result<Vec<ClaimEntry>, ClaimStoreError> {
    if blob.len() < 7 {
        return Err(ClaimStoreError::Truncated);
    }
    if blob[0..4] != CLAIMS_MAGIC {
        return Err(ClaimStoreError::BadMagic);
    }
    if blob[4] != CLAIMS_VERSION {
        return Err(ClaimStoreError::UnsupportedVersion(blob[4]));
    }
    let count = u16::from_le_bytes([blob[5], blob[6]]) as usize;
    let mut out = Vec::with_capacity(count);
    let mut i = 7;
    for _ in 0..count {
        if i + 32 + CLAIM_NONCE_LEN + 2 > blob.len() {
            return Err(ClaimStoreError::Truncated);
        }
        let mut pubkey = [0u8; 32];
        pubkey.copy_from_slice(&blob[i..i + 32]);
        i += 32;
        let mut nonce = [0u8; CLAIM_NONCE_LEN];
        nonce.copy_from_slice(&blob[i..i + CLAIM_NONCE_LEN]);
        i += CLAIM_NONCE_LEN;
        let ct_len = u16::from_le_bytes([blob[i], blob[i + 1]]) as usize;
        i += 2;
        if i + ct_len > blob.len() {
            return Err(ClaimStoreError::Truncated);
        }
        let password = decrypt_password(identity_seed, &pubkey, &nonce, &blob[i..i + ct_len])?;
        i += ct_len;
        out.push(ClaimEntry { pubkey, password });
    }
    Ok(out)
}

/// Upserts one claim into an existing blob (or empty), returning the new blob bytes.
pub fn upsert_claim_in_blob(
    identity_seed: &[u8; 32],
    blob: &[u8],
    pubkey: &[u8; 32],
    password: &str,
    nonce_salt: u8,
) -> Result<Vec<u8>, ClaimStoreError> {
    let mut entries = if blob.is_empty() {
        Vec::new()
    } else {
        decode_claims_blob(identity_seed, blob).unwrap_or_default()
    };
    if let Some(e) = entries.iter_mut().find(|e| e.pubkey == *pubkey) {
        e.password = String::from(password);
    } else {
        entries.push(ClaimEntry {
            pubkey: *pubkey,
            password: String::from(password),
        });
    }
    encode_claims_blob(identity_seed, &entries, nonce_salt)
}

/// Removes one claim from a blob.
pub fn remove_claim_from_blob(
    identity_seed: &[u8; 32],
    blob: &[u8],
    pubkey: &[u8; 32],
    nonce_salt: u8,
) -> Result<Vec<u8>, ClaimStoreError> {
    let mut entries = if blob.is_empty() {
        return Ok(Vec::new());
    } else {
        decode_claims_blob(identity_seed, blob)?
    };
    entries.retain(|e| e.pubkey != *pubkey);
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    encode_claims_blob(identity_seed, &entries, nonce_salt)
}

pub fn find_claim_password<'a>(entries: &'a [ClaimEntry], pubkey: &[u8; 32]) -> Option<&'a str> {
    entries
        .iter()
        .find(|e| e.pubkey == *pubkey)
        .map(|e| e.password.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_blob_round_trip_upsert_and_remove() {
        let seed = [0x42u8; 32];
        let pk1 = [0xAAu8; 32];
        let pk2 = [0xBBu8; 32];
        let blob = upsert_claim_in_blob(&seed, &[], &pk1, "one", 1).expect("u1");
        let blob = upsert_claim_in_blob(&seed, &blob, &pk2, "two", 2).expect("u2");
        let entries = decode_claims_blob(&seed, &blob).expect("dec");
        assert_eq!(entries.len(), 2);
        assert_eq!(find_claim_password(&entries, &pk1), Some("one"));
        assert_eq!(find_claim_password(&entries, &pk2), Some("two"));
        let blob = remove_claim_from_blob(&seed, &blob, &pk1, 3).expect("rm");
        let entries = decode_claims_blob(&seed, &blob).expect("dec2");
        assert_eq!(entries.len(), 1);
        assert_eq!(find_claim_password(&entries, &pk2), Some("two"));
    }
}
