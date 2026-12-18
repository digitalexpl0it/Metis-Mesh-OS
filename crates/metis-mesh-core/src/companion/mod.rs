//! MeshCore companion protocol frames (host side of the BLE NUS link).
//!
//! Encodes and decodes companion frames and exposes a pure [`dispatch`] layer that returns
//! multi-frame replies plus [`CompanionIntent`] values for firmware to apply.

mod constants;
mod dispatch;
mod encode;
pub mod link;
mod offline;
mod parse;
mod types;
mod util;

pub use constants::{cmd, err, push, rsp};
pub use dispatch::dispatch;
pub use encode::{
    encode_battery, encode_channel_info, encode_channel_msg_recv_v3, encode_contact_frame,
    encode_contact_msg_recv_v3, encode_contacts_start, encode_curr_time, encode_device_info,
    encode_disabled, encode_end_of_contacts, encode_error, encode_msg_sent, encode_no_more_msgs,
    encode_ok, encode_push_advert, encode_push_binary_response, encode_push_control_data,
    encode_push_login_fail, encode_push_login_success, encode_push_msg_waiting,
    encode_push_new_advert, encode_push_path_discovery, encode_push_path_updated,
    encode_push_prefixed_response, encode_push_send_confirmed, encode_push_trace_data,
    encode_self_info,
};
pub use offline::OfflineMsgQueue;
pub use parse::{
    parse_command, parse_contact_from_add_frame, Command, CompanionError, CHANNEL_NAME_LEN,
    MAX_FRAME_LEN,
};
use alloc::vec::Vec;

pub use types::{
    ChannelSlot, CompanionContact, CompanionCtx, CompanionIntent, CompanionResult,
    CompanionSnapshot, DeviceInfo, SelfInfo, DEVICE_BUILD, DEVICE_INFO_FW_VERSION, DEVICE_MODEL,
    DEVICE_VERSION, MAX_PATH_SIZE, OFFLINE_QUEUE_CAP,
};

/// Answers one inbound companion frame with exactly one outbound frame.
///
/// Thin wrapper over [`dispatch`] for firmware that still expects a single reply.
pub fn respond(
    frame: &[u8],
    snapshot: &CompanionSnapshot,
    ble_pin: u32,
    authenticated: bool,
) -> Vec<u8> {
    let mut offline = OfflineMsgQueue::new();
    let mut ctx = CompanionCtx {
        snapshot,
        ble_pin,
        authenticated,
        offline: &mut offline,
    };
    let result = dispatch(frame, &mut ctx);
    result
        .replies
        .into_iter()
        .next()
        .unwrap_or_else(|| encode_error(err::ILLEGAL_ARG))
}

#[cfg(test)]
mod tests {
    use alloc::string::String;

    use super::*;

  fn empty_snapshot_fields() -> (
        alloc::vec::Vec<CompanionContact>,
        u32,
        u8,
        u8,
        u8,
        u8,
        alloc::string::String,
        [u8; 16],
        u8,
    ) {
        (
            alloc::vec::Vec::new(),
            0,
            3,
            0,
            0,
            0,
            alloc::string::String::new(),
            [0u8; 16],
            0,
        )
    }

