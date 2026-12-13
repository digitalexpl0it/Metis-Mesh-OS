//! `no_std` MeshCore LoRa packet framing, Node Adverts, dedup cache, and radio presets.
//!
//! Wire format follows the MeshCore v1 LoRa specification:
//! ```text
//! header (1) | [transport_codes (4)] | path_len (1) | path[path_len] | payload[...]
//! ```
//! * `header` bits `0..2`: [`RouteType`] (`TransportFlood=0, Flood=1, Direct=2, TransportDirect=3`)
//! * `header` bits `2..6`: [`PayloadType`] (`Req=0, Response=1, TxtMsg=2, Ack=3, Advert=4, GrpTxt=5, ...`)
//! * `header` bits `6..8`: payload version (`0 = v1`)

use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit, generic_array::GenericArray};
use alloc::string::String;
use alloc::vec::Vec;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

use crate::identity::NodeIdentity;

/// Maximum LoRa payload size supported by SX1262.
pub const MAX_PACKET_LEN: usize = 255;
/// Maximum routing path length in a MeshCore packet.
pub const MAX_PATH_LEN: usize = 64;
/// Standard MeshCore LoRa private sync word (SX1262 register 0x0740..0x0741 = 0x1424 for 0x12).
pub const MESHCORE_SYNC_WORD: u8 = 0x12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RouteType {
    TransportFlood = 0,
    Flood = 1,
    Direct = 2,
    TransportDirect = 3,
}

impl RouteType {
    pub fn from_u8(v: u8) -> Self {
        match v & 0x03 {
            0 => Self::TransportFlood,
            1 => Self::Flood,
            2 => Self::Direct,
            _ => Self::TransportDirect,
        }
    }

