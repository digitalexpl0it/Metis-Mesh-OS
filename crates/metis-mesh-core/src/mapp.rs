//! `.mapp` installable application bundle codec, CRC32 integrity check, and Ed25519
//! signature verification for Metis Mesh OS (Phase 7: Metis Market).
//!
//! Binary layout (version 1):
//! - Header (20 bytes):
//!   - `0..4`:   magic `b"MAPP"`
//!   - `4..6`:   format version (`u16` LE, currently `1`)
//!   - `6`:      runtime kind (`1` = `MetisBytecodeV1`, `2` = `Wasm32` reserved)
//!   - `7`:      flags (`bit 0` = Ed25519 signature trailer present)
//!   - `8..12`:  permissions bitmask (`u32` LE)
//!   - `12..16`: `body_len` (`u32` LE)
//!   - `16..20`: `body_crc32` (`u32` LE)
//! - Body (`body_len` bytes):
//!   - `id` (`u8` len + UTF-8, `[a-z0-9_-]`, 1..=24 bytes)
//!   - `name` (`u8` len + UTF-8, 1..=32 bytes)
//!   - `version_str` (`u8` len + UTF-8, 1..=16 bytes)
//!   - `author` (`u8` len + UTF-8, 0..=32 bytes)
//!   - `description` (`u8` len + UTF-8, 0..=96 bytes)
//!   - `icon` (`u8` len + UTF-8, 0..=24 bytes)
//!   - `min_os_api` (`u16` LE)
//!   - `payload_len` (`u32` LE) + `payload` bytes
//! - Optional signature trailer (64 bytes when `FLAG_SIGNED` is set):
//!   - Ed25519 signature over `b"MAPP-SIG-V1" || header[0..20] || body[0..body_len]`.

use alloc::string::String;
use alloc::vec::Vec;
use ed25519_compact::{PublicKey, Signature};

use crate::crc::crc32;

pub const MAPP_MAGIC: [u8; 4] = *b"MAPP";
pub const MAPP_VERSION: u16 = 1;
pub const HEADER_LEN: usize = 20;
pub const SIG_LEN: usize = 64;
pub const MAX_MAPP_BYTES: usize = 128 * 1024;
pub const CURRENT_OS_API: u16 = 1;

const SIG_DOMAIN: &[u8] = b"MAPP-SIG-V1";
const FLAG_SIGNED: u8 = 0x01;

/// Execution engine required to run a `.mapp` payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RuntimeKind {
    /// Metis sandboxed stack bytecode VM (`mapp_vm`).
    MetisBytecodeV1 = 1,
    /// Reserved for future WebAssembly payloads.
    Wasm32 = 2,
}

impl RuntimeKind {
    pub fn from_u8(v: u8) -> Result<Self, MappError> {
        match v {
            1 => Ok(Self::MetisBytecodeV1),
            2 => Ok(Self::Wasm32),
            other => Err(MappError::UnsupportedRuntime(other)),
        }
    }
}

/// Permission bitmask flags requested by an installable app.
pub mod perm {
    pub const NONE: u32 = 0;
    pub const GPS: u32 = 1 << 0;
    pub const RADIO_RX: u32 = 1 << 1;
    pub const RADIO_TX: u32 = 1 << 2;
    pub const CONTACTS: u32 = 1 << 3;
    pub const STORAGE: u32 = 1 << 4;
    pub const AUDIO: u32 = 1 << 5;
    pub const NETWORK: u32 = 1 << 6;
}

/// Metadata parsed from a `.mapp` bundle without executing its payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MappManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub icon: String,
    pub runtime: RuntimeKind,
    pub permissions: u32,
    pub min_os_api: u16,
    pub signed: bool,
}

/// Decoded `.mapp` bundle ready for signature verification and execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MappBundle {
    pub manifest: MappManifest,
    pub payload: Vec<u8>,
    pub signature: Option<[u8; SIG_LEN]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MappError {
    TooShort,
    TooLarge,
    BadMagic,
    UnsupportedVersion(u16),
    UnsupportedRuntime(u8),
    BadCrc,
    Truncated,
    InvalidUtf8,
    InvalidAppId,
    FieldTooLong,
    MissingSignature,
    BadSignature,
}

