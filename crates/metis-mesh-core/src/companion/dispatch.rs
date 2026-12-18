use alloc::string::String;
use alloc::vec::Vec;

use super::constants::{cmd, err};
use super::encode::{
    encode_allowed_repeat_freq_empty, encode_autoadd_config, encode_battery,
    encode_channel_info, encode_contact_frame, encode_contacts_start, encode_curr_time,
    encode_custom_vars_empty, encode_default_flood_scope, encode_device_info, encode_disabled,
    encode_end_of_contacts, encode_msg_sent, encode_no_more_msgs, encode_ok,
    encode_self_info, encode_stats_core_zeros, encode_tuning_params,
};
use super::parse::{parse_contact_from_add_frame, MAX_FRAME_LEN};
use super::util::{read_i32_le, read_u32_le};
use super::types::{
    CompanionContact, CompanionCtx, CompanionIntent, CompanionResult, DeviceInfo, SelfInfo,
    DEVICE_BUILD, DEVICE_MODEL, DEVICE_VERSION, MAX_PATH_SIZE,
};
use super::util::name_from_fixed32;
use super::parse::CHANNEL_NAME_LEN;
use super::link;

fn find_contact_by_prefix<'a>(
    contacts: &'a [CompanionContact],
    prefix: &[u8; 6],
) -> Option<&'a CompanionContact> {
    contacts
        .iter()
        .find(|c| c.public_key.starts_with(prefix))
}

fn find_contact_by_key<'a>(
    contacts: &'a [CompanionContact],
    key: &[u8; 32],
) -> Option<&'a CompanionContact> {
    contacts.iter().find(|c| &c.public_key == key)
}

fn self_info_from_snapshot(snapshot: &super::types::CompanionSnapshot) -> SelfInfo<'_> {
    SelfInfo {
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
    }
}

fn channel_secret(authenticated: bool, secret: [u8; 16]) -> [u8; 16] {
    if authenticated || secret == crate::meshcore::PUBLIC_CHANNEL_KEY {
        secret
    } else {
        [0u8; 16]
    }
}

fn prefix6(key: &[u8; 32]) -> [u8; 6] {
    let mut p = [0u8; 6];
    p.copy_from_slice(&key[..6]);
    p
}

fn read_pubkey(frame: &[u8]) -> Option<[u8; 32]> {
    if frame.len() < 1 + 32 {
        return None;
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&frame[1..33]);
    Some(key)
}

