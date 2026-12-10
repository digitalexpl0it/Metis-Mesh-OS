use alloc::vec::Vec;

use super::constants::{push, rsp};
use super::parse::CHANNEL_NAME_LEN;
use super::types::{CompanionContact, DeviceInfo, SelfInfo, DEVICE_INFO_FW_VERSION, MAX_PATH_SIZE};
use super::util::push_fixed_str;
use super::parse::MAX_FRAME_LEN;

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
    let name = super::util::truncate_utf8(info.name, name_budget);
    out.extend_from_slice(name.as_bytes());
    out
}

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

pub fn encode_battery(millivolts: u16, used_storage_kb: u32, total_storage_kb: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(11);
    out.push(rsp::BATTERY);
    out.extend_from_slice(&millivolts.to_le_bytes());
    out.extend_from_slice(&used_storage_kb.to_le_bytes());
    out.extend_from_slice(&total_storage_kb.to_le_bytes());
    out
}

pub fn encode_channel_info(index: u8, name: &str, secret: &[u8; 16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(50);
    out.push(rsp::CHANNEL_INFO);
    out.push(index);
    push_fixed_str(&mut out, name, CHANNEL_NAME_LEN);
    out.extend_from_slice(secret);
    out
}

pub fn encode_ok() -> Vec<u8> {
    alloc::vec![rsp::OK]
}

pub fn encode_error(code: u8) -> Vec<u8> {
    alloc::vec![rsp::ERROR, code]
}

pub fn encode_no_more_msgs() -> Vec<u8> {
    alloc::vec![rsp::NO_MORE_MSGS]
}

pub fn encode_disabled() -> Vec<u8> {
    alloc::vec![rsp::DISABLED]
}

pub fn encode_push_msg_waiting() -> Vec<u8> {
    alloc::vec![push::MSG_WAITING]
}

pub fn encode_contacts_start(count: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(5);
    out.push(rsp::CONTACTS_START);
    out.extend_from_slice(&count.to_le_bytes());
    out
}

pub fn encode_end_of_contacts(most_recent_lastmod: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(5);
    out.push(rsp::END_OF_CONTACTS);
    out.extend_from_slice(&most_recent_lastmod.to_le_bytes());
    out
}

pub fn encode_contact_frame(code: u8, c: &CompanionContact) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 32 + 3 + MAX_PATH_SIZE + 32 + 16);
    out.push(code);
    out.extend_from_slice(&c.public_key);
    out.push(c.adv_type);
    out.push(c.flags);
    out.push(c.out_path_len);
    out.extend_from_slice(&c.out_path);
    push_fixed_str(&mut out, &c.name, 32);
    out.extend_from_slice(&c.last_advert_timestamp.to_le_bytes());
    out.extend_from_slice(&c.gps_lat.to_le_bytes());
    out.extend_from_slice(&c.gps_lon.to_le_bytes());
    out.extend_from_slice(&c.lastmod.to_le_bytes());
    out
}

pub fn encode_curr_time(unix: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(5);
    out.push(rsp::CURR_TIME);
    out.extend_from_slice(&unix.to_le_bytes());
    out
}

pub fn encode_msg_sent(flood: bool, expected_ack: u32, est_timeout: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(10);
    out.push(rsp::SENT);
    out.push(u8::from(flood));
    out.extend_from_slice(&expected_ack.to_le_bytes());
    out.extend_from_slice(&est_timeout.to_le_bytes());
    out
}

pub fn encode_contact_msg_recv_v3(
    snr_x4: i8,
    pubkey_prefix: [u8; 6],
    path_len: u8,
    txt_type: u8,
    timestamp: u32,
    text: &str,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(20 + text.len());
    out.push(rsp::CONTACT_MSG_RECV_V3);
    out.push(snr_x4 as u8);
    out.push(0);
    out.push(0);
    out.extend_from_slice(&pubkey_prefix);
    out.push(path_len);
    out.push(txt_type);
    out.extend_from_slice(&timestamp.to_le_bytes());
    out.extend_from_slice(text.as_bytes());
    out
}

pub fn encode_channel_msg_recv_v3(
    snr_x4: i8,
    channel_idx: u8,
    path_len: u8,
    txt_type: u8,
    timestamp: u32,
    text: &str,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(15 + text.len());
    out.push(rsp::CHANNEL_MSG_RECV_V3);
    out.push(snr_x4 as u8);
    out.push(0);
    out.push(0);
    out.push(channel_idx);
    out.push(path_len);
    out.push(txt_type);
    out.extend_from_slice(&timestamp.to_le_bytes());
    out.extend_from_slice(text.as_bytes());
    out
}

pub fn encode_tuning_params(rx_millis: u32, af_millis: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(9);
    out.push(rsp::TUNING_PARAMS);
    out.extend_from_slice(&rx_millis.to_le_bytes());
    out.extend_from_slice(&af_millis.to_le_bytes());
    out
}

pub fn encode_stats_core_zeros() -> Vec<u8> {
    let mut out = Vec::with_capacity(11);
    out.push(rsp::STATS);
    out.push(0); // STATS_TYPE_CORE
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.push(0);
    out
}

pub fn encode_custom_vars_empty() -> Vec<u8> {
    alloc::vec![rsp::CUSTOM_VARS]
}

pub fn encode_autoadd_config(config: u8, max_hops: u8) -> Vec<u8> {
    alloc::vec![rsp::AUTOADD_CONFIG, config, max_hops]
}

pub fn encode_default_flood_scope(name: &str, key: &[u8; 16]) -> Vec<u8> {
    if name.is_empty() {
        return alloc::vec![rsp::DEFAULT_FLOOD_SCOPE];
    }
    let mut out = Vec::with_capacity(1 + 31 + 16);
    out.push(rsp::DEFAULT_FLOOD_SCOPE);
    push_fixed_str(&mut out, name, 31);
    out.extend_from_slice(key);
    out
}

pub fn encode_cli_reply(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + text.len());
    out.push(rsp::CLI_REPLY);
    out.extend_from_slice(text.as_bytes());
    out
}

pub fn encode_allowed_repeat_freq_empty() -> Vec<u8> {
    alloc::vec![rsp::ALLOWED_REPEAT_FREQ]
}