/// Validates an app identifier (`1..=24` ASCII chars in `a-z`, `0-9`, `_`, `-`).
pub fn is_valid_app_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 24
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Encodes a `.mapp` bundle (unsigned when `signing_seed` is `None`, or Ed25519-signed
/// when a 32-byte signing seed is supplied).
pub fn encode(
    manifest: &MappManifest,
    payload: &[u8],
    signing_seed: Option<&[u8; 32]>,
) -> Result<Vec<u8>, MappError> {
    if !is_valid_app_id(&manifest.id) {
        return Err(MappError::InvalidAppId);
    }
    if manifest.name.is_empty()
        || manifest.name.len() > 32
        || manifest.version.is_empty()
        || manifest.version.len() > 16
        || manifest.author.len() > 32
        || manifest.description.len() > 96
        || manifest.icon.len() > 24
    {
        return Err(MappError::FieldTooLong);
    }

    let mut body = Vec::with_capacity(128 + payload.len());
    push_str_u8(&mut body, &manifest.id)?;
    push_str_u8(&mut body, &manifest.name)?;
    push_str_u8(&mut body, &manifest.version)?;
    push_str_u8(&mut body, &manifest.author)?;
    push_str_u8(&mut body, &manifest.description)?;
    push_str_u8(&mut body, &manifest.icon)?;
    body.extend_from_slice(&manifest.min_os_api.to_le_bytes());
    let payload_len = u32::try_from(payload.len()).map_err(|_| MappError::TooLarge)?;
    body.extend_from_slice(&payload_len.to_le_bytes());
    body.extend_from_slice(payload);

    let flags = if signing_seed.is_some() { FLAG_SIGNED } else { 0 };
    let body_len = u32::try_from(body.len()).map_err(|_| MappError::TooLarge)?;
    let total_len = HEADER_LEN + body.len() + if signing_seed.is_some() { SIG_LEN } else { 0 };
    if total_len > MAX_MAPP_BYTES {
        return Err(MappError::TooLarge);
    }

    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(&MAPP_MAGIC);
    out.extend_from_slice(&MAPP_VERSION.to_le_bytes());
    out.push(manifest.runtime as u8);
    out.push(flags);
    out.extend_from_slice(&manifest.permissions.to_le_bytes());
    out.extend_from_slice(&body_len.to_le_bytes());
    out.extend_from_slice(&crc32(&body).to_le_bytes());
    out.extend_from_slice(&body);

    if let Some(seed_bytes) = signing_seed {
        let kp = ed25519_compact::KeyPair::from_seed(ed25519_compact::Seed::new(*seed_bytes));
        let mut msg = Vec::with_capacity(SIG_DOMAIN.len() + out.len());
        msg.extend_from_slice(SIG_DOMAIN);
        msg.extend_from_slice(&out);
        let sig = kp.sk.sign(&msg, None);
        out.extend_from_slice(sig.as_ref());
    }

    Ok(out)
}

/// Decodes and CRC32-verifies a `.mapp` bundle. Does not enforce signature trust; call
/// [`verify_signature`] when checking against a trusted publisher key.
pub fn decode(raw: &[u8]) -> Result<MappBundle, MappError> {
    if raw.len() < HEADER_LEN {
        return Err(MappError::TooShort);
    }
    if raw.len() > MAX_MAPP_BYTES {
        return Err(MappError::TooLarge);
    }
    if raw[0..4] != MAPP_MAGIC {
        return Err(MappError::BadMagic);
    }
    let version = u16::from_le_bytes([raw[4], raw[5]]);
    if version != MAPP_VERSION {
        return Err(MappError::UnsupportedVersion(version));
    }
    let runtime = RuntimeKind::from_u8(raw[6])?;
    let flags = raw[7];
    let signed = (flags & FLAG_SIGNED) != 0;
    let permissions = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
    let body_len = u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]) as usize;
    let expected_crc = u32::from_le_bytes([raw[16], raw[17], raw[18], raw[19]]);

    let sig_len = if signed { SIG_LEN } else { 0 };
    let expected_total = HEADER_LEN
        .checked_add(body_len)
        .and_then(|n| n.checked_add(sig_len))
        .ok_or(MappError::Truncated)?;
    if raw.len() != expected_total {
        return Err(MappError::Truncated);
    }

    let body = &raw[HEADER_LEN..HEADER_LEN + body_len];
    if crc32(body) != expected_crc {
        return Err(MappError::BadCrc);
    }

    let mut pos = 0usize;
    let id = read_str_u8(body, &mut pos)?;
    if !is_valid_app_id(&id) {
        return Err(MappError::InvalidAppId);
    }
    let name = read_str_u8(body, &mut pos)?;
    let version_str = read_str_u8(body, &mut pos)?;
    let author = read_str_u8(body, &mut pos)?;
    let description = read_str_u8(body, &mut pos)?;
    let icon = read_str_u8(body, &mut pos)?;

    if pos + 6 > body.len() {
        return Err(MappError::Truncated);
    }
    let min_os_api = u16::from_le_bytes([body[pos], body[pos + 1]]);
    pos += 2;
    let payload_len = u32::from_le_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]) as usize;
    pos += 4;
    if pos + payload_len != body.len() {
        return Err(MappError::Truncated);
    }
    let payload = body[pos..pos + payload_len].to_vec();

    let signature = if signed {
        let mut s = [0u8; SIG_LEN];
        s.copy_from_slice(&raw[HEADER_LEN + body_len..]);
        Some(s)
    } else {
        None
    };

    Ok(MappBundle {
        manifest: MappManifest {
            id,
            name,
            version: version_str,
            author,
            description,
            icon,
            runtime,
            permissions,
            min_os_api,
            signed,
        },
        payload,
        signature,
    })
}

