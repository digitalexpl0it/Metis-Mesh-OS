use alloc::string::String;
use alloc::vec::Vec;

pub const MAX_PATH_SIZE: usize = 64;
pub const OFFLINE_QUEUE_CAP: usize = 16;

/// Firmware version reported in `DEVICE_INFO` (80-byte v3 layout).
pub const DEVICE_INFO_FW_VERSION: u8 = 3;

/// Product identity reported in `DEVICE_INFO`.
pub const DEVICE_MODEL: &str = "LILYGO T-Deck Plus";
/// Firmware product line reported in `DEVICE_INFO`.
pub const DEVICE_VERSION: &str = "Metis Mesh OS";
/// Build string reported in `DEVICE_INFO`.
pub const DEVICE_BUILD: &str = "metis-mesh 0.1";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompanionContact {
    pub public_key: [u8; 32],
    pub adv_type: u8,
    pub flags: u8,
    pub out_path_len: u8,
    pub out_path: [u8; MAX_PATH_SIZE],
    pub name: String,
    pub last_advert_timestamp: u32,
    pub gps_lat: i32,
    pub gps_lon: i32,
    pub lastmod: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelSlot {
    pub name: String,
    pub secret: [u8; 16],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompanionSnapshot {
    pub node_name: String,
    pub public_key: [u8; 32],
    pub latitude_e6: i32,
    pub longitude_e6: i32,
    pub tx_power_dbm: u8,
    pub max_tx_power_dbm: u8,
    pub radio_frequency_khz: u32,
    pub radio_bandwidth_khz: u32,
    pub radio_spreading_factor: u8,
    pub radio_coding_rate: u8,
    pub battery_mv: u16,
    pub storage_used_kb: u32,
    pub storage_total_kb: u32,
    pub max_contacts: u16,
    pub channels: Vec<ChannelSlot>,
    pub contacts: Vec<CompanionContact>,
    pub unix_time: u32,
    pub path_hash_bytes: u8,
    pub af: u8,
    pub rx_delay: u8,
    pub tx_delay_factor: u8,
    pub flood_scope_name: String,
    pub flood_scope_key: [u8; 16],
    pub autoadd_config: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelfInfo<'a> {
    pub adv_type: u8,
    pub tx_power_dbm: u8,
    pub max_tx_power_dbm: u8,
    pub public_key: [u8; 32],
    pub latitude_e6: i32,
    pub longitude_e6: i32,
    pub multi_acks: u8,
    pub location_policy: u8,
    pub telemetry_mode: u8,
    pub manual_add_contacts: bool,
    pub radio_frequency_khz: u32,
    pub radio_bandwidth_khz: u32,
    pub radio_spreading_factor: u8,
    pub radio_coding_rate: u8,
    pub name: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo<'a> {
    pub max_contacts: u16,
    pub max_channels: u8,
    pub ble_pin: u32,
    pub firmware_build: &'a str,
    pub model: &'a str,
    pub version: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompanionIntent {
    SetDeviceTime(u32),
    SetAdvertName(String),
    SetAdvertLatLon { lat_e6: i32, lon_e6: i32 },
    SendSelfAdvert { flood: bool },
    SendTxtMsg {
        txt_type: u8,
        attempt: u8,
        timestamp: u32,
        pubkey_prefix: [u8; 6],
        text: String,
    },
    SendChannelTxt {
        channel_idx: u8,
        timestamp: u32,
        text: String,
    },
    AddUpdateContact(CompanionContact),
    RemoveContact([u8; 32]),
    ResetPath([u8; 32]),
    SetChannel {
        index: u8,
        name: String,
        secret: [u8; 16],
    },
    ImportContact(Vec<u8>),
    ShareContact([u8; 32]),
    SetRadioParams {
        freq_khz: u32,
        bw_khz: u32,
        sf: u8,
        cr: u8,
    },
    SetRadioTxPower(u8),
    SetTuningParams {
        rx_delay: u8,
        af: u8,
        tx_delay_factor: u8,
    },
    SetOtherParams(u8),
    SetDevicePin(u32),
    SetPathHashMode(u8),
    Reboot,
    FactoryResetSettings,
    SendRawData(Vec<u8>),
    SendRawPacket(Vec<u8>),
    SendChannelData {
        channel_idx: u8,
        path_len: u8,
        path: Vec<u8>,
        data_type: u16,
        payload: Vec<u8>,
    },
    SendLogin {
        pubkey: [u8; 32],
        password: String,
    },
    SendStatusReq([u8; 32]),
    SendTelemetryReq([u8; 32]),
    SendAnonReq {
        pubkey: [u8; 32],
        payload: Vec<u8>,
    },
    SendBinaryReq {
        pubkey: [u8; 32],
        req_type: u8,
        payload: Vec<u8>,
    },
    SendControlData(Vec<u8>),
    SendTracePath(Vec<u8>),
    SendPathDiscovery([u8; 32]),
    Logout([u8; 32]),
    /// Reply (`OK` / `NOT_FOUND`) is sent by firmware from its live session table.
    HasConnection([u8; 32]),
    SetFloodScopeKey {
        scoped: bool,
        key: Option<[u8; 16]>,
    },
    SetDefaultFloodScope {
        name: String,
        key: [u8; 16],
    },
    ClearDefaultFloodScope,
    SetAutoAddConfig(u8),
    RunCli(String),
    SignStart,
    SignData(Vec<u8>),
    SignFinish,
    SetCustomVar {
        name: String,
        value: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompanionResult {
    pub replies: Vec<Vec<u8>>,
    pub intents: Vec<CompanionIntent>,
}

pub struct CompanionCtx<'a> {
    pub snapshot: &'a CompanionSnapshot,
    pub ble_pin: u32,
    pub authenticated: bool,
    pub offline: &'a mut super::offline::OfflineMsgQueue,
}

impl CompanionResult {
    pub fn single(reply: Vec<u8>) -> Self {
        Self {
            replies: alloc::vec![reply],
            intents: Vec::new(),
        }
    }

    pub fn single_ok_intent(reply: Vec<u8>, intent: CompanionIntent) -> Self {
        Self {
            replies: alloc::vec![reply],
            intents: alloc::vec![intent],
        }
    }

    /// No immediate reply: firmware answers after the radio TX (`RESP_CODE_SENT` or error).
    pub fn deferred(intent: CompanionIntent) -> Self {
        Self {
            replies: Vec::new(),
            intents: alloc::vec![intent],
        }
    }

    pub fn single_error(code: u8) -> Self {
        Self {
            replies: alloc::vec![alloc::vec![super::constants::rsp::ERROR, code]],
            intents: Vec::new(),
        }
    }
}