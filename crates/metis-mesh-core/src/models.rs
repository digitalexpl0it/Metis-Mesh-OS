use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    Companion,
    Repeater,
    Room,
}

impl NodeKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Companion => "Companion",
            Self::Repeater => "Repeater",
            Self::Room => "Room",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConversationKind {
    Channel,
    Dm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyboardBacklightMode {
    Off,
    On,
    Auto,
}

impl KeyboardBacklightMode {
    pub const fn next(self) -> Self {
        match self {
            Self::Off => Self::On,
            Self::On => Self::Auto,
            Self::Auto => Self::Off,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "OFF",
            Self::On => "ON",
            Self::Auto => "AUTO",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Contact {
    pub node_id: u32,
    pub name: String,
    pub kind: NodeKind,
    pub favorite: bool,
    pub saved: bool,
    pub rssi_dbm: i16,
    pub snr_db: f32,
    pub hops: u8,
    pub last_heard: String,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct Conversation {
    pub id: u32,
    pub node_id: u32,
    pub title: String,
    pub kind: ConversationKind,
    pub region_scope: String,
    pub last_preview: String,
    pub last_time: String,
    pub unread: u16,
    pub has_mention: bool,
}

#[derive(Clone, Debug)]
pub struct ChatMessage {
    pub id: u32,
    pub conversation_id: u32,
    pub sender_node_id: u32,
    pub sender_name: String,
    pub body: String,
    pub timestamp: String,
    pub hops: u8,
    pub outgoing: bool,
    pub status: String,
    pub reaction: String,
}

#[derive(Clone, Debug)]
pub struct TelemetrySnapshot {
    pub rssi_dbm: i16,
    pub snr_db: f32,
    pub nodes_heard: u16,
    pub repeaters_heard: u16,
    pub airtime_pct: u8,
    pub battery_mv: u16,
    pub battery_pct: u8,
    pub rx_sparkline: Vec<u8>,
    pub tx_sparkline: Vec<u8>,
}
