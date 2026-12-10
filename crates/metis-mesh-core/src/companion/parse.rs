use alloc::string::String;
use super::constants::cmd;
use super::types::{CompanionContact, MAX_PATH_SIZE};
use super::util::{name_from_fixed32, read_i32_le, read_u32_le};

/// Largest frame we accept on RX or emit on TX (negotiated ATT MTU minus overhead).
pub const MAX_FRAME_LEN: usize = 244;

/// Maximum channel name length on the wire (32 bytes, null-terminated).
pub const CHANNEL_NAME_LEN: usize = 32;

/// Error while parsing an inbound frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompanionError {
    Empty,
    TooLong,
    BadLength,
}

/// A decoded command from the app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    AppStart { app_name: String },
    DeviceQuery { app_version: u8 },
    GetBattery,
    SyncNextMessage,
    GetChannel { index: u8 },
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

/// Parses contact fields after the command byte (`CMD_ADD_UPDATE_CONTACT` payload).
pub fn parse_contact_from_add_frame(payload: &[u8]) -> Option<CompanionContact> {
    const MIN: usize = 32 + 3 + MAX_PATH_SIZE + 32;
    if payload.len() < MIN {
        return None;
    }
    let mut i = 0;
    let mut public_key = [0u8; 32];
    public_key.copy_from_slice(&payload[i..i + 32]);
    i += 32;
    let adv_type = payload[i];
    i += 1;
    let flags = payload[i];
    i += 1;
    let out_path_len = payload[i];
    i += 1;
    let mut out_path = [0u8; MAX_PATH_SIZE];
    out_path.copy_from_slice(&payload[i..i + MAX_PATH_SIZE]);
    i += MAX_PATH_SIZE;
    let name = name_from_fixed32(&payload[i..i + 32]);
    i += 32;
    let last_advert_timestamp = read_u32_le(&payload[i..])?;
    i += 4;
    let (gps_lat, gps_lon, lastmod) = if payload.len() >= i + 12 {
        let lat = read_i32_le(&payload[i..])?;
        i += 4;
        let lon = read_i32_le(&payload[i..])?;
        i += 4;
        let lm = read_u32_le(&payload[i..])?;
        (lat, lon, lm)
    } else {
        (0, 0, 0)
    };
    Some(CompanionContact {
        public_key,
        adv_type,
        flags,
        out_path_len,
        out_path,
        name,
        last_advert_timestamp,
        gps_lat,
        gps_lon,
        lastmod,
    })
}
