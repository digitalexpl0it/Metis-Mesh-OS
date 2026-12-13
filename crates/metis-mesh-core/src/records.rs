//! Binary codecs for the records stored in the bulk log (microSD).
//!
//! Each record is a version byte followed by fixed-width fields and length-prefixed UTF-8
//! strings. Decoding never panics: truncated, oversized, or non-UTF-8 input returns a
//! [`RecordError`], and the log layer has already discarded anything failing its CRC.

use alloc::string::String;
use alloc::vec::Vec;

use crate::battery::BatterySample;
use crate::models::{ChatMessage, Contact, Conversation, ConversationKind, NodeKind};

/// Format version for every record type in this module. Bump only with a migration.
pub const RECORD_VERSION: u8 = 1;

/// Upper bound for any single string field. Keeps a corrupt length from allocating wildly.
const MAX_STR: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordError {
    Truncated,
    BadVersion(u8),
    BadEnum(u8),
    BadUtf8,
    TooLong,
}

struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    fn new(kind: u8) -> Self {
        Self {
            buf: alloc::vec![RECORD_VERSION, kind],
        }
    }
    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn i16(&mut self, v: i16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }
    fn f32(&mut self, v: f32) {
        self.u32(v.to_bits());
    }
    fn f64(&mut self, v: f64) {
        self.buf.extend_from_slice(&v.to_bits().to_le_bytes());
    }
    fn str(&mut self, s: &str) {
        // Truncate on a char boundary so the stored value stays valid UTF-8.
        let mut end = s.len().min(MAX_STR);
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        self.u16(end as u16);
        self.buf.extend_from_slice(&s.as_bytes()[..end]);
    }
    fn finish(self) -> Vec<u8> {
        self.buf
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8], kind: u8) -> Result<Self, RecordError> {
        let mut r = Self { data, pos: 0 };
        let version = r.u8()?;
        if version != RECORD_VERSION {
            return Err(RecordError::BadVersion(version));
        }
        let got = r.u8()?;
        if got != kind {
            return Err(RecordError::BadEnum(got));
        }
        Ok(r)
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], RecordError> {
        let end = self.pos.checked_add(n).ok_or(RecordError::Truncated)?;
        if end > self.data.len() {
            return Err(RecordError::Truncated);
        }
        let out = &self.data[self.pos..end];
        self.pos = end;
        Ok(out)
    }
    fn u8(&mut self) -> Result<u8, RecordError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, RecordError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, RecordError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn i16(&mut self) -> Result<i16, RecordError> {
        let b = self.take(2)?;
        Ok(i16::from_le_bytes([b[0], b[1]]))
    }
    fn i32(&mut self) -> Result<i32, RecordError> {
        let b = self.take(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn array32(&mut self) -> Result<[u8; 32], RecordError> {
        let b = self.take(32)?;
        let mut arr = [0u8; 32];
        arr.copy_from_slice(b);
        Ok(arr)
    }
    fn f32(&mut self) -> Result<f32, RecordError> {
        Ok(f32::from_bits(self.u32()?))
    }
    fn f64(&mut self) -> Result<f64, RecordError> {
        let b = self.take(8)?;
        let mut arr = [0u8; 8];
        arr.copy_from_slice(b);
        Ok(f64::from_bits(u64::from_le_bytes(arr)))
    }
    fn str(&mut self) -> Result<String, RecordError> {
        let len = usize::from(self.u16()?);
        if len > MAX_STR {
            return Err(RecordError::TooLong);
        }
        let bytes = self.take(len)?;
        core::str::from_utf8(bytes)
            .map(String::from)
            .map_err(|_| RecordError::BadUtf8)
    }
}

const KIND_CONTACT: u8 = 1;
const KIND_MESSAGE: u8 = 2;
const KIND_CONVERSATION: u8 = 3;
const KIND_BATTERY: u8 = 4;
const KIND_STORED_MESSAGE: u8 = 5;
const KIND_STORED_CONTACT: u8 = 6;

fn node_kind_to_u8(k: NodeKind) -> u8 {
    match k {
        NodeKind::Companion => 0,
        NodeKind::Repeater => 1,
        NodeKind::Room => 2,
    }
}

fn node_kind_from_u8(v: u8) -> Result<NodeKind, RecordError> {
    match v {
        0 => Ok(NodeKind::Companion),
        1 => Ok(NodeKind::Repeater),
        2 => Ok(NodeKind::Room),
        other => Err(RecordError::BadEnum(other)),
    }
}

pub fn encode_contact(c: &Contact) -> Vec<u8> {
    let mut w = Writer::new(KIND_CONTACT);
    w.u32(c.node_id);
    w.str(&c.name);
    w.u8(node_kind_to_u8(c.kind));
    // Bit 0 favorite, bit 1 saved, bit 2 has position.
    let has_pos = c.lat.is_some() && c.lon.is_some();
    w.u8(u8::from(c.favorite) | (u8::from(c.saved) << 1) | (u8::from(has_pos) << 2));
    w.i16(c.rssi_dbm);
    w.f32(c.snr_db);
    w.u8(c.hops);
    w.str(&c.last_heard);
    w.f64(c.lat.unwrap_or(0.0));
    w.f64(c.lon.unwrap_or(0.0));
    w.finish()
}

pub fn decode_contact(bytes: &[u8]) -> Result<Contact, RecordError> {
    let mut r = Reader::new(bytes, KIND_CONTACT)?;
    let node_id = r.u32()?;
    let name = r.str()?;
    let kind = node_kind_from_u8(r.u8()?)?;
    let flags = r.u8()?;
    let rssi_dbm = r.i16()?;
    let snr_db = r.f32()?;
    let hops = r.u8()?;
    let last_heard = r.str()?;
    let lat = r.f64()?;
    let lon = r.f64()?;
    let has_pos = flags & 0b100 != 0;
    Ok(Contact {
        node_id,
        name,
        kind,
        favorite: flags & 0b001 != 0,
        saved: flags & 0b010 != 0,
        rssi_dbm,
        snr_db,
        hops,
        last_heard,
        lat: has_pos.then_some(lat),
        lon: has_pos.then_some(lon),
    })
}

pub fn encode_message(m: &ChatMessage) -> Vec<u8> {
    let mut w = Writer::new(KIND_MESSAGE);
    w.u32(m.id);
    w.u32(m.conversation_id);
    w.u32(m.sender_node_id);
    w.u8(u8::from(m.outgoing));
    w.u8(m.hops);
    w.str(&m.sender_name);
    w.str(&m.body);
    w.str(&m.timestamp);
    w.str(&m.status);
    w.str(&m.reaction);
    w.finish()
}

pub fn decode_message(bytes: &[u8]) -> Result<ChatMessage, RecordError> {
    let mut r = Reader::new(bytes, KIND_MESSAGE)?;
    Ok(ChatMessage {
        id: r.u32()?,
        conversation_id: r.u32()?,
        sender_node_id: r.u32()?,
        outgoing: r.u8()? != 0,
        hops: r.u8()?,
        sender_name: r.str()?,
        body: r.str()?,
        timestamp: r.str()?,
        status: r.str()?,
        reaction: r.str()?,
    })
}

fn conversation_kind_to_u8(k: ConversationKind) -> u8 {
    match k {
        ConversationKind::Channel => 0,
        ConversationKind::Dm => 1,
    }
}

pub fn encode_conversation(c: &Conversation) -> Vec<u8> {
    let mut w = Writer::new(KIND_CONVERSATION);
    w.u32(c.id);
    w.u32(c.node_id);
    w.str(&c.title);
    w.u8(conversation_kind_to_u8(c.kind));
    w.str(&c.region_scope);
    w.str(&c.last_preview);
    w.str(&c.last_time);
    w.u16(c.unread);
    w.u8(u8::from(c.has_mention));
    w.finish()
}

pub fn decode_conversation(bytes: &[u8]) -> Result<Conversation, RecordError> {
    let mut r = Reader::new(bytes, KIND_CONVERSATION)?;
    let id = r.u32()?;
    let node_id = r.u32()?;
    let title = r.str()?;
    let kind = match r.u8()? {
        0 => ConversationKind::Channel,
        1 => ConversationKind::Dm,
        other => return Err(RecordError::BadEnum(other)),
    };
    Ok(Conversation {
        id,
        node_id,
        title,
        kind,
        region_scope: r.str()?,
        last_preview: r.str()?,
        last_time: r.str()?,
        unread: r.u16()?,
        has_mention: r.u8()? != 0,
    })
}

/// Battery history sample: 1 byte percent plus three flags packed into one byte.
pub fn encode_battery(s: &BatterySample) -> Vec<u8> {
    let mut w = Writer::new(KIND_BATTERY);
    w.u8(s.pct);
    w.u8(u8::from(s.charging) | (u8::from(s.awake) << 1) | (u8::from(s.screen_on) << 2));
    w.finish()
}

pub fn decode_battery(bytes: &[u8]) -> Result<BatterySample, RecordError> {
    let mut r = Reader::new(bytes, KIND_BATTERY)?;
    let pct = r.u8()?;
    let flags = r.u8()?;
    Ok(BatterySample {
        pct: pct.min(100),
        charging: flags & 0b001 != 0,
        awake: flags & 0b010 != 0,
        screen_on: flags & 0b100 != 0,
    })
}

/// Persisted MeshCore chat message stored in the internal `storage` ring log and optional
/// microSD archive. Stores the raw UTF-8 `body` (preserving original emoji scalars) so UI
/// rendering updates automatically benefit historical messages too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredMessage {
    pub id: u32,
    pub conversation_id: u32,
    pub timestamp_s: u32,
    pub outgoing: bool,
    pub tx_ok: bool,
    pub has_self_mention: bool,
    pub hops: u8,
    pub byte_len: u16,
    pub rssi_dbm: i16,
    pub snr_x10: i16,
    pub sender_name: String,
    pub body: String,
    pub channel_tag: String,
    pub time_label: String,
}