/// Dispatches one inbound companion frame to zero or more replies plus host intents.
pub fn dispatch(frame: &[u8], ctx: &mut CompanionCtx<'_>) -> CompanionResult {
    if frame.is_empty() {
        return CompanionResult::single_error(err::ILLEGAL_ARG);
    }
    if frame.len() > MAX_FRAME_LEN {
        return CompanionResult::single_error(err::ILLEGAL_ARG);
    }

    let snapshot = ctx.snapshot;
    let payload = &frame[1..];

    match frame[0] {
        cmd::APP_START => CompanionResult::single(encode_self_info(&self_info_from_snapshot(
            snapshot,
        ))),

        cmd::DEVICE_QUERY => {
            if payload.is_empty() {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            let max_channels = u8::try_from(snapshot.channels.len()).unwrap_or(u8::MAX);
            CompanionResult::single(encode_device_info(&DeviceInfo {
                max_contacts: snapshot.max_contacts,
                max_channels,
                ble_pin: if ctx.authenticated { ctx.ble_pin } else { 0 },
                firmware_build: DEVICE_BUILD,
                model: DEVICE_MODEL,
                version: DEVICE_VERSION,
            }))
        }

        cmd::GET_BATTERY => CompanionResult::single(encode_battery(
            snapshot.battery_mv,
            snapshot.storage_used_kb,
            snapshot.storage_total_kb,
        )),

        cmd::GET_DEVICE_TIME => {
            CompanionResult::single(encode_curr_time(snapshot.unix_time))
        }

        cmd::SET_DEVICE_TIME => {
            let secs = match read_u32_le(payload) {
                Some(s) if payload.len() >= 4 => s,
                _ => return CompanionResult::single_error(err::ILLEGAL_ARG),
            };
            if secs >= snapshot.unix_time {
                CompanionResult::single_ok_intent(encode_ok(), CompanionIntent::SetDeviceTime(secs))
            } else {
                CompanionResult::single_error(err::ILLEGAL_ARG)
            }
        }

        cmd::GET_CONTACTS => {
            let since = if payload.len() >= 4 {
                read_u32_le(payload).unwrap_or(0)
            } else {
                0
            };
            let count = u32::try_from(snapshot.contacts.len()).unwrap_or(u32::MAX);
            let mut replies = Vec::new();
            replies.push(encode_contacts_start(count));
            let mut max_lastmod = 0u32;
            for c in &snapshot.contacts {
                if c.lastmod >= since {
                    replies.push(encode_contact_frame(super::constants::rsp::CONTACT, c));
                    max_lastmod = max_lastmod.max(c.lastmod);
                }
            }
            replies.push(encode_end_of_contacts(max_lastmod));
            CompanionResult {
                replies,
                intents: Vec::new(),
            }
        }

        cmd::ADD_UPDATE_CONTACT => {
            let contact = match parse_contact_from_add_frame(payload) {
                Some(c) => c,
                None => return CompanionResult::single_error(err::ILLEGAL_ARG),
            };
            CompanionResult::single_ok_intent(
                encode_ok(),
                CompanionIntent::AddUpdateContact(contact),
            )
        }

        cmd::REMOVE_CONTACT => {
            let key = match read_pubkey(frame) {
                Some(k) => k,
                None => return CompanionResult::single_error(err::ILLEGAL_ARG),
            };
            CompanionResult::single_ok_intent(encode_ok(), CompanionIntent::RemoveContact(key))
        }

        cmd::GET_CONTACT_BY_KEY => {
            let key = match read_pubkey(frame) {
                Some(k) => k,
                None => return CompanionResult::single_error(err::ILLEGAL_ARG),
            };
            match find_contact_by_key(&snapshot.contacts, &key) {
                Some(c) => CompanionResult::single(encode_contact_frame(
                    super::constants::rsp::CONTACT,
                    c,
                )),
                None => CompanionResult::single_error(err::NOT_FOUND),
            }
        }

        cmd::GET_CHANNEL => {
            if payload.is_empty() {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            let index = payload[0];
            match snapshot.channels.get(usize::from(index)) {
                Some(slot) => {
                    let secret = channel_secret(ctx.authenticated, slot.secret);
                    CompanionResult::single(encode_channel_info(
                        index,
                        &slot.name,
                        &secret,
                    ))
                }
                None => CompanionResult::single_error(err::NOT_FOUND),
            }
        }

        cmd::SET_CHANNEL => {
            if payload.len() < 1 + CHANNEL_NAME_LEN + 16 {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            let index = payload[0];
            let name = name_from_fixed32(&payload[1..1 + CHANNEL_NAME_LEN]);
            let mut secret = [0u8; 16];
            secret.copy_from_slice(&payload[1 + CHANNEL_NAME_LEN..1 + CHANNEL_NAME_LEN + 16]);
            if index != 0 && snapshot.channels.get(usize::from(index)).is_none() {
                return CompanionResult::single_error(err::NOT_FOUND);
            }
            CompanionResult::single_ok_intent(
                encode_ok(),
                CompanionIntent::SetChannel {
                    index,
                    name,
                    secret,
                },
            )
        }

        cmd::SEND_TXT_MSG => {
            if frame.len() < 14 {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            let txt_type = payload[0];
            let attempt = payload[1];
            let timestamp = match read_u32_le(&payload[2..]) {
                Some(t) => t,
                None => return CompanionResult::single_error(err::ILLEGAL_ARG),
            };
            let mut prefix = [0u8; 6];
            prefix.copy_from_slice(&payload[6..12]);
            let raw_text = link::c_text(&payload[12..]);
            let Some(contact) = find_contact_by_prefix(&snapshot.contacts, &prefix) else {
                return CompanionResult::single_error(err::NOT_FOUND);
            };
            if !matches!(
                txt_type,
                link::TXT_TYPE_PLAIN | link::TXT_TYPE_CLI_DATA | link::TXT_TYPE_CLI_COMMAND
            ) {
                return CompanionResult::single_error(err::UNSUPPORTED_CMD);
            }
            let text = String::from_utf8_lossy(raw_text).into_owned();
            if text.len() > link::MAX_TEXT_LEN {
                return CompanionResult::single_error(err::TABLE_FULL);
            }
            let route_len = contact.out_path_len;
            let (plain, ack_len) =
                link::dm_plaintext(timestamp, txt_type, attempt, text.as_bytes());
            // CLI types use the node clock at TX time and expect no ACK (MeshCore parity).
            let expected_ack = if txt_type == link::TXT_TYPE_PLAIN {
                link::expected_ack(&plain[..ack_len], &snapshot.public_key)
            } else {
                0
            };
            let path_bytes = link::path_byte_len(route_len).unwrap_or(0);
            let airtime = link::snapshot_radio(
                snapshot.radio_frequency_khz,
                snapshot.radio_bandwidth_khz,
                snapshot.radio_spreading_factor,
                snapshot.radio_coding_rate,
            )
            .estimate_airtime_ms(link::datagram_wire_len(plain.len(), path_bytes));
            let flood = link::path_byte_len(route_len).is_none();
            CompanionResult {
                replies: alloc::vec![encode_msg_sent(
                    flood,
                    expected_ack,
                    link::est_timeout_ms(airtime, if flood { link::OUT_PATH_UNKNOWN } else { route_len }),
                )],
                intents: alloc::vec![CompanionIntent::SendTxtMsg {
                    txt_type,
                    attempt,
                    timestamp,
                    pubkey_prefix: prefix,
                    text,
                }],
            }
        }

        cmd::SEND_CHANNEL_TXT_MSG => {
            if frame.len() < 7 {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            let _txt_type = payload[0];
            let channel_idx = payload[1];
            let timestamp = match read_u32_le(&payload[2..]) {
                Some(t) => t,
                None => return CompanionResult::single_error(err::ILLEGAL_ARG),
            };
            if snapshot.channels.get(usize::from(channel_idx)).is_none() {
                return CompanionResult::single_error(err::NOT_FOUND);
            }
            let text = String::from_utf8_lossy(&payload[6..]).into_owned();
            CompanionResult::single_ok_intent(
                encode_ok(),
                CompanionIntent::SendChannelTxt {
                    channel_idx,
                    timestamp,
                    text,
                },
            )
        }

        cmd::SEND_SELF_ADVERT => {
            let flood = payload.first().copied().unwrap_or(0) == 1;
            CompanionResult::single_ok_intent(
                encode_ok(),
                CompanionIntent::SendSelfAdvert { flood },
            )
        }

        cmd::SET_ADVERT_NAME => {
            if payload.is_empty() {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            let name = String::from_utf8_lossy(payload).into_owned();
            CompanionResult::single_ok_intent(encode_ok(), CompanionIntent::SetAdvertName(name))
        }

        cmd::SET_ADVERT_LATLON => {
            if payload.len() < 8 {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            let lat = match read_i32_le(payload) {
                Some(v) => v,
                None => return CompanionResult::single_error(err::ILLEGAL_ARG),
            };
            let lon = match read_i32_le(&payload[4..]) {
                Some(v) => v,
                None => return CompanionResult::single_error(err::ILLEGAL_ARG),
            };
            if lat > 90_000_000 || lat < -90_000_000 || lon > 180_000_000 || lon < -180_000_000 {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            CompanionResult::single_ok_intent(
                encode_ok(),
                CompanionIntent::SetAdvertLatLon {
                    lat_e6: lat,
                    lon_e6: lon,
                },
            )
        }

        cmd::SYNC_NEXT_MESSAGE => {
            if let Some(msg) = ctx.offline.pop() {
                CompanionResult::single(msg)
            } else {
                CompanionResult::single(encode_no_more_msgs())
            }
        }

        cmd::RESET_PATH => {
            let key = match read_pubkey(frame) {
                Some(k) => k,
                None => return CompanionResult::single_error(err::ILLEGAL_ARG),
            };
            CompanionResult::single_ok_intent(encode_ok(), CompanionIntent::ResetPath(key))
        }

        cmd::SHARE_CONTACT => {
            let key = match read_pubkey(frame) {
                Some(k) => k,
                None => return CompanionResult::single_error(err::ILLEGAL_ARG),
            };
            if find_contact_by_key(&snapshot.contacts, &key).is_none() {
                return CompanionResult::single_error(err::NOT_FOUND);
            }
            CompanionResult::single_ok_intent(encode_ok(), CompanionIntent::ShareContact(key))
        }

        cmd::EXPORT_CONTACT => {
            if frame.len() < 33 {
                return CompanionResult::single_error(err::NOT_FOUND);
            }
            let key = {
                let mut k = [0u8; 32];
                k.copy_from_slice(&frame[1..33]);
                k
            };
            match find_contact_by_key(&snapshot.contacts, &key) {
                Some(c) => CompanionResult::single(encode_contact_frame(
                    super::constants::rsp::EXPORT_CONTACT,
                    c,
                )),
                None => CompanionResult::single_error(err::NOT_FOUND),
            }
        }

        cmd::IMPORT_CONTACT => {
            if payload.len() < 2 + 32 + 64 {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            CompanionResult::single_ok_intent(
                encode_ok(),
                CompanionIntent::ImportContact(payload.to_vec()),
            )
        }

        cmd::SET_RADIO_PARAMS => {
            if payload.len() < 10 {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            let freq = read_u32_le(payload).unwrap_or(0);
            let bw = read_u32_le(&payload[4..]).unwrap_or(0);
            let sf = payload[8];
            let cr = payload[9];
            CompanionResult::single_ok_intent(
                encode_ok(),
                CompanionIntent::SetRadioParams {
                    freq_khz: freq,
                    bw_khz: bw,
                    sf,
                    cr,
                },
            )
        }

        cmd::SET_RADIO_TX_POWER => {
            if payload.is_empty() {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            CompanionResult::single_ok_intent(
                encode_ok(),
                CompanionIntent::SetRadioTxPower(payload[0]),
            )
        }

        cmd::GET_TUNING_PARAMS => {
            let rx = u32::from(snapshot.rx_delay) * 1000;
            let af = u32::from(snapshot.af) * 1000;
            CompanionResult::single(encode_tuning_params(rx, af))
        }

        cmd::SET_TUNING_PARAMS => {
            if payload.len() < 8 {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            let rx = read_u32_le(payload).unwrap_or(0);
            let af = read_u32_le(&payload[4..]).unwrap_or(0);
            CompanionResult::single_ok_intent(
                encode_ok(),
                CompanionIntent::SetTuningParams {
                    rx_delay: (rx / 1000).min(u8::MAX as u32) as u8,
                    af: (af / 1000).min(u8::MAX as u32) as u8,
                    tx_delay_factor: snapshot.tx_delay_factor,
                },
            )
        }

        cmd::SET_OTHER_PARAMS => {
            let flag = payload.first().copied().unwrap_or(0);
            CompanionResult::single_ok_intent(encode_ok(), CompanionIntent::SetOtherParams(flag))
        }

        cmd::SET_DEVICE_PIN => {
            let pin = match read_u32_le(payload) {
                Some(p) if payload.len() >= 4 => p,
                _ => return CompanionResult::single_error(err::ILLEGAL_ARG),
            };
            if pin != 0 && !(100_000..=999_999).contains(&pin) {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            CompanionResult::single_ok_intent(encode_ok(), CompanionIntent::SetDevicePin(pin))
        }

        cmd::SET_PATH_HASH_MODE => {
            if payload.len() < 2 || payload[0] != 0 {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            let mode = payload[1];
            if mode > 2 {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            CompanionResult::single_ok_intent(encode_ok(), CompanionIntent::SetPathHashMode(mode))
        }

        cmd::REBOOT => {
            CompanionResult::single_ok_intent(encode_ok(), CompanionIntent::Reboot)
        }

        // Repeater bridge: the reply (`RESP_CODE_SENT` with tag + timeout, or an error) is
        // sent by firmware after the LoRa TX, so the phone sees the real route and tag.
        cmd::SEND_LOGIN => {
            let Some(pubkey) = read_pubkey(frame) else {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            };
            if find_contact_by_key(&snapshot.contacts, &pubkey).is_none() {
                return CompanionResult::single_error(err::NOT_FOUND);
            }
            let password = String::from_utf8_lossy(link::c_text(&frame[33..])).into_owned();
            CompanionResult::deferred(CompanionIntent::SendLogin { pubkey, password })
        }

        cmd::LOGOUT => {
            let Some(key) = read_pubkey(frame) else {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            };
            CompanionResult::single_ok_intent(encode_ok(), CompanionIntent::Logout(key))
        }

        cmd::HAS_CONNECTION => match read_pubkey(frame) {
            Some(key) => CompanionResult::deferred(CompanionIntent::HasConnection(key)),
            None => CompanionResult::single_error(err::ILLEGAL_ARG),
        },

        cmd::SEND_STATUS_REQ => {
            let Some(key) = read_pubkey(frame) else {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            };
            if find_contact_by_key(&snapshot.contacts, &key).is_none() {
                return CompanionResult::single_error(err::NOT_FOUND);
            }
            CompanionResult::deferred(CompanionIntent::SendStatusReq(key))
        }

        // `cmd | reserved[3] | pubkey[32]`, or just `cmd | reserved[3]` for self telemetry.
        cmd::SEND_TELEMETRY_REQ => {
            if frame.len() == 4 {
                return CompanionResult::single(super::encode::encode_push_prefixed_response(
                    super::constants::push::TELEMETRY_RESPONSE,
                    &prefix6(&snapshot.public_key),
                    &link::lpp_self_voltage(snapshot.battery_mv),
                ));
            }
            if frame.len() < 4 + 32 {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            let mut key = [0u8; 32];
            key.copy_from_slice(&frame[4..36]);
            if find_contact_by_key(&snapshot.contacts, &key).is_none() {
                return CompanionResult::single_error(err::NOT_FOUND);
            }
            CompanionResult::deferred(CompanionIntent::SendTelemetryReq(key))
        }

        cmd::SEND_ANON_REQ => {
            if frame.len() < 34 {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            let mut pubkey = [0u8; 32];
            pubkey.copy_from_slice(&frame[1..33]);
            CompanionResult::deferred(CompanionIntent::SendAnonReq {
                pubkey,
                payload: frame[33..].to_vec(),
            })
        }

        cmd::SEND_BINARY_REQ => {
            if frame.len() < 34 {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            let mut pubkey = [0u8; 32];
            pubkey.copy_from_slice(&frame[1..33]);
            if find_contact_by_key(&snapshot.contacts, &pubkey).is_none() {
                return CompanionResult::single_error(err::NOT_FOUND);
            }
            CompanionResult::deferred(CompanionIntent::SendBinaryReq {
                pubkey,
                req_type: frame[33],
                payload: frame[34..].to_vec(),
            })
        }

        cmd::SEND_CONTROL_DATA => {
            if payload.is_empty() || payload[0] & 0x80 == 0 {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            CompanionResult::single_ok_intent(
                encode_ok(),
                CompanionIntent::SendControlData(payload.to_vec()),
            )
        }

        // `cmd | tag[4] | auth[4] | flags | path…` — path must be whole hops of the flag size.
        cmd::SEND_TRACE_PATH => {
            if frame.len() <= 10 {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            let path_len = frame.len() - 10;
            let path_sz = frame[9] & 0x03;
            if (path_len >> path_sz) > MAX_PATH_SIZE
                || path_len % (1usize << path_sz) != 0
                || path_len + 9 > crate::meshcore::MAX_PACKET_LEN - 2
            {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            CompanionResult::deferred(CompanionIntent::SendTracePath(frame.to_vec()))
        }

        cmd::SEND_PATH_DISCOVERY_REQ => {
            if frame.len() < 2 + 32 || payload.first() != Some(&0) {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            let mut key = [0u8; 32];
            key.copy_from_slice(&frame[2..34]);
            if find_contact_by_key(&snapshot.contacts, &key).is_none() {
                return CompanionResult::single_error(err::NOT_FOUND);
            }
            CompanionResult::deferred(CompanionIntent::SendPathDiscovery(key))
        }

        cmd::EXPORT_PRIVATE_KEY | cmd::IMPORT_PRIVATE_KEY => {
            CompanionResult::single(encode_disabled())
        }

        cmd::FACTORY_RESET => {
            CompanionResult::single_ok_intent(encode_ok(), CompanionIntent::FactoryResetSettings)
        }

        cmd::SIGN_START => {
            CompanionResult::single_ok_intent(encode_ok(), CompanionIntent::SignStart)
        }

        cmd::SIGN_DATA => {
            CompanionResult::single_ok_intent(
                encode_ok(),
                CompanionIntent::SignData(payload.to_vec()),
            )
        }

        cmd::SIGN_FINISH => {
            CompanionResult::single_ok_intent(encode_ok(), CompanionIntent::SignFinish)
        }

        cmd::GET_CUSTOM_VARS => CompanionResult::single(encode_custom_vars_empty()),

        cmd::SET_CUSTOM_VAR => {
            if payload.len() < 3 {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            let raw = String::from_utf8_lossy(payload).into_owned();
            let (name, value) = match raw.split_once(':') {
                Some((n, v)) => (String::from(n), String::from(v)),
                None => return CompanionResult::single_error(err::ILLEGAL_ARG),
            };
            CompanionResult::single_ok_intent(
                encode_ok(),
                CompanionIntent::SetCustomVar { name, value },
            )
        }

        cmd::GET_ADVERT_PATH => CompanionResult::single_error(err::NOT_FOUND),

        cmd::GET_STATS => {
            if payload.is_empty() {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            CompanionResult::single(encode_stats_core_zeros())
        }

        cmd::SET_FLOOD_SCOPE_KEY => {
            if payload.is_empty() {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            let scoped = payload[0] == 0;
            let key = if scoped && payload.len() >= 1 + 16 {
                let mut k = [0u8; 16];
                k.copy_from_slice(&payload[1..17]);
                Some(k)
            } else {
                None
            };
            CompanionResult::single_ok_intent(
                encode_ok(),
                CompanionIntent::SetFloodScopeKey { scoped, key },
            )
        }

        cmd::SET_DEFAULT_FLOOD_SCOPE => {
            if payload.len() >= 31 + 16 {
                let name_end = payload
                    .iter()
                    .take(31)
                    .position(|&b| b == 0)
                    .unwrap_or(31.min(payload.len()));
                let name = String::from_utf8_lossy(&payload[..name_end]).into_owned();
                let mut key = [0u8; 16];
                key.copy_from_slice(&payload[31..47]);
                CompanionResult::single_ok_intent(
                    encode_ok(),
                    CompanionIntent::SetDefaultFloodScope { name, key },
                )
            } else {
                CompanionResult::single_ok_intent(encode_ok(), CompanionIntent::ClearDefaultFloodScope)
            }
        }

        cmd::GET_DEFAULT_FLOOD_SCOPE => CompanionResult::single(encode_default_flood_scope(
            &snapshot.flood_scope_name,
            &snapshot.flood_scope_key,
        )),

        cmd::SET_AUTOADD_CONFIG => {
            let config = payload.first().copied().unwrap_or(0);
            CompanionResult::single_ok_intent(encode_ok(), CompanionIntent::SetAutoAddConfig(config))
        }

        cmd::GET_AUTOADD_CONFIG => {
            CompanionResult::single(encode_autoadd_config(snapshot.autoadd_config, 0))
        }

        cmd::GET_ALLOWED_REPEAT_FREQ => CompanionResult::single(encode_allowed_repeat_freq_empty()),

        cmd::SEND_CHANNEL_DATA => {
            if payload.len() < 4 {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            let channel_idx = payload[0];
            let path_len = payload[1];
            let mut i = 2usize;
            let path = if path_len != 0xFF {
                let need = usize::from(path_len);
                if payload.len() < i + need + 2 {
                    return CompanionResult::single_error(err::ILLEGAL_ARG);
                }
                let p = payload[i..i + need].to_vec();
                i += need;
                p
            } else {
                Vec::new()
            };
            if payload.len() < i + 2 {
                return CompanionResult::single_error(err::ILLEGAL_ARG);
            }
            let data_type = u16::from(payload[i]) | (u16::from(payload[i + 1]) << 8);
            i += 2;
            CompanionResult::single_ok_intent(
                encode_ok(),
                CompanionIntent::SendChannelData {
                    channel_idx,
                    path_len,
                    path,
                    data_type,
                    payload: payload[i..].to_vec(),
                },
            )
        }

        cmd::SEND_RAW_DATA => {
            CompanionResult::single_ok_intent(
                encode_ok(),
                CompanionIntent::SendRawData(payload.to_vec()),
            )
        }

        cmd::SEND_RAW_PACKET => {
            CompanionResult::single_ok_intent(
                encode_ok(),
                CompanionIntent::SendRawPacket(payload.to_vec()),
            )
        }

        cmd::RUN_CLI => {
            let cmdline = String::from_utf8_lossy(payload).into_owned();
            if cmdline.is_empty() {
                CompanionResult::single(super::encode::encode_cli_reply("unsupported"))
            } else {
                CompanionResult::single_ok_intent(encode_ok(), CompanionIntent::RunCli(cmdline))
            }
        }

        _ => CompanionResult::single_error(err::UNSUPPORTED_CMD),
    }
}