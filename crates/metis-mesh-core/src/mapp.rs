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
use sha2::{Digest, Sha256};

use crate::crc::crc32;

pub const MAPP_MAGIC: [u8; 4] = *b"MAPP";
pub const MAPP_VERSION: u16 = 1;
pub const HEADER_LEN: usize = 20;
pub const SIG_LEN: usize = 64;
pub const MAX_MAPP_BYTES: usize = 128 * 1024;
pub const CURRENT_OS_API: u16 = 7;

/// First firmware release that shipped each host API level (`(api, version)`),
/// ascending. Must end at [`CURRENT_OS_API`]; extend it when bumping the API.
pub const OS_API_FIRMWARE: &[(u16, &str)] = &[
    (1, "0.1.0"),
    (2, "0.1.0"),
    (3, "0.1.11"),
    (4, "0.1.11"),
    (5, "0.1.11"),
    (6, "0.1.11"),
    (7, "0.1.21"),
];

/// Firmware version that first supports `api`, when this build knows it.
pub fn firmware_for_os_api(api: u16) -> Option<&'static str> {
    OS_API_FIRMWARE.iter().find(|(a, _)| *a == api).map(|(_, v)| *v)
}

/// `None` when this firmware can run an app needing `min_os_api`; otherwise a
/// user-facing reason. `min_firmware` (from the catalog) names the release
/// when the app is newer than this build's table.
pub fn os_api_block_reason(min_os_api: u16, min_firmware: &str) -> Option<String> {
    if min_os_api <= CURRENT_OS_API {
        return None;
    }
    let fw = if min_firmware.is_empty() {
        firmware_for_os_api(min_os_api).unwrap_or("")
    } else {
        min_firmware
    };
    Some(if fw.is_empty() {
        alloc::format!("Needs a firmware update (app API {min_os_api}, device {CURRENT_OS_API})")
    } else {
        alloc::format!("Needs firmware v{fw}+")
    })
}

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
    /// Bluetooth LE contact exchange (nearby card swap via the host engine).
    pub const BLE: u32 = 1 << 7;
    /// Chunked BLE file transfer (distinct from Contact Exchange).
    pub const BLE_XFER: u32 = 1 << 8;
    /// Change radio-related settings (RF Doctor fixes) and briefly switch
    /// Wi-Fi / Bluetooth / GPS / lights off for the self-noise test.
    pub const RADIO_CFG: u32 = 1 << 9;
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

    #[test]
    fn parses_market_catalog_json_and_skips_unknown_fields() {
        let json = r#"{
          "schema": 1,
          "base_url": "https://raw.githubusercontent.com/digitalexpl0it/Metis-Mesh-OS/main/market/",
          "extra_meta": {"nested": [1, true, null, "ok"]},
          "apps": [
            {
              "id": "gps",
              "name": "GPS & Compass",
              "version": "1.0.0",
              "author": "Metis",
              "description": "Live \"GNSS\" fix\nand skyplot.",
              "icon": "gps",
              "file": "apps/GPS.MAP",
              "size": 359,
              "future_flag": true
            },
            {
              "id": "spectrum",
              "name": "Spectrum",
              "version": "1.2.0",
              "author": "Metis",
              "description": "LoRa RSSI",
              "icon": "spectrum",
              "file": "apps/SPECTRUM.MAP",
              "size": 337
            }
          ]
        }"#;
        let cat = parse_catalog_json(json).expect("valid catalog");
        assert_eq!(cat.schema, 1);
        assert!(cat.base_url.ends_with("/market/"));
        assert_eq!(
            market_download_url("clock.MAP"),
            "https://metismeshos.com/market/clock.MAP"
        );
        assert_eq!(
            market_fallback_url("https://metismeshos.com/market/apps/GPS.MAP").as_deref(),
            Some("https://raw.githubusercontent.com/digitalexpl0it/Metis-Mesh-OS/main/market/apps/GPS.MAP")
        );
        assert_eq!(
            market_fallback_url(
                "https://raw.githubusercontent.com/digitalexpl0it/Metis-Mesh-OS/main/market/apps/GPS.MAP"
            ),
            None
        );
        assert_eq!(market_fallback_url("https://metismeshos.com/marketx/a.MAP"), None);
        assert_eq!(market_fallback_url("https://evil.example/market/a.MAP"), None);
        assert_eq!(market_fallback_url("https://metismeshos.com/market/../x"), None);
        assert!(is_safe_market_file_path("apps/GPS.MAP"));
        assert!(market_download_url("../etc/passwd").is_empty());
        assert!(market_download_url("https://evil.example/x").is_empty());
        assert!(market_download_url("apps/../../secret").is_empty());
        assert_eq!(cat.apps.len(), 2);
        assert_eq!(cat.apps[0].id, "gps");
        assert_eq!(cat.apps[0].file, "apps/GPS.MAP");
        assert_eq!(cat.apps[0].size, 359);
        assert_eq!(cat.apps[0].description, "Live \"GNSS\" fix\nand skyplot.");
        assert_eq!(cat.apps[1].id, "spectrum");
        assert_eq!(cat.apps[1].version, "1.2.0");
        assert!(cat.packs.is_empty());
        assert_eq!(cat.apps[0].min_os_api, 0, "missing min_os_api = no requirement");
        assert_eq!(cat.apps[0].block_reason(), None);
    }

    #[test]
    fn catalog_min_os_api_gates_install_with_firmware_hint() {
        let json = alloc::format!(
            r#"{{"schema": 1, "apps": [
              {{"id": "ok", "name": "Ok", "version": "1.0.0", "file": "apps/OK.MAP", "size": 1, "min_os_api": {cur}}},
              {{"id": "next", "name": "Next", "version": "1.0.0", "file": "apps/N.MAP", "size": 1,
                "min_os_api": {next}, "min_firmware": "9.9.9"}},
              {{"id": "far", "name": "Far", "version": "1.0.0", "file": "apps/F.MAP", "size": 1, "min_os_api": 70000}}
            ]}}"#,
            cur = CURRENT_OS_API,
            next = CURRENT_OS_API + 1,
        );
        let cat = parse_catalog_json(&json).expect("valid catalog");
        assert_eq!(cat.apps[0].min_os_api, CURRENT_OS_API);
        assert_eq!(cat.apps[0].block_reason(), None);
        assert_eq!(cat.apps[1].block_reason().as_deref(), Some("Needs firmware v9.9.9+"));
        assert_eq!(cat.apps[2].min_os_api, u16::MAX, "out-of-range clamps to 'too new'");
        assert!(cat.apps[2].block_reason().unwrap().starts_with("Needs a firmware update"));
    }

    #[test]
    fn os_api_firmware_table_covers_every_api_level() {
        let mut prev = 0;
        for &(api, fw) in OS_API_FIRMWARE {
            assert_eq!(api, prev + 1, "contiguous, ascending");
            assert!(!fw.is_empty());
            prev = api;
        }
        assert_eq!(prev, CURRENT_OS_API, "add the release for the new API level");
        assert_eq!(firmware_for_os_api(CURRENT_OS_API), Some("0.1.21"));
        assert_eq!(os_api_block_reason(CURRENT_OS_API, ""), None);
    }

    #[test]
    fn catalog_packs_parse_mixed_and_ignore_unknown() {
        let json = r#"{
          "schema": 1,
          "base_url": "https://example.invalid/market/",
          "apps": [
            { "id": "gps", "name": "GPS", "version": "1.0.0", "file": "apps/GPS.MAP", "size": 10 }
          ],
          "packs": [
            {
              "id": "theme.term",
              "kind": "theme",
              "name": "Terminal Green",
              "version": "1.0.0",
              "author": "Metis",
              "description": "CRT look.",
              "file": "packs/THEMES/TERM.THE",
              "size": 120,
              "category": "Themes",
              "extra_future": true
            },
            {
              "id": "lang.pt",
              "kind": "lang",
              "name": "Português",
              "version": "1.0.0",
              "file": "packs/LANG/PT.LPK",
              "size": 800,
              "category": "Languages"
            },
            {
              "id": "wallpaper.alpine",
              "kind": "wallpaper",
              "name": "Alpine Mesh",
              "file": "packs/WPAPER/ALPINE.PNG",
              "size": 49547,
              "category": "Wallpapers"
            },
            {
              "id": "emoji.twemoji",
              "kind": "emoji",
              "name": "Twemoji Pack",
              "file": "packs/EMOJI/EMOJI.PAC",
              "size": 1058066,
              "category": "Emojis"
            },
            {
              "id": "bad.empty",
              "kind": "theme",
              "file": ""
            }
          ]
        }"#;
        let cat = parse_catalog_json(json).expect("valid catalog");
        assert_eq!(cat.apps.len(), 1);
        assert_eq!(cat.packs.len(), 4);
        assert_eq!(cat.packs[0].id, "theme.term");
        assert!(cat.packs[0].is_theme());
        assert_eq!(cat.packs[0].file, "packs/THEMES/TERM.THE");
        assert_eq!(cat.packs[0].category_label(), "Themes");
        assert_eq!(cat.packs[1].id, "lang.pt");
        assert!(cat.packs[1].is_lang());
        assert_eq!(cat.packs[2].id, "wallpaper.alpine");
        assert!(cat.packs[2].is_wallpaper());
        assert_eq!(cat.packs[2].category_label(), "Wallpapers");
        assert_eq!(cat.packs[3].id, "emoji.twemoji");
        assert!(cat.packs[3].is_emoji());
        assert_eq!(cat.packs[3].category_label(), "Emojis");
        let cats = catalog_all_categories(&cat.apps, &cat.packs);
        assert!(cats.iter().any(|c| c == "Themes"));
        assert!(cats.iter().any(|c| c == "Languages"));
        assert!(cats.iter().any(|c| c == "Wallpapers"));
        assert!(cats.iter().any(|c| c == "Emojis"));
    }

    #[test]
    fn catalog_categories_parse_default_and_dedupe() {
        let json = r#"{
          "schema": 1,
          "base_url": "https://example.invalid/market/",
          "apps": [
            { "id": "a", "file": "apps/A.MAP", "category": "Radio" },
            { "id": "b", "file": "apps/B.MAP", "category": "Navigation" },
            { "id": "c", "file": "apps/C.MAP", "category": "Radio" },
            { "id": "d", "file": "apps/D.MAP" }
          ]
        }"#;
        let cat = parse_catalog_json(json).expect("valid catalog");
        assert_eq!(cat.apps[0].category, "Radio");
        assert_eq!(cat.apps[3].category_label(), "Utilities"); // missing -> fallback
        let cats = catalog_categories(&cat.apps);
        assert_eq!(cats.len(), 3);
        assert_eq!(cats[0], "Radio");
        assert_eq!(cats[1], "Navigation");
        assert_eq!(cats[2], "Utilities");
    }

    #[test]
    fn version_is_newer_compares_dotted_numbers_only() {
        assert!(version_is_newer("1.3.0", "1.4.0"));
        assert!(version_is_newer("1.4.0", "1.4.1"));
        assert!(version_is_newer("1.9", "1.10"));
        assert!(version_is_newer("1.4", "1.4.1"));
        assert!(!version_is_newer("1.4.0", "1.4.0"));
        assert!(!version_is_newer("1.4.0", "1.4"));
        assert!(!version_is_newer("1.4.0", "1.3.9"));
        assert!(!version_is_newer("1.4.0", "v1.5.0"));
        assert!(!version_is_newer("1.4.0", ""));
        assert!(!version_is_newer("1.4.0", "1.4.0-beta"));
    }

    #[test]
    fn rejects_invalid_or_unsupported_catalog_json() {
        assert_eq!(parse_catalog_json(""), Err(CatalogError::Malformed));
        assert_eq!(parse_catalog_json("{\"schema\": 99, \"apps\": []}"), Err(CatalogError::UnsupportedSchema));
        assert_eq!(parse_catalog_json("{\"schema\": 1, \"apps\": [{\"id\": \"x\"}"), Err(CatalogError::Malformed));
        // Schema 2 without per-entry sha256 is refused.
        assert_eq!(
            parse_catalog_json(r#"{"schema":2,"apps":[{"id":"a","file":"apps/A.MAP"}],"packs":[]}"#),
            Err(CatalogError::MissingContentHash)
        );
    }

    #[test]
    fn catalog_signature_round_trip_and_tamper() {
        use ed25519_compact::{KeyPair, Seed};
        let kp = KeyPair::from_seed(Seed::new([7u8; 32]));
        let json = br#"{"schema":2,"apps":[],"packs":[]}"#;
        let digest: [u8; 32] = Sha256::digest(json).into();
        let len = json.len() as u32;
        let msg = catalog_signing_message(len, &digest);
        let signature = kp.sk.sign(msg, None);
        let mut raw = [0u8; 64];
        raw.copy_from_slice(signature.as_ref());
        let sig_file = encode_catalog_sig_file(&raw);
        assert!(verify_catalog_signature(&*kp.pk, json, &sig_file).is_ok());
        let mut bad = json.to_vec();
        bad[2] ^= 0x01;
        assert_eq!(
            verify_catalog_signature(&*kp.pk, &bad, &sig_file),
            Err(CatalogSigError::BadSignature)
        );
        assert!(content_sha256_matches(&content_sha256_hex(json), json));
        assert!(!content_sha256_matches(&content_sha256_hex(json), &bad));
    }
}