pub fn encode_stored_message(m: &StoredMessage) -> Vec<u8> {
    let mut w = Writer::new(KIND_STORED_MESSAGE);
    w.u32(m.id);
    w.u32(m.conversation_id);
    w.u32(m.timestamp_s);
    let flags = u8::from(m.outgoing)
        | (u8::from(m.tx_ok) << 1)
        | (u8::from(m.has_self_mention) << 2);
    w.u8(flags);
    w.u8(m.hops);
    w.u16(m.byte_len);
    w.i16(m.rssi_dbm);
    w.i16(m.snr_x10);
    w.str(&m.sender_name);
    w.str(&m.body);
    w.str(&m.channel_tag);
    w.str(&m.time_label);
    w.finish()
}

pub fn decode_stored_message(bytes: &[u8]) -> Result<StoredMessage, RecordError> {
    let mut r = Reader::new(bytes, KIND_STORED_MESSAGE)?;
    let id = r.u32()?;
    let conversation_id = r.u32()?;
    let timestamp_s = r.u32()?;
    let flags = r.u8()?;
    let hops = r.u8()?;
    let byte_len = r.u16()?;
    let rssi_dbm = r.i16()?;
    let snr_x10 = r.i16()?;
    let sender_name = r.str()?;
    let body = r.str()?;
    let channel_tag = r.str()?;
    let time_label = r.str()?;
    Ok(StoredMessage {
        id,
        conversation_id,
        timestamp_s,
        outgoing: flags & 0b001 != 0,
        tx_ok: flags & 0b010 != 0,
        has_self_mention: flags & 0b100 != 0,
        hops,
        byte_len,
        rssi_dbm,
        snr_x10,
        sender_name,
        body,
        channel_tag,
        time_label,
    })
}

