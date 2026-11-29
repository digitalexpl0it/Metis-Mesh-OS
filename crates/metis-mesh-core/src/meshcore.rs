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
            payload,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, PacketError> {
        if self.path.len() > MAX_PATH_LEN {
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
        out.push(self.path.len() as u8);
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

        let name = if (flags & ADV_FLAG_HAS_NAME) != 0 && pos < app_data.len() {
            match core::str::from_utf8(&app_data[pos..]) {
                Ok(s) => String::from(s.trim_end_matches('\0')),
                Err(_) => String::new(),
            }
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChannelSecret(pub [u8; 16]);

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
}