// ---------------------------------------------------------------------------
// Zero-dependency `no_std` JSON parser for `market/catalog.json`
// ---------------------------------------------------------------------------

/// Primary Market origin: the project site on Cloudflare (CI copies `market/` there).
pub const MARKET_ORIGIN: &str = "https://metismeshos.com/market";
/// Fallback Market origin: the GitHub repo. Firmware up to v0.1.21 only knows this one,
/// so `market/` must stay published here too.
pub const MARKET_FALLBACK_ORIGIN: &str =
    "https://raw.githubusercontent.com/digitalexpl0it/Metis-Mesh-OS/main/market";
/// Origins in the order they are tried. Each serves the same signed files.
pub const MARKET_ORIGINS: [&str; 2] = [MARKET_ORIGIN, MARKET_FALLBACK_ORIGIN];

/// Default public Metis Market catalog URL (primary origin).
pub const DEFAULT_MARKET_CATALOG_URL: &str = "https://metismeshos.com/market/catalog.json";

/// True when a catalog `file` path is safe to append under the Market origin
/// (no scheme, host, `..`, or odd characters).
pub fn is_safe_market_file_path(file: &str) -> bool {
    let file = file.trim().trim_start_matches('/');
    if file.is_empty() || file.len() > 180 {
        return false;
    }
    if file.contains("://") || file.starts_with('\\') {
        return false;
    }
    for segment in file.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return false;
        }
        if !segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return false;
        }
    }
    true
}