/// Persisted MeshCore contact/node record keyed by its 32-byte Ed25519 public key.
/// Setting `deleted = true` appends a power-cut-safe tombstone to the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredContact {
    pub public_key: [u8; 32],
    pub name: String,
    /// `0 = Companion/Chat`, `1 = Repeater`, `2 = RoomServer`.
    pub role: u8,
    pub favorite: bool,
    pub saved: bool,
    /// Bit 4: admin password claimed for this node (password itself lives in claim_store).
    pub claimed: bool,
    pub deleted: bool,
    pub rssi_dbm: i16,
    pub snr_x10: i16,
    pub hops: u8,
    pub last_seen_ts: u32,
    pub location_e6: Option<(i32, i32)>,
}

impl StoredContact {
    /// Deterministic positive `node_id` derived from the first 4 bytes of the public key,
    /// matching the UI's `ContactItem.node_id`.
    pub fn node_id(&self) -> i32 {
        i32::from_le_bytes([
            self.public_key[0],
            self.public_key[1],
            self.public_key[2],
            self.public_key[3],
        ])
        .wrapping_abs()
    }
}

pub fn encode_stored_contact(c: &StoredContact) -> Vec<u8> {
    let mut w = Writer::new(KIND_STORED_CONTACT);
    w.bytes(&c.public_key);
    w.u8(c.role);
    let has_pos = c.location_e6.is_some();
    // Bit 0 favorite, 1 saved, 2 has_pos, 3 deleted, 4 claimed (passwords stay in claim_store).
    let flags = u8::from(c.favorite)
        | (u8::from(c.saved) << 1)
        | (u8::from(has_pos) << 2)
        | (u8::from(c.deleted) << 3)
        | (u8::from(c.claimed) << 4);
    w.u8(flags);
    w.i16(c.rssi_dbm);
    w.i16(c.snr_x10);
    w.u8(c.hops);
    w.u32(c.last_seen_ts);
    let (lat, lon) = c.location_e6.unwrap_or((0, 0));
    w.i32(lat);
    w.i32(lon);
    w.str(&c.name);
    w.finish()
}

