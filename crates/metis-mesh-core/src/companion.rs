//! MeshCore companion protocol frames (host side of the BLE NUS link).
//!
//! The Android/iOS MeshCore app talks to a companion over the Nordic UART Service. Each BLE
//! write to the RX characteristic is exactly one protocol frame: `[command_byte, payload...]`.
//! Each response or push is one notification on the TX characteristic, framed the same way.
//!
//! This module is pure `no_std` and host-tested. It only encodes and decodes frames; the
//! firmware decides what each command does with its own stores. Layouts follow the MeshCore
//! companion protocol document (`docs/companion_protocol.md`).

use alloc::string::String;
use alloc::vec::Vec;

/// Companion command bytes (app -> device).
pub mod cmd {
    /// `CMD_APP_START`: identify the app; answered with `SELF_INFO`.
    pub const APP_START: u8 = 0x01;
    /// `CMD_SYNC_NEXT_MESSAGE`: fetch the next queued message or `NO_MORE_MSGS`.
    pub const SYNC_NEXT_MESSAGE: u8 = 0x0A;
    /// `CMD_GET_BATTERY`: answered with `BATTERY`.
    pub const GET_BATTERY: u8 = 0x14;
    /// `CMD_DEVICE_QUERY`: answered with `DEVICE_INFO`.
    pub const DEVICE_QUERY: u8 = 0x16;
    /// `CMD_GET_CHANNEL`: answered with `CHANNEL_INFO` (or `ERROR` when the slot is unused).
    pub const GET_CHANNEL: u8 = 0x1F;
}

/// Response and push bytes (device -> app).
pub mod rsp {
    /// `PACKET_OK`.
    pub const OK: u8 = 0x00;
    /// `PACKET_ERROR`, followed by one error code byte.
    pub const ERROR: u8 = 0x01;
    /// `PACKET_SELF_INFO`.
    pub const SELF_INFO: u8 = 0x05;
    /// `PACKET_NO_MORE_MSGS`.
    pub const NO_MORE_MSGS: u8 = 0x0A;
    /// `PACKET_BATTERY`.
    pub const BATTERY: u8 = 0x0C;
    /// `PACKET_DEVICE_INFO`.
    pub const DEVICE_INFO: u8 = 0x0D;
    /// `PACKET_CHANNEL_INFO`.
    pub const CHANNEL_INFO: u8 = 0x12;
}

/// `PACKET_ERROR` codes (from `examples/companion_radio/MyMesh.cpp`).
pub mod err {
    /// Unknown or unsupported command byte.
    pub const UNSUPPORTED_CMD: u8 = 1;
    /// Target (channel, contact, message) not found.
    pub const NOT_FOUND: u8 = 2;
    /// Internal queue or table full; retry later.
    pub const TABLE_FULL: u8 = 3;
    /// Operation not valid in the current state.
    pub const BAD_STATE: u8 = 4;
    /// Storage I/O failure.
    pub const FILE_IO_ERROR: u8 = 5;
    /// Invalid argument (bad length, out-of-range value).
    pub const ILLEGAL_ARG: u8 = 6;
}

/// Firmware version reported in `DEVICE_INFO`. Version 3 is the 80-byte layout; we do not yet
/// claim the v9+/v10+ trailing fields.
pub const DEVICE_INFO_FW_VERSION: u8 = 3;

/// Largest frame we accept on RX or emit on TX (the negotiated ATT MTU minus overhead).
pub const MAX_FRAME_LEN: usize = 244;

/// Maximum channel name length on the wire (32 bytes, null-terminated).
pub const CHANNEL_NAME_LEN: usize = 32;

/// Error while parsing an inbound frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompanionError {
    /// The frame had no command byte.
    Empty,
    /// The frame is longer than [`MAX_FRAME_LEN`].
    TooLong,
    /// The command's payload has the wrong length.
    BadLength,
}

/// A decoded command from the app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// `APP_START` with its optional application name.
    AppStart { app_name: String },
    /// `DEVICE_QUERY` with the protocol version the app supports.
    DeviceQuery { app_version: u8 },
    /// `GET_BATTERY`.
    GetBattery,
    /// `SYNC_NEXT_MESSAGE`.
    SyncNextMessage,
    /// `GET_CHANNEL` for one slot.
    GetChannel { index: u8 },
    /// Any command byte this build does not implement.
    Unknown { code: u8 },
}