/// Builds a Market download URL under the primary origin.
///
/// Ignores any `base_url` from catalog JSON so a forged catalog cannot redirect
/// downloads to a different host (the signed catalog hash + `.mapp` signature apply).
/// Returns an empty string when `file` fails [`is_safe_market_file_path`].
pub fn market_download_url(file: &str) -> alloc::string::String {
    market_url_at(MARKET_ORIGIN, file)
}

/// Builds `origin/file` for one of [`MARKET_ORIGINS`]; empty when `file` is unsafe.
pub fn market_url_at(origin: &str, file: &str) -> alloc::string::String {
    if !is_safe_market_file_path(file) {
        return alloc::string::String::new();
    }
    let file = file.trim().trim_start_matches('/');
    alloc::format!("{origin}/{file}")
}

/// The same file on the next origin in [`MARKET_ORIGINS`], or `None` when `url`
/// is already on the last origin (or on none of them).
pub fn market_fallback_url(url: &str) -> Option<alloc::string::String> {
    let idx = MARKET_ORIGINS.iter().position(|o| {
        url.strip_prefix(o).is_some_and(|rest| rest.starts_with('/'))
    })?;
    let next = MARKET_ORIGINS.get(idx + 1)?;
    let file = &url[MARKET_ORIGINS[idx].len() + 1..];
    let out = market_url_at(next, file);
    (!out.is_empty()).then_some(out)
}

