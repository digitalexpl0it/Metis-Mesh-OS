//! MeshCore peer crypto: Ed25519→X25519 ECDH shared secret + AES-128 encrypt-then-MAC.
//!
//! Matches MeshCore `LocalIdentity::calcSharedSecret` + `Utils::encryptThenMAC` /
//! `Utils::MACThenDecrypt`:
//! * AES-128-ECB key = first 16 bytes of the 32-byte shared secret
//! * HMAC-SHA256 key = full 32-byte shared secret, truncated to 2 leading MAC bytes
//! * Partial final plaintext block is zero-padded before AES

use alloc::vec::Vec;

use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit, generic_array::GenericArray};
use ed25519_compact::{PublicKey as EdPublicKey, SecretKey as EdSecretKey, x25519};
use hmac::{Hmac, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

pub const SHARED_SECRET_LEN: usize = 32;
pub const CIPHER_KEY_LEN: usize = 16;
pub const CIPHER_MAC_LEN: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeshCryptoError {
    BadKey,
    BadMac,
    BadCiphertext,
}

/// MeshCore-compatible ECDH shared secret between our Ed25519 secret key and a peer public key.
pub fn calc_shared_secret(
    local_ed_sk: &EdSecretKey,
    peer_ed_pk: &[u8; 32],
) -> Result<[u8; SHARED_SECRET_LEN], MeshCryptoError> {
    let x_sk = x25519::SecretKey::from_ed25519(local_ed_sk).map_err(|_| MeshCryptoError::BadKey)?;
    let ed_pk = EdPublicKey::from_slice(peer_ed_pk).map_err(|_| MeshCryptoError::BadKey)?;
    let x_pk = x25519::PublicKey::from_ed25519(&ed_pk).map_err(|_| MeshCryptoError::BadKey)?;
    let dh = x_pk.dh(&x_sk).map_err(|_| MeshCryptoError::BadKey)?;
    let mut out = [0u8; SHARED_SECRET_LEN];
    out.copy_from_slice(dh.as_ref());
    Ok(out)
}

/// Encrypts `plaintext` with AES-128-ECB (zero-padded final block) then prepends a 2-byte HMAC.
///
/// Wire layout: `mac[2] | ciphertext[N*16]`.
pub fn encrypt_then_mac(shared_secret: &[u8; SHARED_SECRET_LEN], plaintext: &[u8]) -> Vec<u8> {
    let ciphertext = aes128_encrypt(shared_secret, plaintext);
    let mac = truncated_hmac(shared_secret, &ciphertext);
    let mut out = Vec::with_capacity(CIPHER_MAC_LEN + ciphertext.len());
    out.extend_from_slice(&mac);
    out.extend_from_slice(&ciphertext);
    out
}

/// Verifies the leading 2-byte MAC then decrypts the remaining AES-128-ECB ciphertext.
pub fn mac_then_decrypt(
    shared_secret: &[u8; SHARED_SECRET_LEN],
    mac_and_ciphertext: &[u8],
) -> Result<Vec<u8>, MeshCryptoError> {
    if mac_and_ciphertext.len() <= CIPHER_MAC_LEN {
        return Err(MeshCryptoError::BadCiphertext);
    }
    let (mac, ciphertext) = mac_and_ciphertext.split_at(CIPHER_MAC_LEN);
    if ciphertext.len() % 16 != 0 {
        return Err(MeshCryptoError::BadCiphertext);
    }
    let expected = truncated_hmac(shared_secret, ciphertext);
    if mac != expected {
        return Err(MeshCryptoError::BadMac);
    }
    Ok(aes128_decrypt(shared_secret, ciphertext))
}

fn aes128_encrypt(shared_secret: &[u8; SHARED_SECRET_LEN], plaintext: &[u8]) -> Vec<u8> {
    let key = GenericArray::from_slice(&shared_secret[..CIPHER_KEY_LEN]);
    let cipher = aes::Aes128::new(key);
    let mut out = Vec::with_capacity(((plaintext.len() + 15) / 16) * 16);
    let mut offset = 0;
    while offset < plaintext.len() {
        let mut block = [0u8; 16];
        let take = (plaintext.len() - offset).min(16);
        block[..take].copy_from_slice(&plaintext[offset..offset + take]);
        let mut ga = GenericArray::clone_from_slice(&block);
        cipher.encrypt_block(&mut ga);
        out.extend_from_slice(&ga);
        offset += take;
    }
    if plaintext.is_empty() {
        let mut ga = GenericArray::clone_from_slice(&[0u8; 16]);
        cipher.encrypt_block(&mut ga);
        out.extend_from_slice(&ga);
    }
    out
}

fn aes128_decrypt(shared_secret: &[u8; SHARED_SECRET_LEN], ciphertext: &[u8]) -> Vec<u8> {
    let key = GenericArray::from_slice(&shared_secret[..CIPHER_KEY_LEN]);
    let cipher = aes::Aes128::new(key);
    let mut out = Vec::with_capacity(ciphertext.len());
    for chunk in ciphertext.chunks_exact(16) {
        let mut ga = GenericArray::clone_from_slice(chunk);
        cipher.decrypt_block(&mut ga);
        out.extend_from_slice(&ga);
    }
    out
}

fn truncated_hmac(shared_secret: &[u8; SHARED_SECRET_LEN], ciphertext: &[u8]) -> [u8; CIPHER_MAC_LEN] {
    let mut mac =
        <HmacSha256 as Mac>::new_from_slice(shared_secret).expect("HMAC accepts 32-byte key");
    mac.update(ciphertext);
    let full = mac.finalize().into_bytes();
    [full[0], full[1]]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_compact::{KeyPair, Seed};

    #[test]
    fn ecdh_is_symmetric_and_round_trips_mac_crypto() {
        let a = KeyPair::from_seed(Seed::new([0x11; 32]));
        let b = KeyPair::from_seed(Seed::new([0x22; 32]));
        let s_ab = calc_shared_secret(&a.sk, &*b.pk).expect("ab");
        let s_ba = calc_shared_secret(&b.sk, &*a.pk).expect("ba");
        assert_eq!(s_ab, s_ba);

        let msg = b"hello meshcore admin login";
        let wire = encrypt_then_mac(&s_ab, msg);
        assert_eq!(wire.len() % 16, 2);
        let plain = mac_then_decrypt(&s_ba, &wire).expect("decrypt");
        assert!(plain.starts_with(msg.as_slice()));

        let mut tampered = wire.clone();
        tampered[0] ^= 0xFF;
        assert_eq!(mac_then_decrypt(&s_ab, &tampered), Err(MeshCryptoError::BadMac));
    }
}