/// Parses one inbound frame (one BLE write).
pub fn parse_command(frame: &[u8]) -> Result<Command, CompanionError> {
    if frame.is_empty() {
        return Err(CompanionError::Empty);
    }
    if frame.len() > MAX_FRAME_LEN {
        return Err(CompanionError::TooLong);
    }
    let payload = &frame[1..];
    match frame[0] {
        cmd::APP_START => {
            // Bytes 1-7 are reserved; the optional application name starts at byte 8.
            let app_name = if payload.len() > 7 {
                String::from_utf8_lossy(&payload[7..]).into_owned()
            } else {
                String::new()
            };
            Ok(Command::AppStart { app_name })
        }
        cmd::DEVICE_QUERY => {
            let app_version = *payload.first().ok_or(CompanionError::BadLength)?;
            Ok(Command::DeviceQuery { app_version })
        }
        cmd::GET_BATTERY => Ok(Command::GetBattery),
        cmd::SYNC_NEXT_MESSAGE => Ok(Command::SyncNextMessage),
        cmd::GET_CHANNEL => {
            let index = *payload.first().ok_or(CompanionError::BadLength)?;
            Ok(Command::GetChannel { index })
        }
        code => Ok(Command::Unknown { code }),
    }
}

/// Fields for `PACKET_SELF_INFO` (describes this node to the app).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelfInfo<'a> {
    /// Advertisement type (0 = none, 1 = chat node).
    pub adv_type: u8,
    /// Current TX power in dBm.
    pub tx_power_dbm: u8,
    /// Maximum TX power in dBm.
    pub max_tx_power_dbm: u8,
    /// Ed25519 public key of this node.
    pub public_key: [u8; 32],
    /// Advertised latitude in micro-degrees (degrees * 1e6).
    pub latitude_e6: i32,
    /// Advertised longitude in micro-degrees (degrees * 1e6).
    pub longitude_e6: i32,
    /// Multi-ACK setting.
    pub multi_acks: u8,
    /// Advertisement location policy.
    pub location_policy: u8,
    /// Telemetry mode bitfield.
    pub telemetry_mode: u8,
    /// Whether the app must add contacts manually.
    pub manual_add_contacts: bool,
    /// Radio frequency on the wire: MHz * 1000 (for example 910525 for 910.525 MHz).
    pub radio_frequency_khz: u32,
    /// Radio bandwidth on the wire: kHz * 1000 (for example 62500 for 62.5 kHz).
    pub radio_bandwidth_khz: u32,
    /// LoRa spreading factor.
    pub radio_spreading_factor: u8,
    /// LoRa coding rate.
    pub radio_coding_rate: u8,
    /// Device name (UTF-8, no terminator).
    pub name: &'a str,
}

/// Encodes `PACKET_SELF_INFO`.
pub fn encode_self_info(info: &SelfInfo<'_>) -> Vec<u8> {
    let mut out = Vec::with_capacity(58 + info.name.len());
    out.push(rsp::SELF_INFO);
    out.push(info.adv_type);
    out.push(info.tx_power_dbm);
    out.push(info.max_tx_power_dbm);
    out.extend_from_slice(&info.public_key);
    out.extend_from_slice(&info.latitude_e6.to_le_bytes());
    out.extend_from_slice(&info.longitude_e6.to_le_bytes());
    out.push(info.multi_acks);
    out.push(info.location_policy);
    out.push(info.telemetry_mode);
    out.push(u8::from(info.manual_add_contacts));
    out.extend_from_slice(&info.radio_frequency_khz.to_le_bytes());
    out.extend_from_slice(&info.radio_bandwidth_khz.to_le_bytes());
    out.push(info.radio_spreading_factor);
    out.push(info.radio_coding_rate);
    let name_budget = MAX_FRAME_LEN.saturating_sub(out.len());
    let name = truncate_utf8(info.name, name_budget);
    out.extend_from_slice(name.as_bytes());
    out
}

/// Fields for `PACKET_DEVICE_INFO`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo<'a> {
    /// Maximum contacts. The wire carries `max / 2` (one byte).
    pub max_contacts: u16,
    /// Maximum channel slots.
    pub max_channels: u8,
    /// The 6-digit BLE pairing PIN, sent as a little-endian u32.
    pub ble_pin: u32,
    /// Firmware build string (up to 12 bytes).
    pub firmware_build: &'a str,
    /// Hardware model string (up to 40 bytes).
    pub model: &'a str,
    /// Firmware version string (up to 20 bytes).
    pub version: &'a str,
}