/// One downloadable `.mapp` entry from `market/catalog.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub icon: String,
    pub file: String,
    pub size: u32,
    /// Market tab grouping (e.g. "Radio", "Navigation"). May be empty in
    /// older catalogs; see [`CatalogEntry::category_label`].
    pub category: String,
    /// Lowercase hex SHA-256 of the downloadable file (required for schema ≥ 2).
    pub sha256: String,
    /// Copy of the bundle's manifest `min_os_api` so the Market can grey out
    /// apps before downloading them. `0` (missing) = no requirement known; the
    /// signed manifest is still checked on install.
    pub min_os_api: u16,
    /// Firmware release that first ships `min_os_api` (e.g. `"0.1.21"`), for
    /// messages on firmware that predates that API. May be empty.
    pub min_firmware: String,
}

impl CatalogEntry {
    /// Why this firmware can't install the app, or `None` when it can.
    pub fn block_reason(&self) -> Option<String> {
        os_api_block_reason(self.min_os_api, &self.min_firmware)
    }

    /// Display/filter category; entries without one land in "Utilities".
    pub fn category_label(&self) -> &str {
        if self.category.is_empty() {
            "Utilities"
        } else {
            self.category.as_str()
        }
    }
}

/// Distinct categories present in `apps`, in catalog order, excluding the
/// synthetic "All" — used to build the Market category dropdown.
pub fn catalog_categories(apps: &[CatalogEntry]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for e in apps {
        let c = e.category_label();
        if !out.iter().any(|x| x == c) {
            out.push(String::from(c));
        }
    }
    out
}