    pub fn has_transport_codes(self) -> bool {
        matches!(self, Self::TransportFlood | Self::TransportDirect)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PayloadType {
    Req = 0,
    Response = 1,
    TxtMsg = 2,
    Ack = 3,
    Advert = 4,
    GrpTxt = 5,
    GrpData = 6,
    AnonReq = 7,
    Path = 8,
    Trace = 9,
    Multipart = 10,
    Control = 11,
    RawCustom = 15,
}

impl PayloadType {
    pub fn from_u8(v: u8) -> Self {
        match v & 0x0F {
            0 => Self::Req,
            1 => Self::Response,
            2 => Self::TxtMsg,
            3 => Self::Ack,
            4 => Self::Advert,
            5 => Self::GrpTxt,
            6 => Self::GrpData,
            7 => Self::AnonReq,
            8 => Self::Path,
            9 => Self::Trace,
            10 => Self::Multipart,
            11 => Self::Control,
            _ => Self::RawCustom,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketError {
    TooShort,
    TooLong,
    PathTooLong,
    UnsupportedVersion(u8),
}

/// Decoded MeshCore LoRa packet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Packet {
    pub route: RouteType,
    pub payload_type: PayloadType,
    pub version: u8,
    pub transport_codes: Option<[u16; 2]>,
    pub path: Vec<u8>,
    /// Path hash size in bytes (`1..=3`). Encoded in the high bits of `path_len`.
    pub path_hash_size: u8,
    pub payload: Vec<u8>,
}

impl Packet {
    pub fn new(route: RouteType, payload_type: PayloadType, payload: Vec<u8>) -> Self {
        Self {
            route,
            payload_type,
            version: 0,
            transport_codes: None,
            path: Vec::new(),
            path_hash_size: 1,
            payload,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, PacketError> {
        let hash_size = usize::from(self.path_hash_size.clamp(1, 3));
        if !self.path.is_empty() && self.path.len() % hash_size != 0 {
            return Err(PacketError::PathTooLong);
        }
        let hop_count = if self.path.is_empty() {
            0
        } else {
            self.path.len() / hash_size
        };
        if hop_count > 0x3F || self.path.len() > MAX_PATH_LEN {
            return Err(PacketError::PathTooLong);
        }
        let extra = if self.route.has_transport_codes() { 4 } else { 0 };
        let total = 1 + extra + 1 + self.path.len() + self.payload.len();
        if total > MAX_PACKET_LEN {
            return Err(PacketError::TooLong);
        }
        let mut out = Vec::with_capacity(total);
        let header = (self.route as u8 & 0x03)
            | ((self.payload_type as u8 & 0x0F) << 2)
            | ((self.version & 0x03) << 6);
        out.push(header);
        if self.route.has_transport_codes() {
            let codes = self.transport_codes.unwrap_or([0, 0]);
            out.extend_from_slice(&codes[0].to_le_bytes());
            out.extend_from_slice(&codes[1].to_le_bytes());
        }
        // MeshCore v1.12+: bits 6..8 = hash_size-1, bits 0..6 = hop count.
        let path_len_byte = (((hash_size - 1) as u8) << 6) | (hop_count as u8);
        out.push(path_len_byte);
        out.extend_from_slice(&self.path);
        out.extend_from_slice(&self.payload);
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, PacketError> {
        if bytes.len() < 2 {
            return Err(PacketError::TooShort);
        }
        if bytes.len() > MAX_PACKET_LEN {
            return Err(PacketError::TooLong);
        }
        let header = bytes[0];
        let route = RouteType::from_u8(header & 0x03);
        let payload_type = PayloadType::from_u8((header >> 2) & 0x0F);
        let version = (header >> 6) & 0x03;
        if version != 0 {
            return Err(PacketError::UnsupportedVersion(version));
        }

        let mut pos = 1;
        let transport_codes = if route.has_transport_codes() {
            if bytes.len() < pos + 4 + 1 {
                return Err(PacketError::TooShort);
            }
            let c0 = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]);
            let c1 = u16::from_le_bytes([bytes[pos + 2], bytes[pos + 3]]);
            pos += 4;
            Some([c0, c1])
        } else {
            None
        };

        let path_len_raw = bytes[pos];
        pos += 1;
        // MeshCore v1.12+ multi-byte path hash encoding:
        // bits 6..8 = hash_size - 1 (0 => 1 B, 1 => 2 B, 2 => 3 B; 3 is reserved)
        // bits 0..6 = hop count
        let hash_mode = path_len_raw >> 6;
        if hash_mode == 3 {
            return Err(PacketError::PathTooLong);
        }
        let hash_size = usize::from(hash_mode) + 1;
        let hop_count = usize::from(path_len_raw & 0x3F);
        let path_byte_len = hop_count * hash_size;
        if path_byte_len > MAX_PATH_LEN {
            return Err(PacketError::PathTooLong);
        }
        if bytes.len() < pos + path_byte_len {
            return Err(PacketError::TooShort);
        }
        let path = bytes[pos..pos + path_byte_len].to_vec();
        pos += path_byte_len;
        let payload = bytes[pos..].to_vec();

        Ok(Self {
            route,
            payload_type,
            version,
            transport_codes,
            path,
            path_hash_size: hash_size as u8,
            payload,
        })
    }

    /// 8-byte duplicate-suppression hash over `(payload_type, payload)`.
    pub fn dedup_hash(&self) -> [u8; 8] {
        let mut h = Sha256::new();
        h.update([self.payload_type as u8]);
        h.update(&self.payload);
        let digest = h.finalize();
        let mut out = [0u8; 8];
        out.copy_from_slice(&digest[..8]);
        out
    }
}

/// Fixed-size ring buffer for duplicate packet suppression.
pub struct DedupCache<const N: usize = 64> {
    entries: [[u8; 8]; N],
    len: usize,
    cursor: usize,
}

impl<const N: usize> DedupCache<N> {
    pub const fn new() -> Self {
        Self {
            entries: [[0u8; 8]; N],
            len: 0,
            cursor: 0,
        }
    }

    /// Returns `true` if `hash` was already seen; otherwise records it and returns `false`.
    pub fn check_and_insert(&mut self, hash: [u8; 8]) -> bool {
        for i in 0..self.len {
            if self.entries[i] == hash {
                return true;
            }
        }
        self.entries[self.cursor] = hash;
        self.cursor = (self.cursor + 1) % N;
        if self.len < N {
            self.len += 1;
        }
        false
    }
}

impl<const N: usize> Default for DedupCache<N> {
    fn default() -> Self {
        Self::new()
    }
}

/// MeshCore node role advertised in `app_data` flags (bits 0..4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum NodeRole {
    Chat = 1,
    Repeater = 2,
    RoomServer = 3,
    Sensor = 4,
}

impl NodeRole {
    pub fn from_u8(v: u8) -> Self {
        match v & 0x0F {
            2 => Self::Repeater,
            3 => Self::RoomServer,
            4 => Self::Sensor,
            _ => Self::Chat,
        }
    }
}

const ADV_FLAG_HAS_LOCATION: u8 = 0x10;
const ADV_FLAG_HAS_FEATURE1: u8 = 0x20; // 2 bytes after lat/lon
const ADV_FLAG_HAS_FEATURE2: u8 = 0x40; // 2 bytes after feature1
const ADV_FLAG_HAS_NAME: u8 = 0x80;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdvertError {
    TooShort,
    BadSignature,
    BadAppData,
}

/// Verified MeshCore Node Advert payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeAdvert {
    pub public_key: [u8; 32],
    pub timestamp: u32,
    pub role: NodeRole,
    /// Latitude/longitude in `degrees * 1_000_000` (if shared).
    pub location_e6: Option<(i32, i32)>,
    pub name: String,
}

impl NodeAdvert {
    /// Builds and Ed25519-signs a MeshCore Node Advert payload.
    pub fn build_signed(
        identity: &NodeIdentity,
        timestamp: u32,
        role: NodeRole,
        name: &str,
        location_e6: Option<(i32, i32)>,
    ) -> Vec<u8> {
        let mut flags = (role as u8) & 0x0F;
        if location_e6.is_some() {
            flags |= ADV_FLAG_HAS_LOCATION;
        }
        let trimmed_name = truncate_utf8(name, 32);
        if !trimmed_name.is_empty() {
            flags |= ADV_FLAG_HAS_NAME;
        }

        let mut app_data = Vec::with_capacity(1 + 8 + trimmed_name.len());
        app_data.push(flags);
        if let Some((lat, lon)) = location_e6 {
            app_data.extend_from_slice(&lat.to_le_bytes());
            app_data.extend_from_slice(&lon.to_le_bytes());
        }
        if !trimmed_name.is_empty() {
            app_data.extend_from_slice(trimmed_name.as_bytes());
        }

        let pk = identity.public_key_bytes();
        let mut signed_msg = Vec::with_capacity(32 + 4 + app_data.len());
        signed_msg.extend_from_slice(&pk);
        signed_msg.extend_from_slice(&timestamp.to_le_bytes());
        signed_msg.extend_from_slice(&app_data);
        let sig = identity.sign(&signed_msg);

        let mut payload = Vec::with_capacity(32 + 4 + 64 + app_data.len());
        payload.extend_from_slice(&pk);
        payload.extend_from_slice(&timestamp.to_le_bytes());
        payload.extend_from_slice(&sig);
        payload.extend_from_slice(&app_data);
        payload
    }

    /// Parses and cryptographically verifies a received MeshCore Node Advert payload.
    pub fn parse_and_verify(payload: &[u8]) -> Result<Self, AdvertError> {
        if payload.len() < 32 + 4 + 64 + 1 {
            return Err(AdvertError::TooShort);
        }
        let mut pk = [0u8; 32];
        pk.copy_from_slice(&payload[0..32]);
        let timestamp = u32::from_le_bytes([payload[32], payload[33], payload[34], payload[35]]);
        let mut sig = [0u8; 64];
        sig.copy_from_slice(&payload[36..100]);
        let app_data = &payload[100..];

        let mut signed_msg = Vec::with_capacity(32 + 4 + app_data.len());
        signed_msg.extend_from_slice(&pk);
        signed_msg.extend_from_slice(&timestamp.to_le_bytes());
        signed_msg.extend_from_slice(app_data);
        if !NodeIdentity::verify(&pk, &signed_msg, &sig) {
            return Err(AdvertError::BadSignature);
        }

        let flags = app_data[0];
        let role = NodeRole::from_u8(flags);
        let mut pos = 1;
        let location_e6 = if (flags & ADV_FLAG_HAS_LOCATION) != 0 {
            if app_data.len() < pos + 8 {
                return Err(AdvertError::BadAppData);
            }
            let lat = i32::from_le_bytes([
                app_data[pos],
                app_data[pos + 1],
                app_data[pos + 2],
                app_data[pos + 3],
            ]);
            let lon = i32::from_le_bytes([
                app_data[pos + 4],
                app_data[pos + 5],
                app_data[pos + 6],
                app_data[pos + 7],
            ]);
            pos += 8;
            Some((lat, lon))
        } else {
            None
        };

        // MeshCore payloads.md: optional feature1 (2 B) then feature2 (2 B) before name.
        if (flags & ADV_FLAG_HAS_FEATURE1) != 0 {
            if app_data.len() < pos + 2 {
                return Err(AdvertError::BadAppData);
            }
            pos += 2;
        }
        if (flags & ADV_FLAG_HAS_FEATURE2) != 0 {
            if app_data.len() < pos + 2 {
                return Err(AdvertError::BadAppData);
            }
            pos += 2;
        }

        let name = if (flags & ADV_FLAG_HAS_NAME) != 0 && pos < app_data.len() {
            // Lossy: some firmwares truncate mid-codepoint when location fills appdata.
            String::from(
                alloc::string::String::from_utf8_lossy(&app_data[pos..])
                    .trim_end_matches('\0')
                    .trim(),
            )
        } else {
            String::new()
        };

        Ok(Self {
            public_key: pk,
            timestamp,
            role,
            location_e6,
            name,
        })
    }
}

/// LoRa radio modulation configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RadioConfig {
    pub freq_hz: u32,
    /// Bandwidth in Hz (e.g. `62_500`, `125_000`, `250_000`).
    pub bw_hz: u32,
    /// Spreading factor (`5..=12`).
    pub sf: u8,
    /// Coding rate denominator (`5` = 4/5, `6` = 4/6, `7` = 4/7, `8` = 4/8).
    pub cr: u8,
    /// TX power in dBm (`-9..=22`).
    pub tx_dbm: i8,
    pub preamble_len: u16,
    pub sync_word: u8,
}

impl RadioConfig {
    /// US/Canada MeshCore default: 910.525 MHz, BW 62.5 kHz, SF7, CR 4/5, +22 dBm.
    pub const fn us_canada() -> Self {
        Self {
            freq_hz: 910_525_000,
            bw_hz: 62_500,
            sf: 7,
            cr: 5,
            tx_dbm: 22,
            preamble_len: 16,
            sync_word: MESHCORE_SYNC_WORD,
        }
    }

    /// EU/UK MeshCore default: 869.525 MHz, BW 62.5 kHz, SF8, CR 4/5, +14 dBm.
    pub const fn eu_uk() -> Self {
        Self {
            freq_hz: 869_525_000,
            bw_hz: 62_500,
            sf: 8,
            cr: 5,
            tx_dbm: 14,
            preamble_len: 16,
            sync_word: MESHCORE_SYNC_WORD,
        }
    }

    /// AU/NZ MeshCore default: 915.800 MHz, BW 250 kHz, SF11, CR 4/5, +22 dBm.
    pub const fn au_nz() -> Self {
        Self {
            freq_hz: 915_800_000,
            bw_hz: 250_000,
            sf: 11,
            cr: 5,
            tx_dbm: 22,
            preamble_len: 16,
            sync_word: MESHCORE_SYNC_WORD,
        }
    }

    /// Approximate LoRa time-on-air in milliseconds for a packet of `payload_bytes`.
    pub fn estimate_airtime_ms(&self, payload_bytes: usize) -> u32 {
        let sf = u32::from(self.sf.clamp(5, 12));
        let bw = self.bw_hz.max(7_800);
        // Symbol duration in microseconds: (2^SF * 1_000_000) / BW
        let t_sym_us = ((1u64 << sf) * 1_000_000) / u64::from(bw);
        let preamble_us = (u64::from(self.preamble_len) * 4 + 17) * t_sym_us / 4;
        let cr_num = u64::from(self.cr.clamp(5, 8));
        let payload_syms = 8 + ((payload_bytes as u64 * 8) / (4 * u64::from(sf)).max(1)) * cr_num;
        let total_us = preamble_us + payload_syms * t_sym_us;
        ((total_us + 999) / 1000).max(1) as u32
    }

    /// Parse LoRa radio parameters from the string fields stored in [`crate::settings::Settings`].
    /// Any malformed or out-of-range field falls back to the US/Canada MeshCore default.
    pub fn from_settings(
        freq_mhz: &str,
        bw_khz: &str,
        sf_val: &str,
        cr_val: &str,
        tx_dbm_str: &str,
    ) -> Self {
        let mut cfg = Self::us_canada();
        if let Some(hz) = parse_decimal_scaled(freq_mhz, 1_000_000) {
            if (150_000_000..=960_000_000).contains(&hz) {
                cfg.freq_hz = hz;
            }
        }
        if let Some(bw) = parse_decimal_scaled(bw_khz, 1_000) {
            if (7_800..=500_000).contains(&bw) {
                cfg.bw_hz = bw;
            }
        }
        if let Ok(sf) = sf_val.trim().parse::<u8>() {
            if (5..=12).contains(&sf) {
                cfg.sf = sf;
            }
        }
        if let Ok(cr) = cr_val.trim().parse::<u8>() {
            if (5..=8).contains(&cr) {
                cfg.cr = cr;
            }
        }
        if let Ok(dbm) = tx_dbm_str.trim().parse::<i8>() {
            cfg.tx_dbm = dbm.clamp(-9, 22);
        }
        cfg
    }
}

/// Parse a positive decimal string like `"910.525"` or `"62.5"` into `value * scale`
/// without floating-point rounding drift.
fn parse_decimal_scaled(s: &str, scale: u32) -> Option<u32> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let mut parts = s.split('.');
    let whole_str = parts.next()?;
    let frac_str = parts.next();
    if parts.next().is_some() {
        return None;
    }
    let whole: u64 = whole_str.parse().ok()?;
    let mut result = whole.checked_mul(u64::from(scale))?;
    if let Some(frac) = frac_str {
        if !frac.is_empty() {
            let mut frac_scale = u64::from(scale);
            for b in frac.bytes() {
                if !b.is_ascii_digit() {
                    return None;
                }
                frac_scale /= 10;
                if frac_scale == 0 {
                    break;
                }
                result = result.checked_add(u64::from(b - b'0') * frac_scale)?;
            }
        }
    }
    u32::try_from(result).ok()
}

/// Standard MeshCore `#Public` 16-byte AES-128 channel secret (`izOH6cXN6mrJ5e26oRXNcg==`).
pub const PUBLIC_CHANNEL_KEY: [u8; 16] = [
    0x8b, 0x33, 0x87, 0xe9, 0xc5, 0xcd, 0xea, 0x6a,
    0xc9, 0xe5, 0xed, 0xba, 0xa1, 0x15, 0xcd, 0x72,
];

/// A 16-byte MeshCore group/channel secret (AES-128 key + HMAC-SHA256 key).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ChannelSecret(pub [u8; 16]);

impl core::fmt::Debug for ChannelSecret {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("ChannelSecret(<redacted>)")
    }
}