/// Encodes `PACKET_DEVICE_INFO` at firmware version 3 (80 bytes).
pub fn encode_device_info(info: &DeviceInfo<'_>) -> Vec<u8> {
    let mut out = Vec::with_capacity(80);
    out.push(rsp::DEVICE_INFO);
    out.push(DEVICE_INFO_FW_VERSION);
    out.push((info.max_contacts / 2).min(255) as u8);
    out.push(info.max_channels);
    out.extend_from_slice(&info.ble_pin.to_le_bytes());
    push_fixed_str(&mut out, info.firmware_build, 12);
    push_fixed_str(&mut out, info.model, 40);
    push_fixed_str(&mut out, info.version, 20);
    out
}

/// Encodes `PACKET_BATTERY`.
pub fn encode_battery(millivolts: u16, used_storage_kb: u32, total_storage_kb: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(11);
    out.push(rsp::BATTERY);
    out.extend_from_slice(&millivolts.to_le_bytes());
    out.extend_from_slice(&used_storage_kb.to_le_bytes());
    out.extend_from_slice(&total_storage_kb.to_le_bytes());
    out
}

/// Encodes `PACKET_CHANNEL_INFO` (index, 32-byte null-padded name, 16-byte secret).
pub fn encode_channel_info(index: u8, name: &str, secret: &[u8; 16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(50);
    out.push(rsp::CHANNEL_INFO);
    out.push(index);
    push_fixed_str(&mut out, name, CHANNEL_NAME_LEN);
    out.extend_from_slice(secret);
    out
}

/// Encodes `PACKET_OK` with no value.
pub fn encode_ok() -> Vec<u8> {
    alloc::vec![rsp::OK]
}

/// Encodes `PACKET_ERROR` with one error code.
pub fn encode_error(code: u8) -> Vec<u8> {
    alloc::vec![rsp::ERROR, code]
}

/// Encodes `PACKET_NO_MORE_MSGS`.
pub fn encode_no_more_msgs() -> Vec<u8> {
    alloc::vec![rsp::NO_MORE_MSGS]
}

/// Appends `s` padded with zeros to exactly `width` bytes, truncated on a char boundary.
fn push_fixed_str(out: &mut Vec<u8>, s: &str, width: usize) {
    let text = truncate_utf8(s, width);
    out.extend_from_slice(text.as_bytes());
    for _ in text.len()..width {
        out.push(0);
    }
}

/// Returns the longest prefix of `s` that fits in `max_bytes` and ends on a char boundary.
fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Product identity reported in `DEVICE_INFO`.
pub const DEVICE_MODEL: &str = "LILYGO T-Deck Plus";
/// Firmware product line reported in `DEVICE_INFO`.
pub const DEVICE_VERSION: &str = "Metis Mesh OS";
/// Build string reported in `DEVICE_INFO`.
pub const DEVICE_BUILD: &str = "metis-mesh 0.1";

/// One companion channel slot (channel name plus 16-byte shared secret).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelSlot {
    /// Channel name (empty slots are skipped by `GET_CHANNEL` callers).
    pub name: String,
    /// 16-byte channel secret.
    pub secret: [u8; 16],
}

/// Live node state the companion app reads. The firmware refreshes this snapshot whenever the
/// underlying settings, identity, or battery values change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompanionSnapshot {
    /// Node name shown by the app.
    pub node_name: String,
    /// Ed25519 public key of this node.
    pub public_key: [u8; 32],
    /// Advertised latitude in micro-degrees (0 when GPS/position sharing is off).
    pub latitude_e6: i32,
    /// Advertised longitude in micro-degrees (0 when GPS/position sharing is off).
    pub longitude_e6: i32,
    /// Current TX power in dBm.
    pub tx_power_dbm: u8,
    /// Maximum TX power in dBm.
    pub max_tx_power_dbm: u8,
    /// Radio frequency on the wire: kHz * 1000 units (see [`SelfInfo::radio_frequency_khz`]).
    pub radio_frequency_khz: u32,
    /// Radio bandwidth on the wire (see [`SelfInfo::radio_bandwidth_khz`]).
    pub radio_bandwidth_khz: u32,
    /// LoRa spreading factor.
    pub radio_spreading_factor: u8,
    /// LoRa coding rate.
    pub radio_coding_rate: u8,
    /// Battery voltage in millivolts (0 if unknown).
    pub battery_mv: u16,
    /// Used flash/SD storage in KiB.
    pub storage_used_kb: u32,
    /// Total storage in KiB.
    pub storage_total_kb: u32,
    /// Maximum contacts the node can store (0 until contact bridging exists).
    pub max_contacts: u16,
    /// Configured channel slots, in index order.
    pub channels: Vec<ChannelSlot>,
}