/// One downloadable language/theme pack from `market/catalog.json` `packs[]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogPackEntry {
    pub id: String,
    /// `"lang"`, `"theme"`, `"wallpaper"`, or `"emoji"`. Unknown kinds are dropped at parse time.
    pub kind: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub file: String,
    pub size: u32,
    /// Market tab grouping (e.g. "Themes", "Languages").
    pub category: String,
    /// Lowercase hex SHA-256 of the downloadable file (required for schema ≥ 2).
    pub sha256: String,
}

impl CatalogPackEntry {
    pub fn is_lang(&self) -> bool {
        self.kind.eq_ignore_ascii_case("lang")
    }

    pub fn is_theme(&self) -> bool {
        self.kind.eq_ignore_ascii_case("theme")
    }

    pub fn is_wallpaper(&self) -> bool {
        self.kind.eq_ignore_ascii_case("wallpaper")
    }

    pub fn is_emoji(&self) -> bool {
        self.kind.eq_ignore_ascii_case("emoji")
    }

    /// Display/filter category; falls back from `kind` when `category` is empty.
    pub fn category_label(&self) -> &str {
        if !self.category.is_empty() {
            self.category.as_str()
        } else if self.is_lang() {
            "Languages"
        } else if self.is_wallpaper() {
            "Wallpapers"
        } else if self.is_emoji() {
            "Emojis"
        } else {
            "Themes"
        }
    }
}

/// Distinct categories from apps then packs, in catalog order (no synthetic "All").
pub fn catalog_all_categories(apps: &[CatalogEntry], packs: &[CatalogPackEntry]) -> Vec<String> {
    let mut out = catalog_categories(apps);
    for e in packs {
        let c = e.category_label();
        if !out.iter().any(|x| x == c) {
            out.push(String::from(c));
        }
    }
    out
}

/// Parsed Metis Market catalog index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Catalog {
    pub schema: u32,
    pub base_url: String,
    pub apps: Vec<CatalogEntry>,
    pub packs: Vec<CatalogPackEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogError {
    Malformed,
    UnsupportedSchema,
    /// Schema ≥ 2 entry missing a valid 64-hex `sha256`.
    MissingContentHash,
}

/// Magic for `market/catalog.json.sig` (same layout as firmware `MMFS` sig files).
pub const CATALOG_SIG_MAGIC: [u8; 4] = *b"MMCS";
pub const CATALOG_SIG_VERSION: u8 = 1;
pub const CATALOG_SIG_FILE_LEN: usize = 4 + 1 + 3 + 64;
/// Domain separation for Market catalog signatures.
pub const CATALOG_SIGNING_CONTEXT: &[u8] = b"metis-mesh-os market catalog v1";
pub const CATALOG_SIGNING_MESSAGE_LEN: usize = CATALOG_SIGNING_CONTEXT.len() + 4 + 32;

/// Default URL for the Ed25519 catalog signature sidecar (primary origin).
pub const DEFAULT_MARKET_CATALOG_SIG_URL: &str =
    "https://metismeshos.com/market/catalog.json.sig";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogSigError {
    Truncated,
    BadMagic,
    UnsupportedVersion(u8),
    BadSignature,
}

/// SHA-256 of `bytes` as 64 lowercase hex chars.
pub fn content_sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    bytes_to_hex_lower(digest.as_slice())
}

