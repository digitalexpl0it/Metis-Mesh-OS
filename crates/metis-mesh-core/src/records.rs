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
}