impl ChannelSecret {
    /// The global MeshCore `#Public` channel secret.
    pub const fn public() -> Self {
        Self(PUBLIC_CHANNEL_KEY)
    }

    /// Derive a MeshCore `#hashtag` channel secret: `SHA-256("#name")[0..16]`.
    /// If `name` does not start with `#`, `#` is automatically prepended.
    pub fn from_hashtag(name: &str) -> Self {
        let mut h = Sha256::new();
        if !name.starts_with('#') {
            h.update(b"#");
        }
        h.update(name.as_bytes());
        let digest = h.finalize();
        let mut key = [0u8; 16];
        key.copy_from_slice(&digest[..16]);
        Self(key)
    }

    /// 1-byte MeshCore channel hash (`SHA-256(secret)[0]`).
    pub fn channel_hash(&self) -> u8 {
        let digest = Sha256::digest(self.0);
        digest[0]
    }

    /// Parses a 32-character hex string (ignoring spaces/colons) into a 16-byte secret.
    pub fn from_hex(hex: &str) -> Option<Self> {
        let mut nibbles = [0u8; 32];
        let mut count = 0usize;
        for b in hex.bytes() {
            if b == b' ' || b == b':' || b == b'-' {
                continue;
            }
            let val = match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                b'A'..=b'F' => b - b'A' + 10,
                _ => return None,
            };
            if count >= 32 {
                return None;
            }
            nibbles[count] = val;
            count += 1;
        }
        if count != 32 {
            return None;
        }
        let mut key = [0u8; 16];
        for i in 0..16 {
            key[i] = (nibbles[i * 2] << 4) | nibbles[i * 2 + 1];
        }
        Some(Self(key))
    }

    /// MeshCore channel invite URI. Hashtag/Public omit the key; private includes 32-hex PSK.
    pub fn invite_uri(name: &str, secret_hex: &str, is_private: bool) -> String {
        if is_private && secret_hex.len() == 32 {
            let mut out = String::from("meshcore://channel/");
            out.push_str(name);
            out.push('/');
            out.push_str(secret_hex);
            out
        } else {
            let mut out = String::from("meshcore://channel/");
            out.push_str(name);
            out
        }
    }

    /// Encodes this 16-byte secret as 32 lowercase hex characters.
    pub fn to_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(32);
        for &b in &self.0 {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupMsgError {
    TooShort,
    BadChannelHash,
    BadPadding,
    BadMac,
    InvalidUtf8,
}

/// Decoded MeshCore `PayloadType::GrpTxt` channel message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupMessage {
    pub timestamp: u32,
    pub txt_type: u8,
    pub sender: String,
    pub body: String,
}

impl GroupMessage {
    /// Encrypt into MeshCore `GrpTxt` wire payload:
    /// `channel_hash (1) | mac (2) | aes128_ecb_ciphertext (N * 16)`.
    pub fn encrypt(&self, secret: &ChannelSecret) -> Vec<u8> {
        let mut plain = Vec::with_capacity(64);
        plain.extend_from_slice(&self.timestamp.to_le_bytes());
        plain.push(self.txt_type);
        let sender = truncate_utf8(&self.sender, 32);
        if !sender.is_empty() {
            plain.extend_from_slice(sender.as_bytes());
            plain.extend_from_slice(b": ");
        }
        let max_body = 140usize.saturating_sub(plain.len());
        let body = truncate_utf8(&self.body, max_body);
        plain.extend_from_slice(body.as_bytes());

        // Zero-pad to a multiple of 16 bytes (AES block size).
        let rem = plain.len() % 16;
        if rem != 0 {
            plain.resize(plain.len() + (16 - rem), 0u8);
        } else if plain.is_empty() {
            plain.resize(16, 0u8);
        }

        let cipher = aes::Aes128::new(GenericArray::from_slice(&secret.0));
        for chunk in plain.chunks_exact_mut(16) {
            cipher.encrypt_block(GenericArray::from_mut_slice(chunk));
        }

        let mac = compute_group_mac(&secret.0, &plain);
        let mut out = Vec::with_capacity(1 + 2 + plain.len());
        out.push(secret.channel_hash());
        out.extend_from_slice(&mac);
        out.extend_from_slice(&plain);
        out
    }

    /// Decrypt and authenticate a MeshCore `GrpTxt` wire payload against `secret`.
    pub fn decrypt(payload: &[u8], secret: &ChannelSecret) -> Result<Self, GroupMsgError> {
        if payload.len() < 1 + 2 + 16 {
            return Err(GroupMsgError::TooShort);
        }
        if payload[0] != secret.channel_hash() {
            return Err(GroupMsgError::BadChannelHash);
        }
        let mac = &payload[1..3];
        let ciphertext = &payload[3..];
        if ciphertext.len() % 16 != 0 {
            return Err(GroupMsgError::BadPadding);
        }
        let expected_mac = compute_group_mac(&secret.0, ciphertext);
        if mac[0] != expected_mac[0] || mac[1] != expected_mac[1] {
            return Err(GroupMsgError::BadMac);
        }

        let mut plain = ciphertext.to_vec();
        let cipher = aes::Aes128::new(GenericArray::from_slice(&secret.0));
        for chunk in plain.chunks_exact_mut(16) {
            cipher.decrypt_block(GenericArray::from_mut_slice(chunk));
        }
        if plain.len() < 5 {
            return Err(GroupMsgError::TooShort);
        }
        let timestamp = u32::from_le_bytes([plain[0], plain[1], plain[2], plain[3]]);
        let txt_type = plain[4];
        // Strip trailing NUL padding.
        let text_bytes = &plain[5..];
        let end = text_bytes
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(text_bytes.len());
        let text = core::str::from_utf8(&text_bytes[..end])
            .map_err(|_| GroupMsgError::InvalidUtf8)?;

        let (sender, body) = match text.split_once(": ") {
            Some((s, b)) => (String::from(s), String::from(b)),
            None => (String::from("Node"), String::from(text)),
        };

        Ok(Self {
            timestamp,
            txt_type,
            sender,
            body,
        })
    }
}

