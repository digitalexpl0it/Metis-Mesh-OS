//! MeshCore companion protocol command, response, push, and error codes.

/// Companion command bytes (app → device), from MeshCore `MyMesh.cpp`.
pub mod cmd {
    pub const APP_START: u8 = 0x01;
    pub const SEND_TXT_MSG: u8 = 0x02;
    pub const SEND_CHANNEL_TXT_MSG: u8 = 0x03;
    pub const GET_CONTACTS: u8 = 0x04;
    pub const GET_DEVICE_TIME: u8 = 0x05;
    pub const SET_DEVICE_TIME: u8 = 0x06;
    pub const SEND_SELF_ADVERT: u8 = 0x07;
    pub const SET_ADVERT_NAME: u8 = 0x08;
    pub const ADD_UPDATE_CONTACT: u8 = 0x09;
    pub const SYNC_NEXT_MESSAGE: u8 = 0x0A;
    pub const SET_RADIO_PARAMS: u8 = 0x0B;
    pub const SET_RADIO_TX_POWER: u8 = 0x0C;
    pub const RESET_PATH: u8 = 0x0D;
    pub const SET_ADVERT_LATLON: u8 = 0x0E;
    pub const REMOVE_CONTACT: u8 = 0x0F;
    pub const SHARE_CONTACT: u8 = 0x10;
    pub const EXPORT_CONTACT: u8 = 0x11;
    pub const IMPORT_CONTACT: u8 = 0x12;
    pub const REBOOT: u8 = 0x13;
    pub const GET_BATTERY: u8 = 0x14;
    pub const SET_TUNING_PARAMS: u8 = 0x15;
    pub const DEVICE_QUERY: u8 = 0x16;
    pub const EXPORT_PRIVATE_KEY: u8 = 0x17;
    pub const IMPORT_PRIVATE_KEY: u8 = 0x18;
    pub const SEND_RAW_DATA: u8 = 0x19;
    pub const SEND_LOGIN: u8 = 0x1A;
    pub const SEND_STATUS_REQ: u8 = 0x1B;
    pub const HAS_CONNECTION: u8 = 0x1C;
    pub const LOGOUT: u8 = 0x1D;
    pub const GET_CONTACT_BY_KEY: u8 = 0x1E;
    pub const GET_CHANNEL: u8 = 0x1F;
    pub const SET_CHANNEL: u8 = 0x20;
    pub const SIGN_START: u8 = 0x21;
    pub const SIGN_DATA: u8 = 0x22;
    pub const SIGN_FINISH: u8 = 0x23;
    pub const SEND_TRACE_PATH: u8 = 0x24;
    pub const SET_DEVICE_PIN: u8 = 0x25;
    pub const SET_OTHER_PARAMS: u8 = 0x26;
    pub const SEND_TELEMETRY_REQ: u8 = 0x27;
    pub const GET_CUSTOM_VARS: u8 = 0x28;
    pub const SET_CUSTOM_VAR: u8 = 0x29;
    pub const GET_ADVERT_PATH: u8 = 0x2A;
    pub const GET_TUNING_PARAMS: u8 = 0x2B;
    /// Reserved gap (no command 44–49 in reference firmware).
    pub const SEND_BINARY_REQ: u8 = 0x32;
    pub const FACTORY_RESET: u8 = 0x33;
    pub const SEND_PATH_DISCOVERY_REQ: u8 = 0x34;
    /// Reserved gap at 53 (0x35).
    pub const SET_FLOOD_SCOPE_KEY: u8 = 0x36;
    pub const SEND_CONTROL_DATA: u8 = 0x37;
    pub const GET_STATS: u8 = 0x38;
    pub const SEND_ANON_REQ: u8 = 0x39;
    pub const SET_AUTOADD_CONFIG: u8 = 0x3A;
    pub const GET_AUTOADD_CONFIG: u8 = 0x3B;
    pub const GET_ALLOWED_REPEAT_FREQ: u8 = 0x3C;
    pub const SET_PATH_HASH_MODE: u8 = 0x3D;
    pub const SEND_CHANNEL_DATA: u8 = 0x3E;
    pub const SET_DEFAULT_FLOOD_SCOPE: u8 = 0x3F;
    pub const GET_DEFAULT_FLOOD_SCOPE: u8 = 0x40;
    pub const SEND_RAW_PACKET: u8 = 0x41;
    pub const RUN_CLI: u8 = 0x42;
}