pub fn decode_stored_contact(bytes: &[u8]) -> Result<StoredContact, RecordError> {
    let mut r = Reader::new(bytes, KIND_STORED_CONTACT)?;
    let public_key = r.array32()?;
    let role = r.u8()?;
    let flags = r.u8()?;
    let rssi_dbm = r.i16()?;
    let snr_x10 = r.i16()?;
    let hops = r.u8()?;
    let last_seen_ts = r.u32()?;
    let lat = r.i32()?;
    let lon = r.i32()?;
    let name = r.str()?;
    let has_pos = flags & 0b0100 != 0;
    Ok(StoredContact {
        public_key,
        name,
        role,
        favorite: flags & 0b0001 != 0,
        saved: flags & 0b0010 != 0,
        deleted: flags & 0b1000 != 0,
        claimed: flags & 0b1_0000 != 0,
        rssi_dbm,
        snr_x10,
        hops,
        last_seen_ts,
        location_e6: has_pos.then_some((lat, lon)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    fn contact() -> Contact {
        Contact {
            node_id: 0xDEAD_BEEF,
            name: "RidgeRunner ✓".to_string(),
            kind: NodeKind::Repeater,
            favorite: true,
            saved: false,
            rssi_dbm: -97,
            snr_db: 6.25,
            hops: 2,
            last_heard: "14:50".to_string(),
            lat: Some(38.7521),
            lon: Some(-121.2880),
        }
    }

    #[test]
    fn contact_round_trips_including_optional_position() {
        let c = contact();
        let back = decode_contact(&encode_contact(&c)).unwrap();
        assert_eq!(back.node_id, c.node_id);
        assert_eq!(back.name, c.name);
        assert_eq!(back.kind, c.kind);
        assert_eq!((back.favorite, back.saved), (true, false));
        assert_eq!(back.rssi_dbm, -97);
        assert_eq!(back.lat, Some(38.7521));
        assert_eq!(back.lon, Some(-121.2880));

        let mut no_pos = contact();
        no_pos.lat = None;
        no_pos.lon = None;
        let back = decode_contact(&encode_contact(&no_pos)).unwrap();
        assert_eq!((back.lat, back.lon), (None, None));
    }

    #[test]
    fn message_round_trips() {
        let m = ChatMessage {
            id: 42,
            conversation_id: 3,
            sender_node_id: 7,
            sender_name: "PineRidge".to_string(),
            body: "Signal is +9dB here!".to_string(),
            timestamp: "14:50".to_string(),
            hops: 1,
            outgoing: false,
            status: "Delivered".to_string(),
            reaction: String::new(),
        };
        let back = decode_message(&encode_message(&m)).unwrap();
        assert_eq!(back.id, 42);
        assert_eq!(back.body, m.body);
        assert!(!back.outgoing);
        assert_eq!(back.reaction, "");
    }

    #[test]
    fn conversation_round_trips() {
        let c = Conversation {
            id: 9,
            node_id: 0,
            title: "#Public".to_string(),
            kind: ConversationKind::Channel,
            region_scope: "US-West".to_string(),
            last_preview: "hi".to_string(),
            last_time: "11:16".to_string(),
            unread: 4,
            has_mention: true,
        };
        let back = decode_conversation(&encode_conversation(&c)).unwrap();
        assert_eq!(back.title, "#Public");
        assert_eq!(back.kind, ConversationKind::Channel);
        assert_eq!(back.unread, 4);
        assert!(back.has_mention);
    }

    #[test]
    fn battery_sample_round_trips_and_clamps_percent() {
        let s = BatterySample {
            pct: 88,
            charging: true,
            awake: false,
            screen_on: true,
        };
        let back = decode_battery(&encode_battery(&s)).unwrap();
        assert_eq!((back.pct, back.charging, back.awake, back.screen_on), (88, true, false, true));

        let mut bytes = encode_battery(&s);
        bytes[2] = 250; // corrupt percent: clamped rather than trusted
        assert_eq!(decode_battery(&bytes).unwrap().pct, 100);
    }

    #[test]
    fn truncated_and_mismatched_records_are_errors_not_panics() {
        let bytes = encode_contact(&contact());
        for cut in 0..bytes.len() {
            assert!(decode_contact(&bytes[..cut]).is_err(), "cut at {cut}");
        }
        assert!(matches!(decode_message(&bytes), Err(RecordError::BadEnum(_))));
        let mut bad_version = bytes.clone();
        bad_version[0] = 99;
        assert_eq!(
            decode_contact(&bad_version).unwrap_err(),
            RecordError::BadVersion(99)
        );
    }

    #[test]
    fn invalid_utf8_is_rejected() {
        let mut bytes = encode_message(&ChatMessage {
            id: 1,
            conversation_id: 1,
            sender_node_id: 1,
            sender_name: "a".to_string(),
            body: "bb".to_string(),
            timestamp: String::new(),
            hops: 0,
            outgoing: true,
            status: String::new(),
            reaction: String::new(),
        });
        // Body bytes start after: version+kind (2), three u32 ids (12), outgoing+hops (2),
        // sender_name length (2) and its 1-byte value, then the body length prefix (2).
        let body_start = 2 + 12 + 2 + 2 + 1 + 2;
        bytes[body_start] = 0xFF;
        assert_eq!(decode_message(&bytes).unwrap_err(), RecordError::BadUtf8);
    }

    #[test]
    fn stored_message_round_trips_with_emoji_and_rf_meta() {
        let m = StoredMessage {
            id: 77,
            conversation_id: 0,
            timestamp_s: 1_700_000_123,
            outgoing: false,
            tx_ok: true,
            has_self_mention: true,
            hops: 3,
            byte_len: 142,
            rssi_dbm: -104,
            snr_x10: -25,
            sender_name: "TrailNode".to_string(),
            body: "Copy loud and clear! 🔥📡👍".to_string(),
            channel_tag: "#Public".to_string(),
            time_label: "14:22".to_string(),
        };
        let enc = encode_stored_message(&m);
        assert_eq!(decode_stored_message(&enc).unwrap(), m);
        for cut in 0..enc.len() {
            assert!(decode_stored_message(&enc[..cut]).is_err(), "cut {cut}");
        }
    }

    #[test]
    fn stored_contact_round_trips_with_gps_and_tombstone() {
        let mut pk = [0u8; 32];
        pk[0] = 0x42;
        pk[31] = 0x99;
        let c = StoredContact {
            public_key: pk,
            name: "SoCal-RPT-1".to_string(),
            role: 1,
            favorite: true,
            saved: true,
            claimed: true,
            deleted: false,
            rssi_dbm: -88,
            snr_x10: 85,
            hops: 1,
            last_seen_ts: 9999,
            location_e6: Some((34_052_200, -118_243_700)),
        };
        let enc = encode_stored_contact(&c);
        assert_eq!(decode_stored_contact(&enc).unwrap(), c);

        let mut tomb = c.clone();
        tomb.deleted = true;
        tomb.location_e6 = None;
        let enc_tomb = encode_stored_contact(&tomb);
        let dec_tomb = decode_stored_contact(&enc_tomb).unwrap();
        assert!(dec_tomb.deleted);
        assert_eq!(dec_tomb.location_e6, None);
    }

    #[test]
    fn stored_channels_round_trip_and_reject_corrupt() {
        let list = alloc::vec![
            StoredChannel {
                name: "#socal".into(),
                secret: [0xAA; 16],
                is_private: false,
                region: String::from("#norcal"),
            },
            StoredChannel {
                name: "Ops".into(),
                secret: [0x11; 16],
                is_private: true,
                region: String::new(),
            },
        ];
        let enc = encode_stored_channels(&list);
        assert_eq!(decode_stored_channels(&enc).unwrap(), list);
        assert_eq!(
            decode_stored_channels(&encode_stored_channels(&[])).unwrap(),
            alloc::vec![]
        );
        assert!(decode_stored_channels(&[]).is_err());
        let mut bad_ver = enc.clone();
        bad_ver[0] = 99;
        assert_eq!(
            decode_stored_channels(&bad_ver),
            Err(RecordError::BadVersion(99))
        );
        assert!(decode_stored_channels(&enc[..enc.len() - 1]).is_err());
    }

    #[test]
    fn stored_channels_v1_decodes_with_empty_region() {
        let mut v1 = alloc::vec![1u8, 1];
        v1.push(0);
        v1.extend_from_slice(&[0xAA; 16]);
        let name = b"#socal";
        v1.push(name.len() as u8);
        v1.extend_from_slice(name);
        let got = decode_stored_channels(&v1).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].name, "#socal");
        assert!(!got[0].is_private);
        assert!(got[0].region.is_empty());
    }
}

/// Persistent user-joined channel (`#hashtag` or Private AES-128) stored in the `kv` partition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredChannel {
    pub name: String,
    pub secret: [u8; 16],
    pub is_private: bool,
    /// Optional `#region` tag (empty = default flood). Added in blob version 2.
    pub region: String,
}