fn compute_group_mac(key: &[u8; 16], ciphertext: &[u8]) -> [u8; 2] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC accepts 16-byte key");
    mac.update(ciphertext);
    let tag = mac.finalize().into_bytes();
    [tag[0], tag[1]]
}

/// A named MeshCore LoRa community preset matching the Settings UI picker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommunityPreset {
    pub name: &'static str,
    pub freq_mhz: &'static str,
    pub bw_khz: &'static str,
    pub sf_val: &'static str,
    pub cr_val: &'static str,
    pub tx_dbm_str: &'static str,
}

/// Resolve the recommended MeshCore community preset for a GPS coordinate `(lat_deg, lon_deg)`.
///
/// Bounding boxes are ordered from most-specific regional communities to broadest country/continent
/// fallbacks so e.g. Southern California selects `SoCal (927.875)` while the rest of the US/Canada
/// selects `USA/Canada (Rec)`.
pub fn preset_for_location(lat_deg: f64, lon_deg: f64) -> Option<CommunityPreset> {
    if !lat_deg.is_finite() || !lon_deg.is_finite() {
        return None;
    }
    if !(lat_deg >= -90.0 && lat_deg <= 90.0 && lon_deg >= -180.0 && lon_deg <= 180.0) {
        return None;
    }

    // 1. Southern California (LA, OC, San Diego, Inland Empire, Santa Barbara)
    if (32.5..=35.8).contains(&lat_deg) && (-120.7..=-114.1).contains(&lon_deg) {
        return Some(CommunityPreset {
            name: "SoCal (927.875)",
            freq_mhz: "927.875",
            bw_khz: "62.5",
            sf_val: "7",
            cr_val: "5",
            tx_dbm_str: "22",
        });
    }
    // 2. Australia (Victoria)
    if (-39.2..=-34.0).contains(&lat_deg) && (140.9..=150.0).contains(&lon_deg) {
        return Some(CommunityPreset {
            name: "Australia (Victoria)",
            freq_mhz: "916.575",
            bw_khz: "62.5",
            sf_val: "7",
            cr_val: "8",
            tx_dbm_str: "22",
        });
    }
    // 3. Australia (NSW / QLD)
    if (-37.5..=-10.5).contains(&lat_deg) && (141.0..=153.7).contains(&lon_deg) {
        return Some(CommunityPreset {
            name: "Australia (NSW/QLD)",
            freq_mhz: "915.800",
            bw_khz: "62.5",
            sf_val: "7",
            cr_val: "5",
            tx_dbm_str: "22",
        });
    }
    // 4. USA / Canada (Recommended)
    if (24.5..=72.0).contains(&lat_deg) && (-168.0..=-52.0).contains(&lon_deg) {
        return Some(CommunityPreset {
            name: "USA/Canada (Rec)",
            freq_mhz: "910.525",
            bw_khz: "62.5",
            sf_val: "7",
            cr_val: "5",
            tx_dbm_str: "22",
        });
    }
    // 5. New Zealand (Recommended)
    if (-47.5..=-34.0).contains(&lat_deg) && (166.0..=179.0).contains(&lon_deg) {
        return Some(CommunityPreset {
            name: "New Zealand (Rec)",
            freq_mhz: "917.375",
            bw_khz: "250.0",
            sf_val: "11",
            cr_val: "5",
            tx_dbm_str: "22",
        });
    }
    // 6. Australia (Recommended fallback)
    if (-44.0..=-10.0).contains(&lat_deg) && (112.0..=154.0).contains(&lon_deg) {
        return Some(CommunityPreset {
            name: "Australia (Rec)",
            freq_mhz: "915.800",
            bw_khz: "250.0",
            sf_val: "10",
            cr_val: "5",
            tx_dbm_str: "22",
        });
    }
    // 7. EU / UK (Narrow)
    if (35.0..=71.0).contains(&lat_deg) && (-11.0..=40.0).contains(&lon_deg) {
        return Some(CommunityPreset {
            name: "EU/UK (Narrow)",
            freq_mhz: "869.618",
            bw_khz: "62.5",
            sf_val: "8",
            cr_val: "8",
            tx_dbm_str: "14",
        });
    }
    None
}

impl Default for RadioConfig {
    fn default() -> Self {
        Self::us_canada()
    }
}

fn truncate_utf8(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

// ============================================================================
// MeshCore Active Node Discovery (PayloadType::Control = 11)
// ============================================================================

/// Control packet sub-type (upper nibble) for `NODE_DISCOVER_REQ`.
pub const CTRL_SUBTYPE_DISCOVER_REQ: u8 = 0x80;
/// Control packet sub-type (upper nibble) for `NODE_DISCOVER_RESP`.
pub const CTRL_SUBTYPE_DISCOVER_RESP: u8 = 0x90;

/// Type-filter bitmask bits for `NodeDiscoverReq::type_filter`.
pub const DISCOVER_TYPE_CHAT: u8 = 1 << 1;
pub const DISCOVER_TYPE_REPEATER: u8 = 1 << 2;
pub const DISCOVER_TYPE_ROOM: u8 = 1 << 3;
pub const DISCOVER_TYPE_SENSOR: u8 = 1 << 4;
pub const DISCOVER_TYPE_ALL: u8 =
    DISCOVER_TYPE_CHAT | DISCOVER_TYPE_REPEATER | DISCOVER_TYPE_ROOM | DISCOVER_TYPE_SENSOR;

/// MeshCore `NODE_DISCOVER_REQ` control payload (`RouteType::Direct`, `PayloadType::Control`).
///
/// Wire format:
/// `[0x80 | prefix_only(bit0), type_filter, tag(4 LE), optional since(4 LE)]`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeDiscoverReq {
    pub prefix_only: bool,
    pub type_filter: u8,
    pub tag: u32,
    pub since: Option<u32>,
}

impl NodeDiscoverReq {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(if self.since.is_some() { 10 } else { 6 });
        out.push(CTRL_SUBTYPE_DISCOVER_REQ | u8::from(self.prefix_only));
        out.push(self.type_filter);
        out.extend_from_slice(&self.tag.to_le_bytes());
        if let Some(s) = self.since {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < 6 || (data[0] & 0xF0) != CTRL_SUBTYPE_DISCOVER_REQ {
            return None;
        }
        let prefix_only = (data[0] & 0x01) != 0;
        let type_filter = data[1];
        let tag = u32::from_le_bytes([data[2], data[3], data[4], data[5]]);
        let since = if data.len() >= 10 {
            Some(u32::from_le_bytes([data[6], data[7], data[8], data[9]]))
        } else {
            None
        };
        Some(Self {
            prefix_only,
            type_filter,
            tag,
            since,
        })
    }
}

/// MeshCore `NODE_DISCOVER_RESP` control payload (`RouteType::Direct`, `PayloadType::Control`).
///
/// Wire format:
/// `[0x90 | node_type(4 bits), remote_snr_q4(i8), tag(4 LE), pubkey(8 or 32 bytes)]`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeDiscoverResp {
    /// MeshCore node type (`1` = Chat, `2` = Repeater, `3` = Room, `4` = Sensor).
    pub node_type: u8,
    /// Remote node's RX SNR of our request, in quarter-dB (`value / 4` dB).
    pub remote_snr_q4: i8,
    /// Echoed 32-bit scan tag from `NodeDiscoverReq`.
    pub tag: u32,
    /// 8-byte pubkey prefix or full 32-byte Ed25519 public key.
    pub pubkey: Vec<u8>,
}