/// Verifies the Ed25519 signature trailer of a raw `.mapp` bundle against `pubkey`.
pub fn verify_signature(raw: &[u8], pubkey: &[u8; 32]) -> Result<(), MappError> {
    let bundle = decode(raw)?;
    let sig_bytes = bundle.signature.ok_or(MappError::MissingSignature)?;
    let signed_len = raw.len() - SIG_LEN;
    let mut msg = Vec::with_capacity(SIG_DOMAIN.len() + signed_len);
    msg.extend_from_slice(SIG_DOMAIN);
    msg.extend_from_slice(&raw[..signed_len]);
    let pk = PublicKey::from_slice(pubkey).map_err(|_| MappError::BadSignature)?;
    let sig = Signature::from_slice(&sig_bytes).map_err(|_| MappError::BadSignature)?;
    pk.verify(&msg, &sig).map_err(|_| MappError::BadSignature)
}

fn push_str_u8(out: &mut Vec<u8>, s: &str) -> Result<(), MappError> {
    let len = u8::try_from(s.len()).map_err(|_| MappError::FieldTooLong)?;
    out.push(len);
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

fn read_str_u8(buf: &[u8], pos: &mut usize) -> Result<String, MappError> {
    if *pos >= buf.len() {
        return Err(MappError::Truncated);
    }
    let len = usize::from(buf[*pos]);
    *pos += 1;
    if *pos + len > buf.len() {
        return Err(MappError::Truncated);
    }
    let s = core::str::from_utf8(&buf[*pos..*pos + len]).map_err(|_| MappError::InvalidUtf8)?;
    *pos += len;
    Ok(String::from(s))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_compact::{KeyPair, Seed};

    fn sample_manifest() -> MappManifest {
        MappManifest {
            id: String::from("node_diag"),
            name: String::from("Node Diagnostics"),
            version: String::from("1.0.0"),
            author: String::from("Metis"),
            description: String::from("Live radio, battery, and GNSS status."),
            icon: String::from("signal"),
            runtime: RuntimeKind::MetisBytecodeV1,
            permissions: perm::GPS | perm::RADIO_RX,
            min_os_api: CURRENT_OS_API,
            signed: false,
        }
    }

    #[test]
    fn round_trips_unsigned_and_signed_bundles() {
        let m = sample_manifest();
        let payload = [1u8, 2, 3, 4, 5];

        let raw = encode(&m, &payload, None).unwrap();
        let dec = decode(&raw).unwrap();
        assert_eq!(dec.manifest.id, "node_diag");
        assert_eq!(dec.manifest.permissions, perm::GPS | perm::RADIO_RX);
        assert_eq!(dec.payload, payload);
        assert!(!dec.manifest.signed);
        assert!(dec.signature.is_none());

        let seed = [0x42u8; 32];
        let kp = KeyPair::from_seed(Seed::new(seed));
        let signed = encode(&m, &payload, Some(&seed)).unwrap();
        let dec_s = decode(&signed).unwrap();
        assert!(dec_s.manifest.signed);
        assert!(verify_signature(&signed, &*kp.pk).is_ok());

        let other_kp = KeyPair::from_seed(Seed::new([0x99u8; 32]));
        assert_eq!(verify_signature(&signed, &*other_kp.pk), Err(MappError::BadSignature));
    }

    #[test]
    fn detects_tampering_and_bad_headers() {
        let m = sample_manifest();
        let mut raw = encode(&m, &[9, 8, 7], None).unwrap();
        raw[HEADER_LEN + 2] ^= 0xFF;
        assert_eq!(decode(&raw), Err(MappError::BadCrc));

        assert_eq!(decode(b"NOPE"), Err(MappError::TooShort));
        let mut bad_magic = encode(&m, &[1], None).unwrap();
        bad_magic[0] = b'X';
        assert_eq!(decode(&bad_magic), Err(MappError::BadMagic));

        let mut bad_id = sample_manifest();
        bad_id.id = String::from("Bad ID!");
        assert_eq!(encode(&bad_id, &[1], None), Err(MappError::InvalidAppId));
    }
}