const CHANNELS_VERSION: u8 = 2;
const CHANNELS_VERSION_V1: u8 = 1;
const MAX_STORED_CHANNELS: usize = 32;
const MAX_CHANNEL_NAME_BYTES: usize = 48;
const MAX_CHANNEL_REGION_BYTES: usize = 24;

fn truncated_utf8<'a>(s: &'a str, max: usize) -> &'a [u8] {
    let mut bytes = s.as_bytes();
    if bytes.len() > max {
        let mut end = max;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        bytes = &s.as_bytes()[..end];
    }
    bytes
}

pub fn encode_stored_channels(channels: &[StoredChannel]) -> Vec<u8> {
    let count = channels.len().min(MAX_STORED_CHANNELS);
    let mut out = Vec::with_capacity(2 + count * 40);
    out.push(CHANNELS_VERSION);
    out.push(count as u8);
    for ch in channels.iter().take(count) {
        out.push(u8::from(ch.is_private));
        out.extend_from_slice(&ch.secret);
        let name_bytes = truncated_utf8(&ch.name, MAX_CHANNEL_NAME_BYTES);
        out.push(name_bytes.len() as u8);
        out.extend_from_slice(name_bytes);
        let region_bytes = truncated_utf8(&ch.region, MAX_CHANNEL_REGION_BYTES);
        out.push(region_bytes.len() as u8);
        out.extend_from_slice(region_bytes);
    }
    out
}