impl NodeDiscoverResp {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(6 + self.pubkey.len());
        out.push(CTRL_SUBTYPE_DISCOVER_RESP | (self.node_type & 0x0F));
        out.push(self.remote_snr_q4 as u8);
        out.extend_from_slice(&self.tag.to_le_bytes());
        out.extend_from_slice(&self.pubkey);
        out
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < 14 || (data[0] & 0xF0) != CTRL_SUBTYPE_DISCOVER_RESP {
            return None;
        }
        let node_type = data[0] & 0x0F;
        let remote_snr_q4 = data[1] as i8;
        let tag = u32::from_le_bytes([data[2], data[3], data[4], data[5]]);
        let key_len = if data.len() >= 38 { 32 } else { 8 };
        let pubkey = data[6..6 + key_len].to_vec();
        Some(Self {
            node_type,
            remote_snr_q4,
            tag,
            pubkey,
        })
    }

    /// Remote SNR in whole dB (rounded toward zero).
    pub fn remote_snr_db(&self) -> i32 {
        (self.remote_snr_q4 as i32) / 4
    }
}

// ============================================================================
// MeshCore Repeater Admin (AnonReq login, Req/Response, CliData DM)
// ============================================================================

pub const RESP_SERVER_LOGIN_OK: u8 = 0x00; // mirrored from MeshCore simple_repeater
pub const REQ_TYPE_GET_STATUS: u8 = 0x01;
pub const REQ_TYPE_GET_ACCESS_LIST: u8 = 0x05;
pub const REQ_TYPE_GET_NEIGHBOURS: u8 = 0x06;
pub const TXT_TYPE_PLAIN: u8 = 0x00;
pub const TXT_TYPE_CLI_DATA: u8 = 0x01;
pub const TXT_TYPE_CLI_CMD: u8 = 0x03;

/// Plaintext body of a repeater/sensor login AnonReq (before encrypt-then-MAC).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnonLoginPlain {
    pub timestamp: u32,
    pub password: String,
}

impl AnonLoginPlain {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + self.password.len() + 1);
        out.extend_from_slice(&self.timestamp.to_le_bytes());
        out.extend_from_slice(self.password.as_bytes());
        out.push(0); // MeshCore treats password as a C string
        out
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < 4 {
            return None;
        }
        let timestamp = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let pass_bytes = &data[4..];
        let end = pass_bytes.iter().position(|&b| b == 0).unwrap_or(pass_bytes.len());
        let password = String::from_utf8_lossy(&pass_bytes[..end]).into_owned();
        Some(Self { timestamp, password })
    }
}

/// Builds a full AnonReq payload: `dest_hash | sender_pubkey[32] | mac|ciphertext`.
pub fn encode_anon_login_payload(
    dest_hash: u8,
    sender_pubkey: &[u8; 32],
    shared_secret: &[u8; 32],
    plain: &AnonLoginPlain,
) -> Vec<u8> {
    let enc = crate::mesh_crypto::encrypt_then_mac(shared_secret, &plain.encode());
    let mut out = Vec::with_capacity(1 + 32 + enc.len());
    out.push(dest_hash);
    out.extend_from_slice(sender_pubkey);
    out.extend_from_slice(&enc);
    out
}

/// Parsed login-OK response plaintext (after MAC-then-decrypt).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoginOkResponse {
    pub server_timestamp: u32,
    pub is_admin: bool,
    pub permissions: u8,
    pub firmware_ver_level: u8,
}

impl LoginOkResponse {
    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < 8 {
            return None;
        }
        if data[4] != RESP_SERVER_LOGIN_OK {
            return None;
        }
        let permissions = data.get(7).copied().unwrap_or(0);
        // Repeater: byte6 == 1 for admin. Also accept ACL role ADMIN (low 2 bits == 3).
        // Do NOT treat room-server guest marker (byte6 == 2) as admin.
        let is_admin = data.get(6).copied().unwrap_or(0) == 1 || (permissions & 0x03) == 3;
        Some(Self {
            server_timestamp: u32::from_le_bytes([data[0], data[1], data[2], data[3]]),
            is_admin,
            permissions,
            firmware_ver_level: data.get(12).copied().unwrap_or(0),
        })
    }
}

/// Encrypted peer datagram header fields shared by Req / Response / TxtMsg payloads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerDatagram {
    pub dest_hash: u8,
    pub src_hash: u8,
    pub mac_and_cipher: Vec<u8>,
}

impl PeerDatagram {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(2 + self.mac_and_cipher.len());
        out.push(self.dest_hash);
        out.push(self.src_hash);
        out.extend_from_slice(&self.mac_and_cipher);
        out
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < 2 + 2 + 16 {
            return None;
        }
        Some(Self {
            dest_hash: data[0],
            src_hash: data[1],
            mac_and_cipher: data[2..].to_vec(),
        })
    }

    pub fn seal(
        dest_hash: u8,
        src_hash: u8,
        shared_secret: &[u8; 32],
        plaintext: &[u8],
    ) -> Self {
        Self {
            dest_hash,
            src_hash,
            mac_and_cipher: crate::mesh_crypto::encrypt_then_mac(shared_secret, plaintext),
        }
    }

    pub fn open(&self, shared_secret: &[u8; 32]) -> Result<Vec<u8>, crate::mesh_crypto::MeshCryptoError> {
        crate::mesh_crypto::mac_then_decrypt(shared_secret, &self.mac_and_cipher)
    }
}

/// Plaintext for `PayloadType::Req` after decrypt: `timestamp | req_type | data…`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeReqPlain {
    pub timestamp: u32,
    pub req_type: u8,
    pub data: Vec<u8>,
}

impl NodeReqPlain {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(5 + self.data.len());
        out.extend_from_slice(&self.timestamp.to_le_bytes());
        out.push(self.req_type);
        out.extend_from_slice(&self.data);
        out
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < 5 {
            return None;
        }
        Some(Self {
            timestamp: u32::from_le_bytes([data[0], data[1], data[2], data[3]]),
            req_type: data[4],
            data: data[5..].to_vec(),
        })
    }

    pub fn get_status(timestamp: u32) -> Self {
        Self {
            timestamp,
            req_type: REQ_TYPE_GET_STATUS,
            data: Vec::new(),
        }
    }

    pub fn get_acl(timestamp: u32) -> Self {
        Self {
            timestamp,
            req_type: REQ_TYPE_GET_ACCESS_LIST,
            data: alloc::vec![0, 0],
        }
    }

    /// Neighbours query: reserved, count, offset_le, order_by, pubkey_prefix_len.
    pub fn get_neighbours(timestamp: u32, count: u8, offset: u16) -> Self {
        let mut data = alloc::vec![0u8]; // reserved
        data.push(count);
        data.extend_from_slice(&offset.to_le_bytes());
        data.push(0); // newest_to_oldest
        data.push(8); // pubkey prefix length
        Self {
            timestamp,
            req_type: REQ_TYPE_GET_NEIGHBOURS,
            data,
        }
    }
}

/// MeshCore `RepeaterStats` blob (little-endian, packed as in simple_repeater).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct RepeaterStats {
    pub batt_milli_volts: u16,
    pub curr_tx_queue_len: u16,
    pub noise_floor: i16,
    pub last_rssi: i16,
    pub n_packets_recv: u32,
    pub n_packets_sent: u32,
    pub total_air_time_secs: u32,
    pub total_up_time_secs: u32,
    pub n_sent_flood: u32,
    pub n_sent_direct: u32,
    pub n_recv_flood: u32,
    pub n_recv_direct: u32,
    pub err_events: u16,
    pub last_snr_q4: i16,
    pub n_direct_dups: u16,
    pub n_flood_dups: u16,
    pub total_rx_air_time_secs: u32,
    pub n_recv_errors: u32,
}