    fn snapshot() -> CompanionSnapshot {
        let (contacts, unix_time, path_hash_bytes, af, rx_delay, tx_delay_factor, flood_scope_name, flood_scope_key, autoadd_config) =
            empty_snapshot_fields();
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
            contacts,
            unix_time,
            path_hash_bytes,
            af,
            rx_delay,
            tx_delay_factor,
            flood_scope_name,
            flood_scope_key,
            autoadd_config,
        }
    }

    #[test]
    fn app_start_matches_doc_example() {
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
        let long = "ééééééééééééééééééééééééééééééééééééééééé";
        let mut out = alloc::vec::Vec::new();
        util::push_fixed_str(&mut out, long, 5);
        assert_eq!(out.len(), 5);
        assert!(core::str::from_utf8(&out[..4]).is_ok());
        assert_eq!(out[4], 0);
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

        let mut public = snapshot();
        public.channels[0].secret = crate::meshcore::PUBLIC_CHANNEL_KEY;
        let pub_reply = respond(&[cmd::GET_CHANNEL, 0], &public, 0, false);
        assert_eq!(
            &pub_reply[pub_reply.len() - 16..],
            &crate::meshcore::PUBLIC_CHANNEL_KEY
        );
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

    #[test]
    fn get_contacts_returns_start_contact_and_end() {
        let mut snap = snapshot();
        snap.contacts.push(CompanionContact {
            public_key: [0x11; 32],
            adv_type: 1,
            flags: 0,
            out_path_len: 0xFF,
            out_path: [0; MAX_PATH_SIZE],
            name: String::from("Peer"),
            last_advert_timestamp: 100,
            gps_lat: 0,
            gps_lon: 0,
            lastmod: 42,
        });
        let mut offline = OfflineMsgQueue::new();
        let mut ctx = CompanionCtx {
            snapshot: &snap,
            ble_pin: 0,
            authenticated: true,
            offline: &mut offline,
        };
        let result = dispatch(&[cmd::GET_CONTACTS], &mut ctx);
        assert_eq!(result.replies.len(), 3);
        assert_eq!(result.replies[0][0], rsp::CONTACTS_START);
        assert_eq!(result.replies[1][0], rsp::CONTACT);
        assert_eq!(&result.replies[1][1..33], &[0x11; 32]);
        assert_eq!(result.replies[2][0], rsp::END_OF_CONTACTS);
        assert_eq!(&result.replies[2][1..5], &42u32.to_le_bytes());
    }

    #[test]
    fn set_device_time_future_ok_past_rejected() {
        let mut snap = snapshot();
        snap.unix_time = 1_000;
        let mut offline = OfflineMsgQueue::new();
        let mut ctx = CompanionCtx {
            snapshot: &snap,
            ble_pin: 0,
            authenticated: true,
            offline: &mut offline,
        };
        let ok = dispatch(&[cmd::SET_DEVICE_TIME, 0xE8, 0x03, 0, 0], &mut ctx);
        assert_eq!(ok.replies[0], encode_ok());
        assert!(matches!(ok.intents[0], CompanionIntent::SetDeviceTime(1000)));

        let bad = dispatch(&[cmd::SET_DEVICE_TIME, 0xE7, 0x03, 0, 0], &mut ctx);
        assert_eq!(bad.replies[0], encode_error(err::ILLEGAL_ARG));
    }

    #[test]
    fn send_channel_txt_msg_emits_intent() {
        let snap = snapshot();
        let mut offline = OfflineMsgQueue::new();
        let mut ctx = CompanionCtx {
            snapshot: &snap,
            ble_pin: 0,
            authenticated: true,
            offline: &mut offline,
        };
        let mut frame = alloc::vec![cmd::SEND_CHANNEL_TXT_MSG, 0, 0, 0x2A, 0x01, 0, 0];
        frame.extend_from_slice(b"hi");
        let result = dispatch(&frame, &mut ctx);
        assert_eq!(result.replies[0], encode_ok());
        assert!(matches!(
            result.intents[0],
            CompanionIntent::SendChannelTxt { .. }
        ));
    }

    #[test]
    fn send_txt_msg_emits_intent_and_msg_sent() {
        let mut snap = snapshot();
        let mut pk = [0u8; 32];
        pk[..6].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        snap.contacts.push(CompanionContact {
            public_key: pk,
            adv_type: 1,
            flags: 0,
            out_path_len: 0xFF,
            out_path: [0; MAX_PATH_SIZE],
            name: String::from("Peer"),
            last_advert_timestamp: 1,
            gps_lat: 0,
            gps_lon: 0,
            lastmod: 1,
        });
        let mut offline = OfflineMsgQueue::new();
        let mut ctx = CompanionCtx {
            snapshot: &snap,
            ble_pin: 0,
            authenticated: true,
            offline: &mut offline,
        };
        // cmd | txt_type | attempt | timestamp_le | pubkey_prefix[6] | text
        let mut frame = alloc::vec![cmd::SEND_TXT_MSG, 0, 1];
        frame.extend_from_slice(&0x2Au32.to_le_bytes());
        frame.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        frame.extend_from_slice(b"dm-hi");
        let result = dispatch(&frame, &mut ctx);
        let (plain, ack_len) = link::dm_plaintext(0x2A, 0, 1, b"dm-hi");
        let ack = link::expected_ack(&plain[..ack_len], &[0x42; 32]);
        let reply = &result.replies[0];
        assert_eq!(reply[0], rsp::SENT);
        assert_eq!(reply[1], 1, "unknown route reports flood");
        assert_eq!(&reply[2..6], &ack.to_le_bytes());
        let timeout = u32::from_le_bytes([reply[6], reply[7], reply[8], reply[9]]);
        assert!(timeout > 500, "flood timeout scales with airtime");
        match &result.intents[0] {
            CompanionIntent::SendTxtMsg {
                txt_type,
                attempt,
                timestamp,
                pubkey_prefix,
                text,
            } => {
                assert_eq!(*txt_type, 0);
                assert_eq!(*attempt, 1);
                assert_eq!(*timestamp, 0x2A);
                assert_eq!(pubkey_prefix, &[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
                assert_eq!(text, "dm-hi");
            }
            other => panic!("unexpected intent: {other:?}"),
        }

        let missing = dispatch(
            &[
                cmd::SEND_TXT_MSG,
                0,
                0,
                1,
                0,
                0,
                0,
                0x11,
                0x22,
                0x33,
                0x44,
                0x55,
                0x66,
                b'x',
            ],
            &mut ctx,
        );
        assert_eq!(missing.replies[0], encode_error(err::NOT_FOUND));
        assert!(missing.intents.is_empty());
    }

    fn contact_with_route(key: [u8; 32], out_path_len: u8) -> CompanionContact {
        CompanionContact {
            public_key: key,
            adv_type: 2,
            flags: 0,
            out_path_len,
            out_path: [0; MAX_PATH_SIZE],
            name: String::from("Rpt"),
            last_advert_timestamp: 1,
            gps_lat: 0,
            gps_lon: 0,
            lastmod: 1,
        }
    }

    #[test]
    fn send_txt_msg_direct_route_and_cli_have_no_flood_flag_or_ack() {
        let mut snap = snapshot();
        snap.contacts.push(contact_with_route([0x33; 32], 0x01));
        let mut offline = OfflineMsgQueue::new();
        let mut ctx = CompanionCtx {
            snapshot: &snap,
            ble_pin: 0,
            authenticated: true,
            offline: &mut offline,
        };
        let mut frame = alloc::vec![cmd::SEND_TXT_MSG, link::TXT_TYPE_CLI_DATA, 0, 1, 0, 0, 0];
        frame.extend_from_slice(&[0x33; 6]);
        frame.extend_from_slice(b"ver");
        let r = dispatch(&frame, &mut ctx);
        assert_eq!(r.replies[0][1], 0, "known path is direct");
        assert_eq!(&r.replies[0][2..6], &[0, 0, 0, 0], "CLI expects no ack");

        frame[1] = link::TXT_TYPE_SIGNED_PLAIN;
        assert_eq!(dispatch(&frame, &mut ctx).replies[0], encode_error(err::UNSUPPORTED_CMD));
    }

    #[test]
    fn repeater_requests_defer_reply_and_check_contacts() {
        let mut snap = snapshot();
        snap.contacts.push(contact_with_route([0x55; 32], 0xFF));
        let mut offline = OfflineMsgQueue::new();
        let mut ctx = CompanionCtx {
            snapshot: &snap,
            ble_pin: 0,
            authenticated: true,
            offline: &mut offline,
        };
        let mut login = alloc::vec![cmd::SEND_LOGIN];
        login.extend_from_slice(&[0x55; 32]);
        login.extend_from_slice(b"pw\0junk");
        let r = dispatch(&login, &mut ctx);
        assert!(r.replies.is_empty());
        assert_eq!(
            r.intents[0],
            CompanionIntent::SendLogin {
                pubkey: [0x55; 32],
                password: String::from("pw")
            }
        );

        let mut status = alloc::vec![cmd::SEND_STATUS_REQ];
        status.extend_from_slice(&[0x66; 32]);
        assert_eq!(dispatch(&status, &mut ctx).replies[0], encode_error(err::NOT_FOUND));

        let mut telem = alloc::vec![cmd::SEND_TELEMETRY_REQ, 0, 0, 0];
        telem.extend_from_slice(&[0x55; 32]);
        let r = dispatch(&telem, &mut ctx);
        assert_eq!(r.intents[0], CompanionIntent::SendTelemetryReq([0x55; 32]));

        let mut has = alloc::vec![cmd::HAS_CONNECTION];
        has.extend_from_slice(&[0x55; 32]);
        let r = dispatch(&has, &mut ctx);
        assert!(r.replies.is_empty());
        assert_eq!(r.intents[0], CompanionIntent::HasConnection([0x55; 32]));
    }

    #[test]
    fn self_telemetry_reports_battery_voltage() {
        let reply = respond(&[cmd::SEND_TELEMETRY_REQ, 0, 0, 0], &snapshot(), 0, true);
        assert_eq!(reply[0], push::TELEMETRY_RESPONSE);
        assert_eq!(&reply[2..8], &[0x42; 6]);
        assert_eq!(&reply[8..], &[1, 116, 0x01, 0x9A]);
    }

    #[test]
    fn trace_path_validates_hop_size() {
        let snap = snapshot();
        let mut offline = OfflineMsgQueue::new();
        let mut ctx = CompanionCtx {
            snapshot: &snap,
            ble_pin: 0,
            authenticated: true,
            offline: &mut offline,
        };
        let mut ok = alloc::vec![cmd::SEND_TRACE_PATH, 1, 0, 0, 0, 2, 0, 0, 0, 1];
        ok.extend_from_slice(&[0xA1, 0xA2, 0xB1, 0xB2]);
        assert!(dispatch(&ok, &mut ctx).replies.is_empty());
        ok.push(0xC1);
        assert_eq!(dispatch(&ok, &mut ctx).replies[0], encode_error(err::ILLEGAL_ARG));
    }

    #[test]
    fn push_frames_have_meshcore_layouts() {
        assert_eq!(encode_push_send_confirmed(0x0403_0201, 900)[..5], [0x82, 1, 2, 3, 4]);
        assert_eq!(encode_push_advert(&[9; 32]).len(), 33);
        assert_eq!(encode_push_path_updated(&[9; 32])[0], push::PATH_UPDATED);
        let n = encode_push_new_advert(&contact_with_route([7; 32], 0xFF));
        assert_eq!(n[0], push::NEW_ADVERT);
        assert_eq!(n.len(), encode_contact_frame(rsp::CONTACT, &contact_with_route([7; 32], 0xFF)).len());
        let ok = encode_push_login_success(1, &[1, 2, 3, 4, 5, 6], Some((7, 3, 2)));
        assert_eq!(ok, alloc::vec![0x85, 1, 1, 2, 3, 4, 5, 6, 7, 0, 0, 0, 3, 2]);
        assert_eq!(encode_push_login_fail(&[1; 6]), alloc::vec![0x86, 0, 1, 1, 1, 1, 1, 1]);
        let v3 = encode_contact_msg_recv_v3(8, [1; 6], 0xFF, 2, 5, &[9, 9, 9, 9], "hi");
        assert_eq!(&v3[16..], &[9, 9, 9, 9, b'h', b'i']);
    }

    #[test]
    fn offline_queue_keeps_newest_when_full_of_dms() {
        let mut q = OfflineMsgQueue::new();
        for i in 0..(OFFLINE_QUEUE_CAP as u8 + 2) {
            q.push(alloc::vec![rsp::CONTACT_MSG_RECV_V3, i]);
        }
        assert_eq!(q.len(), OFFLINE_QUEUE_CAP);
        assert_eq!(q.pop().unwrap()[1], 2);
    }

    #[test]
    fn sync_next_message_pops_offline_queue() {
        let snap = snapshot();
        let mut offline = OfflineMsgQueue::new();
        offline.push(alloc::vec![rsp::CONTACT_MSG_RECV_V3, 1, 2, 3]);
        let mut ctx = CompanionCtx {
            snapshot: &snap,
            ble_pin: 0,
            authenticated: true,
            offline: &mut offline,
        };
        let result = dispatch(&[cmd::SYNC_NEXT_MESSAGE], &mut ctx);
        assert_eq!(result.replies[0][0], rsp::CONTACT_MSG_RECV_V3);
        let empty = dispatch(&[cmd::SYNC_NEXT_MESSAGE], &mut ctx);
        assert_eq!(empty.replies[0], encode_no_more_msgs());
    }

    #[test]
    fn export_private_key_is_disabled() {
        let reply = respond(&[cmd::EXPORT_PRIVATE_KEY], &snapshot(), 0, true);
        assert_eq!(reply, encode_disabled());
    }

    #[test]
    fn encode_contact_roundtrip_via_add_parser() {
        let contact = CompanionContact {
            public_key: [0xAA; 32],
            adv_type: 2,
            flags: 4,
            out_path_len: 2,
            out_path: {
                let mut p = [0u8; MAX_PATH_SIZE];
                p[0] = 9;
                p[1] = 8;
                p
            },
            name: String::from("Alpha"),
            last_advert_timestamp: 55,
            gps_lat: -10,
            gps_lon: 20,
            lastmod: 77,
        };
        let frame = encode_contact_frame(cmd::ADD_UPDATE_CONTACT, &contact);
        let parsed = parse_contact_from_add_frame(&frame[1..]).expect("parse contact");
        assert_eq!(parsed, contact);
    }
}