/// True when `expected_hex` is exactly 64 ASCII hex digits matching SHA-256(`bytes`).
pub fn content_sha256_matches(expected_hex: &str, bytes: &[u8]) -> bool {
    if !is_sha256_hex(expected_hex) {
        return false;
    }
    let got = content_sha256_hex(bytes);
    // Constant-time-ish compare for equal-length hex digests.
    let mut diff = 0u8;
    for (a, b) in got.bytes().zip(expected_hex.bytes()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn bytes_to_hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

/// Message signed for a Market catalog: context || LE length || SHA-256(json).
pub fn catalog_signing_message(json_len: u32, digest: &[u8; 32]) -> [u8; CATALOG_SIGNING_MESSAGE_LEN] {
    let mut out = [0u8; CATALOG_SIGNING_MESSAGE_LEN];
    let c = CATALOG_SIGNING_CONTEXT.len();
    out[..c].copy_from_slice(CATALOG_SIGNING_CONTEXT);
    out[c..c + 4].copy_from_slice(&json_len.to_le_bytes());
    out[c + 4..].copy_from_slice(digest);
    out
}

/// Parses a `catalog.json.sig` file into the 64-byte Ed25519 signature.
pub fn parse_catalog_sig_file(bytes: &[u8]) -> Result<[u8; 64], CatalogSigError> {
    if bytes.len() < CATALOG_SIG_FILE_LEN {
        return Err(CatalogSigError::Truncated);
    }
    if bytes[..4] != CATALOG_SIG_MAGIC {
        return Err(CatalogSigError::BadMagic);
    }
    if bytes[4] != CATALOG_SIG_VERSION {
        return Err(CatalogSigError::UnsupportedVersion(bytes[4]));
    }
    let mut sig = [0u8; 64];
    sig.copy_from_slice(&bytes[8..8 + 64]);
    Ok(sig)
}

/// Encodes an Ed25519 signature as `catalog.json.sig`.
pub fn encode_catalog_sig_file(signature: &[u8; 64]) -> [u8; CATALOG_SIG_FILE_LEN] {
    let mut out = [0u8; CATALOG_SIG_FILE_LEN];
    out[..4].copy_from_slice(&CATALOG_SIG_MAGIC);
    out[4] = CATALOG_SIG_VERSION;
    out[8..].copy_from_slice(signature);
    out
}

/// Verifies `catalog.json` bytes against a publisher public key and `catalog.json.sig`.
pub fn verify_catalog_signature(
    public_key: &[u8; 32],
    json_bytes: &[u8],
    sig_file: &[u8],
) -> Result<(), CatalogSigError> {
    let sig_raw = parse_catalog_sig_file(sig_file)?;
    let digest: [u8; 32] = Sha256::digest(json_bytes).into();
    let len = u32::try_from(json_bytes.len()).map_err(|_| CatalogSigError::BadSignature)?;
    let key = PublicKey::new(*public_key);
    let sig = Signature::new(sig_raw);
    let message = catalog_signing_message(len, &digest);
    key.verify(message, &sig)
        .map_err(|_| CatalogSigError::BadSignature)
}

/// Schema ≥ 2 must carry a valid content hash on every app and pack entry.
pub fn catalog_requires_content_hashes(cat: &Catalog) -> Result<(), CatalogError> {
    if cat.schema < 2 {
        return Ok(());
    }
    for e in &cat.apps {
        if !is_sha256_hex(&e.sha256) {
            return Err(CatalogError::MissingContentHash);
        }
    }
    for e in &cat.packs {
        if !is_sha256_hex(&e.sha256) {
            return Err(CatalogError::MissingContentHash);
        }
    }
    Ok(())
}

struct JsonCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    fn new(s: &'a str) -> Self {
        Self { bytes: s.as_bytes(), pos: 0 }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn expect(&mut self, ch: u8) -> Result<(), CatalogError> {
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&ch) {
            self.pos += 1;
            Ok(())
        } else {
            Err(CatalogError::Malformed)
        }
    }

    fn parse_string(&mut self) -> Result<String, CatalogError> {
        self.expect(b'"')?;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    if self.pos >= self.bytes.len() {
                        return Err(CatalogError::Malformed);
                    }
                    let esc = self.bytes[self.pos];
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'u' => {
                            if self.pos + 4 > self.bytes.len() {
                                return Err(CatalogError::Malformed);
                            }
                            let hex = core::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
                                .map_err(|_| CatalogError::Malformed)?;
                            let code = u32::from_str_radix(hex, 16)
                                .map_err(|_| CatalogError::Malformed)?;
                            self.pos += 4;
                            if let Some(c) = char::from_u32(code) {
                                out.push(c);
                            }
                        }
                        _ => return Err(CatalogError::Malformed),
                    }
                }
                _ if b < 0x80 => out.push(b as char),
                _ => {
                    // Copy full UTF-8 sequence starting at `self.pos - 1`.
                    let start = self.pos - 1;
                    let s = core::str::from_utf8(&self.bytes[start..])
                        .map_err(|_| CatalogError::Malformed)?;
                    let ch = s.chars().next().ok_or(CatalogError::Malformed)?;
                    out.push(ch);
                    self.pos = start + ch.len_utf8();
                }
            }
        }
        Err(CatalogError::Malformed)
    }

    fn parse_u32(&mut self) -> Result<u32, CatalogError> {
        self.skip_ws();
        let start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        if self.pos == start {
            return Err(CatalogError::Malformed);
        }
        let s = core::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| CatalogError::Malformed)?;
        s.parse::<u32>().map_err(|_| CatalogError::Malformed)
    }

    fn skip_value(&mut self, depth: u8) -> Result<(), CatalogError> {
        if depth > 12 {
            return Err(CatalogError::Malformed);
        }
        match self.peek().ok_or(CatalogError::Malformed)? {
            b'"' => {
                let _ = self.parse_string()?;
                Ok(())
            }
            b'{' => {
                self.pos += 1;
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    let _ = self.parse_string()?;
                    self.expect(b':')?;
                    self.skip_value(depth + 1)?;
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b'}') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err(CatalogError::Malformed),
                    }
                }
            }
            b'[' => {
                self.pos += 1;
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    self.skip_value(depth + 1)?;
                    match self.peek() {
                        Some(b',') => self.pos += 1,
                        Some(b']') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err(CatalogError::Malformed),
                    }
                }
            }
            b't' => self.consume_lit(b"true"),
            b'f' => self.consume_lit(b"false"),
            b'n' => self.consume_lit(b"null"),
            b'-' | b'0'..=b'9' => {
                while self.pos < self.bytes.len() {
                    match self.bytes[self.pos] {
                        b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9' => self.pos += 1,
                        _ => break,
                    }
                }
                Ok(())
            }
            _ => Err(CatalogError::Malformed),
        }
    }

    fn consume_lit(&mut self, lit: &[u8]) -> Result<(), CatalogError> {
        self.skip_ws();
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(CatalogError::Malformed)
        }
    }

    fn parse_app_entry(&mut self) -> Result<CatalogEntry, CatalogError> {
        self.expect(b'{')?;
        let mut entry = CatalogEntry {
            id: String::new(),
            name: String::new(),
            version: String::new(),
            author: String::new(),
            description: String::new(),
            icon: String::new(),
            file: String::new(),
            size: 0,
            category: String::new(),
            sha256: String::new(),
            min_os_api: 0,
            min_firmware: String::new(),
        };
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(entry);
        }
        loop {
            let key = self.parse_string()?;
            self.expect(b':')?;
            match key.as_str() {
                "id" => entry.id = self.parse_string()?,
                "name" => entry.name = self.parse_string()?,
                "version" => entry.version = self.parse_string()?,
                "author" => entry.author = self.parse_string()?,
                "description" => entry.description = self.parse_string()?,
                "icon" => entry.icon = self.parse_string()?,
                "min_os_api" => entry.min_os_api = u16::try_from(self.parse_u32()?).unwrap_or(u16::MAX),
                "min_firmware" => entry.min_firmware = self.parse_string()?,
                "file" => entry.file = self.parse_string()?,
                "size" => entry.size = self.parse_u32()?,
                "category" => entry.category = self.parse_string()?,
                "sha256" => entry.sha256 = self.parse_string()?,
                _ => self.skip_value(0)?,
            }
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(CatalogError::Malformed),
            }
        }
        Ok(entry)
    }

    fn parse_pack_entry(&mut self) -> Result<CatalogPackEntry, CatalogError> {
        self.expect(b'{')?;
        let mut entry = CatalogPackEntry {
            id: String::new(),
            kind: String::new(),
            name: String::new(),
            version: String::new(),
            author: String::new(),
            description: String::new(),
            file: String::new(),
            size: 0,
            category: String::new(),
            sha256: String::new(),
        };
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(entry);
        }
        loop {
            let key = self.parse_string()?;
            self.expect(b':')?;
            match key.as_str() {
                "id" => entry.id = self.parse_string()?,
                "kind" => entry.kind = self.parse_string()?,
                "name" => entry.name = self.parse_string()?,
                "version" => entry.version = self.parse_string()?,
                "author" => entry.author = self.parse_string()?,
                "description" => entry.description = self.parse_string()?,
                "file" => entry.file = self.parse_string()?,
                "size" => entry.size = self.parse_u32()?,
                "category" => entry.category = self.parse_string()?,
                "sha256" => entry.sha256 = self.parse_string()?,
                _ => self.skip_value(0)?,
            }
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(CatalogError::Malformed),
            }
        }
        Ok(entry)
    }
}