impl RepeaterStats {
    pub const WIRE_LEN: usize = 56;

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < Self::WIRE_LEN {
            return None;
        }
        let d = data;
        Some(Self {
            batt_milli_volts: u16::from_le_bytes([d[0], d[1]]),
            curr_tx_queue_len: u16::from_le_bytes([d[2], d[3]]),
            noise_floor: i16::from_le_bytes([d[4], d[5]]),
            last_rssi: i16::from_le_bytes([d[6], d[7]]),
            n_packets_recv: u32::from_le_bytes([d[8], d[9], d[10], d[11]]),
            n_packets_sent: u32::from_le_bytes([d[12], d[13], d[14], d[15]]),
            total_air_time_secs: u32::from_le_bytes([d[16], d[17], d[18], d[19]]),
            total_up_time_secs: u32::from_le_bytes([d[20], d[21], d[22], d[23]]),
            n_sent_flood: u32::from_le_bytes([d[24], d[25], d[26], d[27]]),
            n_sent_direct: u32::from_le_bytes([d[28], d[29], d[30], d[31]]),
            n_recv_flood: u32::from_le_bytes([d[32], d[33], d[34], d[35]]),
            n_recv_direct: u32::from_le_bytes([d[36], d[37], d[38], d[39]]),
            err_events: u16::from_le_bytes([d[40], d[41]]),
            last_snr_q4: i16::from_le_bytes([d[42], d[43]]),
            n_direct_dups: u16::from_le_bytes([d[44], d[45]]),
            n_flood_dups: u16::from_le_bytes([d[46], d[47]]),
            total_rx_air_time_secs: u32::from_le_bytes([d[48], d[49], d[50], d[51]]),
            n_recv_errors: u32::from_le_bytes([d[52], d[53], d[54], d[55]]),
        })
    }
}

/// Response plaintext: `echo_timestamp(4) | body…` (status body starts with RepeaterStats).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeRespPlain {
    pub echo_timestamp: u32,
    pub body: Vec<u8>,
}

impl NodeRespPlain {
    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < 4 {
            return None;
        }
        Some(Self {
            echo_timestamp: u32::from_le_bytes([data[0], data[1], data[2], data[3]]),
            body: data[4..].to_vec(),
        })
    }

    pub fn as_stats(&self) -> Option<RepeaterStats> {
        RepeaterStats::decode(&self.body)
    }
}

/// Direct `TxtMsg` plaintext: `timestamp | (txt_type<<2)|attempt | message`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliTextMsg {
    pub timestamp: u32,
    pub txt_type: u8,
    pub attempt: u8,
    pub message: String,
}