pub fn decode_stored_channels(data: &[u8]) -> Result<Vec<StoredChannel>, RecordError> {
    if data.len() < 2 {
        return Err(RecordError::Truncated);
    }
    let ver = data[0];
    if ver != CHANNELS_VERSION && ver != CHANNELS_VERSION_V1 {
        return Err(RecordError::BadVersion(ver));
    }
    let count = usize::from(data[1]).min(MAX_STORED_CHANNELS);
    let mut pos = 2usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if pos + 18 > data.len() {
            return Err(RecordError::Truncated);
        }
        let is_private = (data[pos] & 1) != 0;
        pos += 1;
        let mut secret = [0u8; 16];
        secret.copy_from_slice(&data[pos..pos + 16]);
        pos += 16;
        let name_len = usize::from(data[pos]);
        pos += 1;
        if pos + name_len > data.len() {
            return Err(RecordError::Truncated);
        }
        let name = core::str::from_utf8(&data[pos..pos + name_len])
            .map_err(|_| RecordError::BadUtf8)?;
        pos += name_len;
        let region = if ver >= CHANNELS_VERSION {
            if pos >= data.len() {
                return Err(RecordError::Truncated);
            }
            let region_len = usize::from(data[pos]);
            pos += 1;
            if pos + region_len > data.len() {
                return Err(RecordError::Truncated);
            }
            let region = core::str::from_utf8(&data[pos..pos + region_len])
                .map_err(|_| RecordError::BadUtf8)?;
            pos += region_len;
            String::from(region)
        } else {
            String::new()
        };
        out.push(StoredChannel {
            name: String::from(name),
            secret,
            is_private,
            region,
        });
    }
    Ok(out)
}