/// Answers one inbound companion frame with exactly one outbound frame.
///
/// When `authenticated` is false (link not encrypted+MITM), the BT PIN is never returned
/// (`DEVICE_QUERY` sends `0`) and private channel secrets are zeroed. The well-known
/// `#Public` channel secret may still be returned because it is public knowledge.
///
/// Commands that the bridge does not implement yet get `ERROR UNSUPPORTED_CMD`, so the app
/// always receives a well-formed reply and never waits for a timeout.
pub fn respond(
    frame: &[u8],
    snapshot: &CompanionSnapshot,
    ble_pin: u32,
    authenticated: bool,
) -> Vec<u8> {
    let command = match parse_command(frame) {
        Ok(command) => command,
        Err(_) => return encode_error(err::ILLEGAL_ARG),
    };
    match command {
        Command::AppStart { .. } => encode_self_info(&SelfInfo {
            adv_type: 1,
            tx_power_dbm: snapshot.tx_power_dbm,
            max_tx_power_dbm: snapshot.max_tx_power_dbm,
            public_key: snapshot.public_key,
            latitude_e6: snapshot.latitude_e6,
            longitude_e6: snapshot.longitude_e6,
            multi_acks: 0,
            location_policy: 0,
            telemetry_mode: 0,
            manual_add_contacts: false,
            radio_frequency_khz: snapshot.radio_frequency_khz,
            radio_bandwidth_khz: snapshot.radio_bandwidth_khz,
            radio_spreading_factor: snapshot.radio_spreading_factor,
            radio_coding_rate: snapshot.radio_coding_rate,
            name: &snapshot.node_name,
        }),
        Command::DeviceQuery { .. } => encode_device_info(&DeviceInfo {
            max_contacts: snapshot.max_contacts,
            max_channels: u8::try_from(snapshot.channels.len()).unwrap_or(u8::MAX),
            ble_pin: if authenticated { ble_pin } else { 0 },
            firmware_build: DEVICE_BUILD,
            model: DEVICE_MODEL,
            version: DEVICE_VERSION,
        }),
        Command::GetBattery => encode_battery(
            snapshot.battery_mv,
            snapshot.storage_used_kb,
            snapshot.storage_total_kb,
        ),
        // No offline message queue is bridged yet, so the app is told there is nothing pending.
        Command::SyncNextMessage => encode_no_more_msgs(),
        Command::GetChannel { index } => match snapshot.channels.get(usize::from(index)) {
            Some(slot) => {
                let secret = if authenticated
                    || slot.secret == crate::meshcore::PUBLIC_CHANNEL_KEY
                {
                    slot.secret
                } else {
                    [0u8; 16]
                };
                encode_channel_info(index, &slot.name, &secret)
            }
            None => encode_error(err::NOT_FOUND),
        },
        Command::Unknown { .. } => encode_error(err::UNSUPPORTED_CMD),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_start_matches_doc_example() {
        // Doc example: 01 00 00 00 00 00 00 00 "mccli"
        let frame = [0x01, 0, 0, 0, 0, 0, 0, 0, b'm', b'c', b'c', b'l', b'i'];
        assert_eq!(
            parse_command(&frame),
            Ok(Command::AppStart {
                app_name: String::from("mccli")
            })
        );
    }

    #[test]
    fn app_start_without_name_is_accepted() {
        assert_eq!(
            parse_command(&[0x01]),
            Ok(Command::AppStart {
                app_name: String::new()
            })
        );
    }

    #[test]
    fn device_query_matches_doc_example_and_needs_version_byte() {
        assert_eq!(
            parse_command(&[0x16, 0x03]),
            Ok(Command::DeviceQuery { app_version: 3 })
        );
        assert_eq!(parse_command(&[0x16]), Err(CompanionError::BadLength));
    }

    #[test]
    fn simple_commands_and_channel_index_parse() {
        assert_eq!(parse_command(&[0x14]), Ok(Command::GetBattery));
        assert_eq!(parse_command(&[0x0A]), Ok(Command::SyncNextMessage));
        assert_eq!(parse_command(&[0x1F, 0x01]), Ok(Command::GetChannel { index: 1 }));
        assert_eq!(parse_command(&[0x1F]), Err(CompanionError::BadLength));
    }

    #[test]
    fn unknown_and_malformed_frames_never_panic() {
        assert_eq!(parse_command(&[]), Err(CompanionError::Empty));
        assert_eq!(parse_command(&[0xEE, 1, 2]), Ok(Command::Unknown { code: 0xEE }));
        let too_long = [0u8; MAX_FRAME_LEN + 1];
        assert_eq!(parse_command(&too_long), Err(CompanionError::TooLong));
        // Invalid UTF-8 in the app name is replaced, not rejected.
        let bad = [0x01, 0, 0, 0, 0, 0, 0, 0, 0xFF];
        assert!(matches!(parse_command(&bad), Ok(Command::AppStart { .. })));
    }

    #[test]
    fn device_info_is_80_bytes_with_little_endian_pin() {
        let out = encode_device_info(&DeviceInfo {
            max_contacts: 100,
            max_channels: 8,
            ble_pin: 123_456,
            firmware_build: "build-1",
            model: "LILYGO T-Deck Plus",
            version: "0.1.0",
        });
        assert_eq!(out.len(), 80);
        assert_eq!(out[0], rsp::DEVICE_INFO);
        assert_eq!(out[1], DEVICE_INFO_FW_VERSION);
        assert_eq!(out[2], 50);
        assert_eq!(out[3], 8);
        assert_eq!(&out[4..8], &123_456u32.to_le_bytes());
        assert_eq!(&out[8..15], b"build-1");
        assert_eq!(out[15], 0, "build string is null-padded");
        assert_eq!(&out[20..38], b"LILYGO T-Deck Plus");
        assert_eq!(out[38], 0, "model string is null-padded");
    }

    #[test]
    fn self_info_layout_matches_doc_offsets() {
        let key = [0xAB; 32];
        let out = encode_self_info(&SelfInfo {
            adv_type: 1,
            tx_power_dbm: 17,
            max_tx_power_dbm: 22,
            public_key: key,
            latitude_e6: -33_865_000,
            longitude_e6: 151_209_000,
            multi_acks: 0,
            location_policy: 1,
            telemetry_mode: 2,
            manual_add_contacts: true,
            radio_frequency_khz: 910_525,
            radio_bandwidth_khz: 62_500,
            radio_spreading_factor: 7,
            radio_coding_rate: 5,
            name: "Rose",
        });
        assert_eq!(out[0], rsp::SELF_INFO);
        assert_eq!(out[1], 1);
        assert_eq!(out[2], 17);
        assert_eq!(out[3], 22);
        assert_eq!(&out[4..36], &key);
        assert_eq!(&out[36..40], &(-33_865_000i32).to_le_bytes());
        assert_eq!(&out[40..44], &151_209_000i32.to_le_bytes());
        assert_eq!(out[47], 1, "manual add contacts bool");
        assert_eq!(&out[48..52], &910_525u32.to_le_bytes());
        assert_eq!(&out[52..56], &62_500u32.to_le_bytes());
        assert_eq!(out[56], 7);
        assert_eq!(out[57], 5);
        assert_eq!(&out[58..], b"Rose");
    }

    #[test]
    fn battery_and_channel_and_errors_encode() {
        let b = encode_battery(3972, 128, 4096);
        assert_eq!(b[0], rsp::BATTERY);
        assert_eq!(&b[1..3], &3972u16.to_le_bytes());
        assert_eq!(b.len(), 11);

        let secret = [7u8; 16];
        let c = encode_channel_info(2, "Public", &secret);
        assert_eq!(c.len(), 50);
        assert_eq!(c[1], 2);
        assert_eq!(&c[2..8], b"Public");
        assert_eq!(c[8], 0);
        assert_eq!(&c[34..50], &secret);

        assert_eq!(encode_error(err::UNSUPPORTED_CMD), alloc::vec![rsp::ERROR, 1]);
        assert_eq!(encode_ok(), alloc::vec![rsp::OK]);
        assert_eq!(encode_no_more_msgs(), alloc::vec![rsp::NO_MORE_MSGS]);
    }

    #[test]
    fn long_names_are_truncated_on_a_char_boundary() {
        let long = "ééééééééééééééééééééééééééééééééééééééééé"; // 2 bytes per char
        let mut out = Vec::new();
        push_fixed_str(&mut out, long, 5);
        assert_eq!(out.len(), 5);
        assert!(core::str::from_utf8(&out[..4]).is_ok());
        assert_eq!(out[4], 0);
    }
}

#[cfg(test)]
mod respond_tests {
    use super::*;

    fn snapshot() -> CompanionSnapshot {
        CompanionSnapshot {
            node_name: String::from("Metis-01"),
            public_key: [0x42; 32],
            latitude_e6: 0,
            longitude_e6: 0,
            tx_power_dbm: 22,
            max_tx_power_dbm: 22,
            radio_frequency_khz: 910_525,
            radio_bandwidth_khz: 62_500,
            radio_spreading_factor: 7,
            radio_coding_rate: 5,
            battery_mv: 4100,
            storage_used_kb: 10,
            storage_total_kb: 100,
            max_contacts: 0,
            channels: alloc::vec![ChannelSlot {
                name: String::from("Public"),
                secret: [7; 16],
            }],
        }
    }

    #[test]
    fn app_start_returns_self_info() {
        let reply = respond(
            &[cmd::APP_START, 0, 0, 0, 0, 0, 0, 0, b'a'],
            &snapshot(),
            123456,
            true,
        );
        assert_eq!(reply[0], rsp::SELF_INFO);
        assert_eq!(&reply[1 + 3 + 32..1 + 3 + 32 + 4], &0i32.to_le_bytes());
        assert_eq!(&reply[reply.len() - 8..], b"Metis-01");
    }

    #[test]
    fn device_query_carries_the_pin_and_model() {
        let reply = respond(&[cmd::DEVICE_QUERY, 3], &snapshot(), 654321, true);
        assert_eq!(reply[0], rsp::DEVICE_INFO);
        assert_eq!(&reply[4..8], &654321u32.to_le_bytes());
        assert_eq!(&reply[20..20 + 18], b"LILYGO T-Deck Plus");
    }

    #[test]
    fn device_query_hides_pin_when_unauthenticated() {
        let reply = respond(&[cmd::DEVICE_QUERY, 3], &snapshot(), 654321, false);
        assert_eq!(reply[0], rsp::DEVICE_INFO);
        assert_eq!(&reply[4..8], &0u32.to_le_bytes());
    }

    #[test]
    fn channel_lookup_and_missing_slots() {
        let snap = snapshot();
        let ok = respond(&[cmd::GET_CHANNEL, 0], &snap, 0, true);
        assert_eq!(ok[0], rsp::CHANNEL_INFO);
        assert_eq!(ok[1], 0);
        assert_eq!(&ok[2..8], b"Public");
        assert_eq!(
            respond(&[cmd::GET_CHANNEL, 9], &snap, 0, true),
            encode_error(err::NOT_FOUND)
        );
    }

    #[test]
    fn get_channel_zeros_private_secret_when_unauthenticated() {
        let mut snap = snapshot();
        snap.channels.push(ChannelSlot {
            name: String::from("Secret"),
            secret: [0xAB; 16],
        });
        let reply = respond(&[cmd::GET_CHANNEL, 1], &snap, 0, false);
        assert_eq!(reply[0], rsp::CHANNEL_INFO);
        assert_eq!(&reply[reply.len() - 16..], &[0u8; 16]);

        // Well-known Public key may still be disclosed.
        let mut public = snapshot();
        public.channels[0].secret = crate::meshcore::PUBLIC_CHANNEL_KEY;
        let pub_reply = respond(&[cmd::GET_CHANNEL, 0], &public, 0, false);
        assert_eq!(&pub_reply[pub_reply.len() - 16..], &crate::meshcore::PUBLIC_CHANNEL_KEY);
    }

    #[test]
    fn sync_battery_and_unknown_commands_always_reply() {
        let snap = snapshot();
        assert_eq!(
            respond(&[cmd::SYNC_NEXT_MESSAGE], &snap, 0, true),
            encode_no_more_msgs()
        );
        assert_eq!(respond(&[cmd::GET_BATTERY], &snap, 0, true)[0], rsp::BATTERY);
        assert_eq!(
            respond(&[0x7E], &snap, 0, true),
            encode_error(err::UNSUPPORTED_CMD)
        );
        assert_eq!(respond(&[], &snap, 0, true), encode_error(err::ILLEGAL_ARG));
        assert_eq!(
            respond(&[cmd::DEVICE_QUERY], &snap, 0, true),
            encode_error(err::ILLEGAL_ARG)
        );
    }
}