impl CliTextMsg {
    pub fn cli_command(timestamp: u32, message: &str) -> Self {
        Self {
            timestamp,
            txt_type: TXT_TYPE_CLI_DATA,
            attempt: 0,
            message: String::from(message),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(5 + self.message.len());
        out.extend_from_slice(&self.timestamp.to_le_bytes());
        out.push(((self.txt_type & 0x3F) << 2) | (self.attempt & 0x03));
        out.extend_from_slice(self.message.as_bytes());
        out
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < 5 {
            return None;
        }
        let flags = data[4];
        Some(Self {
            timestamp: u32::from_le_bytes([data[0], data[1], data[2], data[3]]),
            txt_type: flags >> 2,
            attempt: flags & 0x03,
            message: String::from_utf8_lossy(&data[5..]).into_owned(),
        })
    }
}

// ============================================================================
// MeshCore repeater CLI reply parsers (CliData text)
// ============================================================================

/// Strips the MeshCore CLI `> ` reply prefix and classifies error replies.
///
/// Documented replies such as `> 910.525,62.5,7,5` become `910.525,62.5,7,5`.
/// `Err …`, `Error …`, `ERR: …`, and `?? …` replies are returned as `Err`.
pub fn cli_reply_value(text: &str) -> Result<String, String> {
    let cleaned = text.trim().trim_end_matches('\0').trim();
    let value = cleaned.strip_prefix('>').map(str::trim_start).unwrap_or(cleaned);
    let lower_start = value.get(..5).unwrap_or(value);
    if lower_start.starts_with("Err")
        || lower_start.starts_with("ERR")
        || value.starts_with("Error")
        || value.starts_with("??")
    {
        return Err(String::from(value));
    }
    Ok(String::from(value))
}

pub fn parse_cli_f32(text: &str) -> Option<f32> {
    cli_reply_value(text).ok()?.trim().parse::<f32>().ok().filter(|v| v.is_finite())
}

pub fn parse_cli_i32(text: &str) -> Option<i32> {
    cli_reply_value(text).ok()?.trim().parse::<i32>().ok()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CliRadio {
    pub freq_mhz: f32,
    pub bw_khz: f32,
    pub sf: u8,
    pub cr: u8,
}

/// Parses `get radio` replies: `<freqMHz>,<bwKHz>,<sf>,<cr>`.
pub fn parse_cli_radio(text: &str) -> Option<CliRadio> {
    let value = cli_reply_value(text).ok()?;
    let mut parts = value.split(',');
    let radio = CliRadio {
        freq_mhz: parts.next()?.trim().parse().ok()?,
        bw_khz: parts.next()?.trim().parse().ok()?,
        sf: parts.next()?.trim().parse().ok()?,
        cr: parts.next()?.trim().parse().ok()?,
    };
    if !(150.0..=2500.0).contains(&radio.freq_mhz)
        || !(7.0..=500.0).contains(&radio.bw_khz)
        || !(5..=12).contains(&radio.sf)
        || !(5..=8).contains(&radio.cr)
    {
        return None;
    }
    Some(radio)
}

pub fn parse_cli_on_off(text: &str) -> Option<bool> {
    match cli_reply_value(text).ok()?.trim() {
        "on" | "ON" | "On" => Some(true),
        "off" | "OFF" | "Off" => Some(false),
        _ => None,
    }
}

/// Parses `get path.hash.mode`: `0|1|2` (advert hash size is mode + 1 bytes).
pub fn parse_cli_path_hash_mode(text: &str) -> Option<u8> {
    match parse_cli_i32(text)? {
        0..=2 => Some(parse_cli_i32(text)? as u8),
        _ => None,
    }
}

/// Detects the admin-password success reply without exposing the echoed secret.
pub fn is_admin_password_changed_reply(text: &str) -> bool {
    cli_reply_value(text)
        .map(|v| v.starts_with("password now:"))
        .unwrap_or(false)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliRegion {
    pub name: String,
    pub depth: usize,
    pub is_home: bool,
    pub flood_allowed: bool,
}

/// Parses the indented `region` tree. Markers: `^` = home, `F` = flood allowed.
pub fn parse_cli_region_tree(text: &str) -> Vec<CliRegion> {
    let Ok(value) = cli_reply_value(text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in value.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start_matches(' ').len();
        let is_home = trimmed.contains('^');
        let flood_allowed = trimmed.split_whitespace().any(|t| t == "F");
        let name = trimmed
            .trim_end_matches(['^', 'F', ' '])
            .trim()
            .trim_start_matches('#');
        if name.is_empty() {
            continue;
        }
        out.push(CliRegion {
            name: String::from(name),
            depth: indent / 2,
            is_home,
            flood_allowed,
        });
    }
    out
}

/// Parses `region home` replies such as ` home is <name>` / ` home is now <name>`.
pub fn parse_cli_region_home(text: &str) -> Option<String> {
    let value = cli_reply_value(text).ok()?;
    let value = value.trim();
    value
        .strip_prefix("home is now ")
        .or_else(|| value.strip_prefix("home is "))
        .map(|s| String::from(s.trim().trim_start_matches('#')))
        .filter(|s| !s.is_empty())
}

/// Short Home KPI label from a LoRa community preset name.
///
/// Strips a trailing parenthetical (freq / Rec tags), e.g.
/// `"SoCal (927.875)"` → `"SoCal"`, `"USA/Canada (Rec)"` → `"USA/Canada"`.
pub fn region_label_from_preset(preset: &str) -> &str {
    let trimmed = preset.trim();
    if trimmed.is_empty() {
        return "USA/Canada";
    }
    if let Some(open) = trimmed.rfind(" (") {
        if trimmed.ends_with(')') && open > 0 {
            return &trimmed[..open];
        }
    }
    trimmed
}

/// The geographic community presets known to core (remote-radio picker source).
pub fn community_presets() -> [CommunityPreset; 7] {
    [
        CommunityPreset { name: "SoCal (927.875)", freq_mhz: "927.875", bw_khz: "62.5", sf_val: "7", cr_val: "5", tx_dbm_str: "22" },
        CommunityPreset { name: "Australia (Victoria)", freq_mhz: "916.575", bw_khz: "62.5", sf_val: "7", cr_val: "8", tx_dbm_str: "22" },
        CommunityPreset { name: "Australia (NSW/QLD)", freq_mhz: "915.800", bw_khz: "62.5", sf_val: "7", cr_val: "5", tx_dbm_str: "22" },
        CommunityPreset { name: "USA/Canada (Rec)", freq_mhz: "910.525", bw_khz: "62.5", sf_val: "7", cr_val: "5", tx_dbm_str: "22" },
        CommunityPreset { name: "New Zealand (Rec)", freq_mhz: "917.375", bw_khz: "250.0", sf_val: "11", cr_val: "5", tx_dbm_str: "22" },
        CommunityPreset { name: "Australia (Rec)", freq_mhz: "915.800", bw_khz: "250.0", sf_val: "10", cr_val: "5", tx_dbm_str: "22" },
        CommunityPreset { name: "EU/UK (Narrow)", freq_mhz: "869.618", bw_khz: "62.5", sf_val: "8", cr_val: "8", tx_dbm_str: "14" },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_round_trip_flood_and_transport() {
        let mut p = Packet::new(RouteType::Flood, PayloadType::Advert, alloc::vec![1, 2, 3, 4]);
        p.path = alloc::vec![0xAA, 0xBB];
        let enc = p.encode().expect("encode");
        let dec = Packet::decode(&enc).expect("decode");
        assert_eq!(p, dec);

        let mut tp = Packet::new(
            RouteType::TransportFlood,
            PayloadType::GrpTxt,
            alloc::vec![9, 8, 7],
        );
        tp.transport_codes = Some([0x1234, 0x5678]);
        let enc2 = tp.encode().expect("encode transport");
        let dec2 = Packet::decode(&enc2).expect("decode transport");
        assert_eq!(tp, dec2);

        // Multi-byte path hashes: 2 hops × 3 bytes → path_len high bits = 2.
        let mut mb = Packet::new(RouteType::Direct, PayloadType::TxtMsg, alloc::vec![0x10]);
        mb.path = alloc::vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66];
        mb.path_hash_size = 3;
        let enc3 = mb.encode().expect("encode multi-byte path");
        assert_eq!(enc3[1], (2 << 6) | 2); // hash_mode=2, hop_count=2
        let dec3 = Packet::decode(&enc3).expect("decode multi-byte path");
        assert_eq!(mb, dec3);
    }

    #[test]
    fn signed_advert_round_trip_and_tamper_rejection() {
        let id = NodeIdentity::from_seed([0x77; 32]);
        let payload = NodeAdvert::build_signed(
            &id,
            1_732_800_000,
            NodeRole::Chat,
            "Metis-K6DR",
            Some((38_752_100, -121_288_000)),
        );
        let parsed = NodeAdvert::parse_and_verify(&payload).expect("valid advert");
        assert_eq!(parsed.public_key, id.public_key_bytes());
        assert_eq!(parsed.timestamp, 1_732_800_000);
        assert_eq!(parsed.role, NodeRole::Chat);
        assert_eq!(parsed.name, "Metis-K6DR");
        assert_eq!(parsed.location_e6, Some((38_752_100, -121_288_000)));

        let mut tampered = payload.clone();
        *tampered.last_mut().unwrap() ^= 0x01;
        assert_eq!(
            NodeAdvert::parse_and_verify(&tampered),
            Err(AdvertError::BadSignature)
        );

        // Repeaters often set feature1/feature2; name must start after those bytes.
        let mut app = alloc::vec![
            ADV_FLAG_HAS_LOCATION
                | ADV_FLAG_HAS_FEATURE1
                | ADV_FLAG_HAS_FEATURE2
                | ADV_FLAG_HAS_NAME
                | (NodeRole::Repeater as u8),
        ];
        app.extend_from_slice(&34_052_200i32.to_le_bytes());
        app.extend_from_slice(&(-118_243_700i32).to_le_bytes());
        app.extend_from_slice(&0x1234u16.to_le_bytes()); // feat1
        app.extend_from_slice(&0x5678u16.to_le_bytes()); // feat2
        app.extend_from_slice(b"RiceRpt");
        let pk = id.public_key_bytes();
        let ts = 1_800_000_000u32;
        let mut signed = Vec::with_capacity(32 + 4 + app.len());
        signed.extend_from_slice(&pk);
        signed.extend_from_slice(&ts.to_le_bytes());
        signed.extend_from_slice(&app);
        let sig = id.sign(&signed);
        let mut wire = Vec::with_capacity(32 + 4 + 64 + app.len());
        wire.extend_from_slice(&pk);
        wire.extend_from_slice(&ts.to_le_bytes());
        wire.extend_from_slice(&sig);
        wire.extend_from_slice(&app);
        let with_feats = NodeAdvert::parse_and_verify(&wire).expect("feat advert");
        assert_eq!(with_feats.name, "RiceRpt");
        assert_eq!(with_feats.role, NodeRole::Repeater);
        assert_eq!(with_feats.location_e6, Some((34_052_200, -118_243_700)));
    }

    #[test]
    fn dedup_cache_detects_repeats_and_evicts_oldest() {
        let mut cache: DedupCache<3> = DedupCache::new();
        assert!(!cache.check_and_insert([1; 8]));
        assert!(cache.check_and_insert([1; 8]));
        assert!(!cache.check_and_insert([2; 8]));
        assert!(!cache.check_and_insert([3; 8]));
        // Inserting 4th evicts [1; 8]
        assert!(!cache.check_and_insert([4; 8]));
        assert!(!cache.check_and_insert([1; 8]));
    }

    #[test]
    fn us_preset_airtime_is_reasonable() {
        let cfg = RadioConfig::us_canada();
        let ms = cfg.estimate_airtime_ms(115);
        assert!(ms > 50 && ms < 1000, "unexpected airtime {ms} ms");
    }

    #[test]
    fn radio_config_parses_settings_strings() {
        let cfg = RadioConfig::from_settings("910.525", "62.5", "7", "5", "22");
        assert_eq!(cfg, RadioConfig::us_canada());

        let eu = RadioConfig::from_settings("869.618", "62.5", "8", "8", "14");
        assert_eq!(eu.freq_hz, 869_618_000);
        assert_eq!(eu.bw_hz, 62_500);
        assert_eq!(eu.sf, 8);
        assert_eq!(eu.cr, 8);
        assert_eq!(eu.tx_dbm, 14);
    }

    #[test]
    fn public_channel_group_message_round_trip_and_tamper() {
        let secret = ChannelSecret::public();
        let msg = GroupMessage {
            timestamp: 1_732_800_123,
            txt_type: 0,
            sender: String::from("Metis-K6DR"),
            body: String::from("Hello MeshCore from T-Deck Plus!"),
        };
        let wire = msg.encrypt(&secret);
        assert_eq!(wire[0], secret.channel_hash());
        let dec = GroupMessage::decrypt(&wire, &secret).expect("decrypt");
        assert_eq!(dec, msg);

        // Wrong channel key must fail.
        let other = ChannelSecret::from_hashtag("#private");
        assert!(GroupMessage::decrypt(&wire, &other).is_err());

        // Tampered ciphertext must fail MAC check.
        let mut tampered = wire.clone();
        *tampered.last_mut().unwrap() ^= 0x80;
        assert_eq!(
            GroupMessage::decrypt(&tampered, &secret),
            Err(GroupMsgError::BadMac)
        );
    }

    #[test]
    fn channel_invite_uri_hashtag_omits_key_private_includes_hex() {
        let hex = "aabbccddeeff00112233445566778899";
        assert_eq!(
            ChannelSecret::invite_uri("#socal", hex, false),
            "meshcore://channel/#socal"
        );
        assert_eq!(
            ChannelSecret::invite_uri("Ops", hex, true),
            "meshcore://channel/Ops/aabbccddeeff00112233445566778899"
        );
    }

    #[test]
    fn channel_secret_hex_round_trip_and_validation() {
        let pub_key = ChannelSecret::public();
        let hex = pub_key.to_hex();
        assert_eq!(hex.len(), 32);
        assert_eq!(ChannelSecret::from_hex(&hex), Some(pub_key));
        // Accepts uppercase and spaces/colons.
        assert_eq!(
            ChannelSecret::from_hex("8B33 87E9:C5CD-EA6A C9E5 EDBA A115 CD72"),
            Some(pub_key)
        );
        // Rejects wrong length or non-hex.
        assert_eq!(ChannelSecret::from_hex("abcd"), None);
        assert_eq!(ChannelSecret::from_hex("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"), None);
    }

    #[test]
    fn gps_region_resolver_matches_expected_presets() {
        // Los Angeles & San Diego -> SoCal
        assert_eq!(preset_for_location(34.0522, -118.2437).unwrap().name, "SoCal (927.875)");
        assert_eq!(preset_for_location(32.7157, -117.1611).unwrap().name, "SoCal (927.875)");
        // Sacramento, NYC, Toronto -> USA/Canada (Rec)
        assert_eq!(preset_for_location(38.5816, -121.4944).unwrap().name, "USA/Canada (Rec)");
        assert_eq!(preset_for_location(40.7128, -74.0060).unwrap().name, "USA/Canada (Rec)");
        assert_eq!(preset_for_location(43.6532, -79.3832).unwrap().name, "USA/Canada (Rec)");
        // London & Berlin -> EU/UK (Narrow)
        assert_eq!(preset_for_location(51.5074, -0.1278).unwrap().name, "EU/UK (Narrow)");
        assert_eq!(preset_for_location(52.5200, 13.4050).unwrap().name, "EU/UK (Narrow)");
        // Melbourne -> Victoria, Sydney -> NSW/QLD, Perth -> Australia (Rec)
        assert_eq!(preset_for_location(-37.8136, 144.9631).unwrap().name, "Australia (Victoria)");
        assert_eq!(preset_for_location(-33.8688, 151.2093).unwrap().name, "Australia (NSW/QLD)");
        assert_eq!(preset_for_location(-31.9505, 115.8605).unwrap().name, "Australia (Rec)");
        // Auckland -> New Zealand (Rec)
        assert_eq!(preset_for_location(-36.8485, 174.7633).unwrap().name, "New Zealand (Rec)");
        // Invalid coordinates -> None
        assert!(preset_for_location(f64::NAN, 0.0).is_none());
    }

    #[test]
    fn region_label_strips_parenthetical_tags() {
        assert_eq!(region_label_from_preset("SoCal (927.875)"), "SoCal");
        assert_eq!(region_label_from_preset("USA/Canada (Rec)"), "USA/Canada");
        assert_eq!(region_label_from_preset("EU/UK (Narrow)"), "EU/UK");
        assert_eq!(region_label_from_preset("Australia (NSW/QLD)"), "Australia");
        assert_eq!(region_label_from_preset("Custom"), "Custom");
        assert_eq!(region_label_from_preset(""), "USA/Canada");
    }

    #[test]
    fn node_discover_req_and_resp_round_trip() {
        let req = NodeDiscoverReq {
            prefix_only: false,
            type_filter: DISCOVER_TYPE_REPEATER,
            tag: 0xDEAD_BEEF,
            since: None,
        };
        let wire = req.encode();
        assert_eq!(wire.len(), 6);
        assert_eq!(wire[0], CTRL_SUBTYPE_DISCOVER_REQ);
        assert_eq!(NodeDiscoverReq::decode(&wire), Some(req));

        let req_since = NodeDiscoverReq {
            prefix_only: true,
            type_filter: DISCOVER_TYPE_ALL,
            tag: 0x1234_5678,
            since: Some(1_700_000_000),
        };
        let wire_since = req_since.encode();
        assert_eq!(wire_since.len(), 10);
        assert_eq!(NodeDiscoverReq::decode(&wire_since), Some(req_since));

        // 8-byte prefix response
        let resp8 = NodeDiscoverResp {
            node_type: 2, // Repeater
            remote_snr_q4: 36, // +9.0 dB
            tag: 0xDEAD_BEEF,
            pubkey: alloc::vec![0xAA; 8],
        };
        let w8 = resp8.encode();
        assert_eq!(w8.len(), 14);
        assert_eq!(NodeDiscoverResp::decode(&w8), Some(resp8.clone()));
        assert_eq!(resp8.remote_snr_db(), 9);

        // 32-byte full pubkey response
        let resp32 = NodeDiscoverResp {
            node_type: 1, // Chat
            remote_snr_q4: -20, // -5.0 dB
            tag: 0x1234_5678,
            pubkey: alloc::vec![0x55; 32],
        };
        let w32 = resp32.encode();
        assert_eq!(w32.len(), 38);
        assert_eq!(NodeDiscoverResp::decode(&w32), Some(resp32.clone()));
        assert_eq!(resp32.remote_snr_db(), -5);

        // Wrong subtype rejected
        assert_eq!(NodeDiscoverResp::decode(&wire), None);
        assert_eq!(NodeDiscoverReq::decode(&w8), None);
    }

    #[test]
    fn anon_login_cli_and_stats_codecs_round_trip() {
        let login = AnonLoginPlain {
            timestamp: 1_700_000_000,
            password: String::from("secret"),
        };
        assert_eq!(AnonLoginPlain::decode(&login.encode()), Some(login));

        let cli = CliTextMsg::cli_command(42, "get radio");
        assert_eq!(CliTextMsg::decode(&cli.encode()), Some(cli));

        let mut stats_bytes = [0u8; RepeaterStats::WIRE_LEN];
        stats_bytes[0] = 0xE8;
        stats_bytes[1] = 0x0F; // 4072 mV
        stats_bytes[6] = 0xCE;
        stats_bytes[7] = 0xFF; // -50 rssi
        let stats = RepeaterStats::decode(&stats_bytes).expect("stats");
        assert_eq!(stats.batt_milli_volts, 4072);
        assert_eq!(stats.last_rssi, -50);

        let req = NodeReqPlain::get_status(99);
        assert_eq!(NodeReqPlain::decode(&req.encode()), Some(req));

        // Login-OK: admin via byte6==1, guest via byte6==2 must not count as admin.
        let mut admin_ok = [0u8; 13];
        admin_ok[4] = RESP_SERVER_LOGIN_OK;
        admin_ok[6] = 1;
        admin_ok[7] = 3; // PERM_ACL_ADMIN
        let a = LoginOkResponse::decode(&admin_ok).expect("admin");
        assert!(a.is_admin);
        assert_eq!(a.permissions, 3);

        let mut guest_ok = [0u8; 13];
        guest_ok[4] = RESP_SERVER_LOGIN_OK;
        guest_ok[6] = 2; // room-server guest marker
        guest_ok[7] = 0;
        let g = LoginOkResponse::decode(&guest_ok).expect("guest");
        assert!(!g.is_admin);
    }

    #[test]
    fn cli_reply_parsers_handle_prefixes_errors_and_regions() {
        assert_eq!(cli_reply_value("> FolsomRpt").unwrap(), "FolsomRpt");
        assert!(cli_reply_value("Err - unknown region").is_err());
        assert!(cli_reply_value("Error, invalid radio params").is_err());
        let radio = parse_cli_radio("> 910.525,62.5,7,5").expect("radio");
        assert_eq!(radio.sf, 7);
        assert_eq!(radio.cr, 5);
        assert_eq!(parse_cli_f32("> 38.67890"), Some(38.67890));
        assert_eq!(parse_cli_on_off("> on"), Some(true));
        assert_eq!(parse_cli_path_hash_mode("> 2"), Some(2));
        assert!(is_admin_password_changed_reply("password now: secret"));
        assert!(!is_admin_password_changed_reply("Err - bad chars"));
        let regions = parse_cli_region_tree("* ^\n  #socal F\n    #la");
        assert_eq!(regions.len(), 3);
        assert!(regions[0].is_home);
        assert!(regions[1].flood_allowed);
        assert_eq!(regions[2].depth, 2);
        assert_eq!(parse_cli_region_home(" home is now socal").as_deref(), Some("socal"));
        assert_eq!(community_presets().len(), 7);
    }
}