/// Response bytes (device → app).
pub mod rsp {
    pub const OK: u8 = 0x00;
    pub const ERROR: u8 = 0x01;
    pub const CONTACTS_START: u8 = 0x02;
    pub const CONTACT: u8 = 0x03;
    pub const END_OF_CONTACTS: u8 = 0x04;
    pub const SELF_INFO: u8 = 0x05;
    pub const SENT: u8 = 0x06;
    pub const CONTACT_MSG_RECV: u8 = 0x07;
    pub const CHANNEL_MSG_RECV: u8 = 0x08;
    pub const CURR_TIME: u8 = 0x09;
    pub const NO_MORE_MSGS: u8 = 0x0A;
    pub const EXPORT_CONTACT: u8 = 0x0B;
    pub const BATTERY: u8 = 0x0C;
    pub const DEVICE_INFO: u8 = 0x0D;
    pub const PRIVATE_KEY: u8 = 0x0E;
    pub const DISABLED: u8 = 0x0F;
    pub const CONTACT_MSG_RECV_V3: u8 = 0x10;
    pub const CHANNEL_MSG_RECV_V3: u8 = 0x11;
    pub const CHANNEL_INFO: u8 = 0x12;
    pub const SIGN_START: u8 = 0x13;
    pub const SIGNATURE: u8 = 0x14;
    pub const CUSTOM_VARS: u8 = 0x15;
    pub const ADVERT_PATH: u8 = 0x16;
    pub const TUNING_PARAMS: u8 = 0x17;
    pub const STATS: u8 = 0x18;
    pub const AUTOADD_CONFIG: u8 = 0x19;
    pub const ALLOWED_REPEAT_FREQ: u8 = 0x1A;
    pub const CHANNEL_DATA_RECV: u8 = 0x1B;
    pub const DEFAULT_FLOOD_SCOPE: u8 = 0x1C;
    pub const CLI_REPLY: u8 = 0x1D;
}

/// Asynchronous push notifications (device → app).
pub mod push {
    pub const ADVERT: u8 = 0x80;
    pub const PATH_UPDATED: u8 = 0x81;
    pub const SEND_CONFIRMED: u8 = 0x82;
    pub const MSG_WAITING: u8 = 0x83;
    pub const RAW_DATA: u8 = 0x84;
    pub const LOGIN_SUCCESS: u8 = 0x85;
    pub const LOGIN_FAIL: u8 = 0x86;
    pub const STATUS_RESPONSE: u8 = 0x87;
    pub const LOG_RX_DATA: u8 = 0x88;
    pub const TRACE_DATA: u8 = 0x89;
    pub const NEW_ADVERT: u8 = 0x8A;
    pub const TELEMETRY_RESPONSE: u8 = 0x8B;
    pub const BINARY_RESPONSE: u8 = 0x8C;
    pub const PATH_DISCOVERY_RESPONSE: u8 = 0x8D;
    pub const CONTROL_DATA: u8 = 0x8E;
    pub const CONTACT_DELETED: u8 = 0x8F;
    pub const CONTACTS_FULL: u8 = 0x90;
}

/// `PACKET_ERROR` codes (from MeshCore companion radio).
pub mod err {
    pub const UNSUPPORTED_CMD: u8 = 1;
    pub const NOT_FOUND: u8 = 2;
    pub const TABLE_FULL: u8 = 3;
    pub const BAD_STATE: u8 = 4;
    pub const FILE_IO_ERROR: u8 = 5;
    pub const ILLEGAL_ARG: u8 = 6;
}