/// True when `catalog` is a strictly newer dotted-numeric version than
/// `installed` (`1.4.0` is newer than `1.3.0`, `1.10` is newer than `1.9`).
/// A part that is not entirely digits makes the pair incomparable, so a
/// malformed catalog version never counts as an update.
pub fn version_is_newer(installed: &str, catalog: &str) -> bool {
    fn parts(s: &str) -> Option<Vec<u32>> {
        if s.is_empty() {
            return None;
        }
        let mut out = Vec::new();
        for part in s.split('.') {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            out.push(part.parse().ok()?);
        }
        Some(out)
    }
    let (Some(have), Some(remote)) = (parts(installed), parts(catalog)) else {
        return false;
    };
    let n = have.len().max(remote.len());
    for i in 0..n {
        let a = have.get(i).copied().unwrap_or(0);
        let b = remote.get(i).copied().unwrap_or(0);
        if b > a {
            return true;
        }
        if b < a {
            return false;
        }
    }
    false
}

/// Parses a Metis Market `catalog.json` document without `serde_json`.
pub fn parse_catalog_json(input: &str) -> Result<Catalog, CatalogError> {
    let mut c = JsonCursor::new(input);
    c.expect(b'{')?;
    let mut schema = 0u32;
    let mut base_url = String::new();
    let mut apps = Vec::new();
    let mut packs = Vec::new();

    if c.peek() != Some(b'}') {
        loop {
            let key = c.parse_string()?;
            c.expect(b':')?;
            match key.as_str() {
                "schema" => schema = c.parse_u32()?,
                "base_url" => base_url = c.parse_string()?,
                "apps" => {
                    c.expect(b'[')?;
                    if c.peek() != Some(b']') {
                        loop {
                            let entry = c.parse_app_entry()?;
                            if !entry.id.is_empty() && !entry.file.is_empty() {
                                apps.push(entry);
                            }
                            match c.peek() {
                                Some(b',') => c.pos += 1,
                                Some(b']') => {
                                    c.pos += 1;
                                    break;
                                }
                                _ => return Err(CatalogError::Malformed),
                            }
                        }
                    } else {
                        c.pos += 1;
                    }
                }
                "packs" => {
                    c.expect(b'[')?;
                    if c.peek() != Some(b']') {
                        loop {
                            let entry = c.parse_pack_entry()?;
                            let kind_ok =
                                entry.is_lang()
                                    || entry.is_theme()
                                    || entry.is_wallpaper()
                                    || entry.is_emoji();
                            if !entry.id.is_empty() && !entry.file.is_empty() && kind_ok {
                                packs.push(entry);
                            }
                            match c.peek() {
                                Some(b',') => c.pos += 1,
                                Some(b']') => {
                                    c.pos += 1;
                                    break;
                                }
                                _ => return Err(CatalogError::Malformed),
                            }
                        }
                    } else {
                        c.pos += 1;
                    }
                }
                _ => c.skip_value(0)?,
            }
            match c.peek() {
                Some(b',') => c.pos += 1,
                Some(b'}') => break,
                _ => return Err(CatalogError::Malformed),
            }
        }
    }

    if schema != 1 && schema != 2 {
        return Err(CatalogError::UnsupportedSchema);
    }
    let cat = Catalog {
        schema,
        base_url,
        apps,
        packs,
    };
    catalog_requires_content_hashes(&cat)?;
    Ok(cat)
}
