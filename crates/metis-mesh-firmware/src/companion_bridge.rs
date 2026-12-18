//! Main-loop bridge for MeshCore companion [`CompanionIntent`]s and snapshot refresh.

use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::blocking_mutex::Mutex;
use embassy_time::Instant;
use esp_hal::rng::Rng;
use esp_hal::rtc_cntl::Rtc;
use esp_println::println;
use metis_mesh_core::companion::{
    self, encode_channel_msg_recv_v3, encode_push_msg_waiting, link, CompanionContact,
    CompanionIntent,
};
use metis_mesh_core::contact_keys::pubkey_prefix_hex;
use metis_mesh_core::identity::NodeIdentity;
use metis_mesh_core::meshcore::{ChannelSecret, NodeRole, RadioConfig};
use metis_mesh_core::records::StoredContact;
use metis_mesh_core::settings::Settings;
use metis_mesh_ui::settings_bridge::apply_settings;
use metis_mesh_ui::MetisMeshWindow;
use slint::SharedString;

use crate::admin::AdminState;
use crate::clock::{rtc_save_wall_clock, WallClock};
use crate::contacts::{self, stored_contact_to_item};
use crate::loop_mesh_rx::HeardContacts;
use crate::companion_link::{self, ReqKind, TxJob};
use crate::storage::{save_wall_clock_unix, ContactStore, InternalFlash};
use crate::ui_wiring::refresh_conversations_from_public;
use crate::{randomize_bt_pin_settings, show_toast, wireless, ExtraChannel};

/// Companion-only advert position and tuning knobs (refreshed into each snapshot).
pub(crate) struct CompanionTuningFields {
    pub lat_e6: i32,
    pub lon_e6: i32,
    pub af: u8,
    pub rx_delay: u8,
    pub tx_delay_factor: u8,
    pub flood_scope_name: String,
    pub flood_scope_key: [u8; 16],
    pub autoadd_config: u8,
}

static COMP_LAT_E6: Mutex<CriticalSectionRawMutex, Cell<i32>> = Mutex::new(Cell::new(0));
static COMP_LON_E6: Mutex<CriticalSectionRawMutex, Cell<i32>> = Mutex::new(Cell::new(0));
static COMP_AF: Mutex<CriticalSectionRawMutex, Cell<u8>> = Mutex::new(Cell::new(0));
static COMP_RX_DELAY: Mutex<CriticalSectionRawMutex, Cell<u8>> = Mutex::new(Cell::new(0));
static COMP_TX_DELAY: Mutex<CriticalSectionRawMutex, Cell<u8>> = Mutex::new(Cell::new(0));
static COMP_AUTOADD: Mutex<CriticalSectionRawMutex, Cell<u8>> = Mutex::new(Cell::new(0));
static COMP_FLOOD_SCOPE_KEY: Mutex<CriticalSectionRawMutex, Cell<[u8; 16]>> =
    Mutex::new(Cell::new([0u8; 16]));
static COMP_FLOOD_SCOPE_NAME: Mutex<CriticalSectionRawMutex, RefCell<String>> =
    Mutex::new(RefCell::new(String::new()));

pub(crate) fn snapshot_tuning_fields() -> CompanionTuningFields {
    CompanionTuningFields {
        lat_e6: COMP_LAT_E6.lock(|c| c.get()),
        lon_e6: COMP_LON_E6.lock(|c| c.get()),
        af: COMP_AF.lock(|c| c.get()),
        rx_delay: COMP_RX_DELAY.lock(|c| c.get()),
        tx_delay_factor: COMP_TX_DELAY.lock(|c| c.get()),
        flood_scope_name: COMP_FLOOD_SCOPE_NAME.lock(|c| c.borrow().clone()),
        flood_scope_key: COMP_FLOOD_SCOPE_KEY.lock(|c| c.get()),
        autoadd_config: COMP_AUTOADD.lock(|c| c.get()),
    }
}

pub(crate) fn contact_from_stored(c: &StoredContact) -> CompanionContact {
    let adv_type = match c.role {
        1 => 2,
        2 => 3,
        _ => 1,
    };
    let (gps_lat, gps_lon) = c
        .location_e6
        .map(|(lat, lon)| (lat, lon))
        .unwrap_or((0, 0));
    let mut flags = 0u8;
    if c.favorite {
        flags |= 1;
    }
    let (out_path_len, out_path) = companion_link::route_of(&c.public_key);
    CompanionContact {
        public_key: c.public_key,
        adv_type,
        flags,
        out_path_len,
        out_path,
        name: c.name.clone(),
        last_advert_timestamp: c.last_seen_ts,
        gps_lat,
        gps_lon,
        lastmod: c.last_seen_ts,
    }
}

/// Adopts the phone-supplied out-path (`0xFF` clears it) for a contact it pushed to us.
fn adopt_contact_route(cc: &CompanionContact) {
    companion_link::set_route(&cc.public_key, cc.out_path_len, &cc.out_path);
}

fn companion_contact_to_stored(cc: &CompanionContact) -> StoredContact {
    let role = match cc.adv_type {
        2 => 1,
        3 => 2,
        _ => 0,
    };
    let location_e6 = if cc.gps_lat != 0 || cc.gps_lon != 0 {
        Some((cc.gps_lat, cc.gps_lon))
    } else {
        None
    };
    StoredContact {
        public_key: cc.public_key,
        name: cc.name.clone(),
        role,
        favorite: cc.flags & 1 != 0,
        saved: true,
        claimed: false,
        deleted: false,
        rssi_dbm: 0,
        snr_x10: 0,
        hops: 0,
        last_seen_ts: cc.lastmod.max(cc.last_advert_timestamp),
        location_e6,
    }
}

/// Live state the main loop passes when applying companion intents or refreshing snapshots.
pub(crate) struct CompanionBridgeCtx<'a> {
    pub ui: &'a MetisMeshWindow,
    pub identity: &'a NodeIdentity,
    pub rtc: &'a Rtc<'a>,
    pub wall_clock: &'a mut WallClock,
    pub kv: &'a mut InternalFlash,
    pub heard_contacts: &'a mut HeardContacts,
    pub heard_nodes: &'a mut Vec<([u8; 32], NodeRole)>,
    pub contact_store: &'a mut ContactStore,
    pub extra_channels: &'a RefCell<Vec<ExtraChannel>>,
    pub public_messages: &'a RefCell<Vec<metis_mesh_ui::MessageItem>>,
    pub public_unread: &'a Cell<i32>,
    pub next_channel_id: &'a Cell<i32>,
    pub channels_dirty: &'a Cell<bool>,
    pub public_secret: &'a ChannelSecret,
    pub pending_advert: &'a Rc<RefCell<Option<String>>>,
    pub pending_chat_tx: &'a Rc<RefCell<Option<String>>>,
    pub active_radio_cfg: &'a mut RadioConfig,
    pub admin: &'a mut AdminState,
    pub rng: &'a mut Rng,
    pub contacts_dirty: &'a mut bool,
    pub contacts_filter: i32,
    pub contacts_sort: i32,
    pub contacts_search: &'a str,
    pub contacts_page: &'a mut usize,
}

pub(crate) fn refresh_companion_snapshot(ctx: &CompanionBridgeCtx<'_>, battery_mv: u32) {
    let contacts: Vec<CompanionContact> = ctx
        .heard_contacts
        .iter()
        .filter(|(c, _, _)| !c.deleted)
        .map(|(c, _, _)| contact_from_stored(c))
        .collect();
    let channel_rows: Vec<(String, [u8; 16])> = ctx
        .extra_channels
        .borrow()
        .iter()
        .map(|c| (c.name.clone(), c.secret.0))
        .collect();
    let rows: Vec<(&str, [u8; 16])> = channel_rows
        .iter()
        .map(|(n, s)| (n.as_str(), *s))
        .collect();
    let unix_time = ctx.wall_clock.now_unix();
    let path_hash = ctx.ui.get_path_hash_bytes().clamp(1, 3) as u8;
    wireless::send_companion_snapshot(
        ctx.ui.get_node_name().as_str(),
        ctx.identity,
        ctx.active_radio_cfg,
        battery_mv,
        wireless::companion_channels(ctx.public_secret, &rows),
        contacts,
        unix_time,
        path_hash,
    );
}

pub(crate) fn enqueue_channel_rx_for_companion(
    channel_idx: u8,
    snr_x4: i8,
    timestamp: u32,
    sender: &str,
    text: &str,
) {
    let body = format!("{}: {}", sender, text);
    let frame = encode_channel_msg_recv_v3(
        snr_x4,
        channel_idx,
        0,
        0,
        timestamp,
        &body,
    );
    wireless::send_cmd(wireless::WirelessCmd::CompanionEnqueueMsg(frame));
    wireless::send_cmd(wireless::WirelessCmd::CompanionNotify(
        encode_push_msg_waiting(),
    ));
}

fn upsert_heard_contact(ctx: &mut CompanionBridgeCtx<'_>, stored: StoredContact) {
    let item = stored_contact_to_item(&stored);
    let pk = stored.public_key;
    if let Some(slot) = ctx
        .heard_contacts
        .iter_mut()
        .find(|(c, _, _)| c.public_key == pk)
    {
        slot.0 = stored.clone();
        slot.1 = item;
        slot.2 = Some(Instant::now());
    } else if ctx.heard_contacts.len() < 128 {
        ctx.heard_contacts
            .push((stored.clone(), item, Some(Instant::now())));
    }
    if !ctx.heard_nodes.iter().any(|(k, _)| *k == pk) && ctx.heard_nodes.len() < 128 {
        let role = match stored.role {
            1 => NodeRole::Repeater,
            2 => NodeRole::RoomServer,
            _ => NodeRole::Chat,
        };
        ctx.heard_nodes.push((pk, role));
    }
    let _ = ctx.contact_store.upsert(ctx.kv, &stored);
    *ctx.contacts_dirty = true;
}

/// MeshCore `sendRequest` body after the tag: `req_type | perm_mask | 0 0 0 | random[4]`.
fn req_body(rng: &mut Rng, req_type: u8, perm_mask: u8) -> Vec<u8> {
    let mut body = alloc::vec![req_type, perm_mask, 0, 0, 0];
    body.extend_from_slice(&rng.random().to_le_bytes());
    body
}

fn companion_not_bridged(ui: &MetisMeshWindow, label: &str) {
    println!("Metis Mesh OS: Companion intent not fully bridged: {label}");
    show_toast(ui, "info", "Companion", label);
}

/// Applies MeshCore companion intents on the main loop / UI thread.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_intents(
    ctx: &mut CompanionBridgeCtx<'_>,
    intents: Vec<CompanionIntent>,
    sd: &mut Option<crate::sd::SdService<'_, '_>>,
    sd_contact_archive: &mut crate::history::SdAppendCursor,
) {
    let mut snapshot_refresh = false;
    for intent in intents {
        match intent {
            CompanionIntent::SetDeviceTime(unix) => {
                ctx.wall_clock.set(unix, 1);
                rtc_save_wall_clock(ctx.rtc, unix);
                let _ = save_wall_clock_unix(ctx.kv, unix);
                crate::loop_time_gps::apply_clock_to_ui(ctx.ui, unix);
            }
            CompanionIntent::SetAdvertName(name) => {
                ctx.ui.set_node_name(SharedString::from(name.as_str()));
                snapshot_refresh = true;
            }
            CompanionIntent::SetAdvertLatLon { lat_e6, lon_e6 } => {
                COMP_LAT_E6.lock(|c| c.set(lat_e6));
                COMP_LON_E6.lock(|c| c.set(lon_e6));
                snapshot_refresh = true;
            }
            CompanionIntent::SendSelfAdvert { flood } => {
                let mode = if flood { "flood" } else { "zero" };
                *ctx.pending_advert.borrow_mut() = Some(String::from(mode));
            }
            CompanionIntent::SendChannelTxt {
                channel_idx,
                text,
                ..
            } => {
                let conv_id = if channel_idx == 0 {
                    0
                } else {
                    let idx = usize::from(channel_idx.saturating_sub(1));
                    ctx.extra_channels
                        .borrow()
                        .get(idx)
                        .map(|c| c.id)
                        .unwrap_or(0)
                };
                ctx.ui.invoke_open_conversation(conv_id);
                *ctx.pending_chat_tx.borrow_mut() = Some(text);
            }
            CompanionIntent::SendTxtMsg {
                txt_type,
                attempt,
                timestamp,
                pubkey_prefix,
                text,
            } => {
                let peer = ctx
                    .heard_contacts
                    .iter()
                    .find(|(c, _, _)| !c.deleted && c.public_key[..6] == pubkey_prefix)
                    .map(|(c, _, _)| c.public_key);
                match peer {
                    Some(peer) => {
                        if !companion_link::enqueue(TxJob::Txt {
                            peer,
                            timestamp,
                            txt_type,
                            attempt,
                            text,
                        }) {
                            show_toast(ctx.ui, "warn", "Companion DM", "Send queue full — try again");
                        }
                    }
                    None => {
                        show_toast(ctx.ui, "warn", "Companion DM", "Contact not found on device");
                    }
                }
            }
            CompanionIntent::AddUpdateContact(cc) => {
                adopt_contact_route(&cc);
                upsert_heard_contact(ctx, companion_contact_to_stored(&cc));
                snapshot_refresh = true;
            }
            CompanionIntent::RemoveContact(pk) => {
                companion_link::forget_peer(&pk);
                let prefix = pubkey_prefix_hex(&pk);
                let _ = contacts::delete_contact(
                    ctx.ui,
                    prefix.as_str(),
                    ctx.heard_contacts,
                    ctx.heard_nodes,
                    ctx.contact_store,
                    ctx.kv,
                    sd,
                    sd_contact_archive,
                    ctx.admin,
                    ctx.identity,
                    ctx.rng,
                    ctx.contacts_filter,
                    ctx.contacts_sort,
                    ctx.contacts_search,
                    ctx.contacts_page,
                );
                snapshot_refresh = true;
            }
            CompanionIntent::ResetPath(pk) => {
                if companion_link::reset_route(&pk) {
                    snapshot_refresh = true;
                }
            }
            CompanionIntent::SetChannel {
                index,
                name,
                secret,
            } => {
                if index == 0 {
                    snapshot_refresh = true;
                } else {
                    let slot = usize::from(index.saturating_sub(1));
                    let mut chs = ctx.extra_channels.borrow_mut();
                    if let Some(ch) = chs.get_mut(slot) {
                        ch.name = name.clone();
                        ch.secret = ChannelSecret(secret);
                    } else {
                        let id = ctx.next_channel_id.get();
                        ctx.next_channel_id.set(id + 1);
                        chs.push(ExtraChannel {
                            id,
                            name: name.clone(),
                            secret: ChannelSecret(secret),
                            is_private: true,
                            region: String::new(),
                            messages: Vec::new(),
                            unread: 0,
                        });
                    }
                    drop(chs);
                    ctx.channels_dirty.set(true);
                    refresh_conversations_from_public(
                        ctx.ui,
                        ctx.public_messages,
                        ctx.extra_channels,
                        ctx.public_unread.get(),
                    );
                    snapshot_refresh = true;
                }
            }
            CompanionIntent::ImportContact(bytes) => {
                if let Some(cc) = companion::parse_contact_from_add_frame(&bytes) {
                    adopt_contact_route(&cc);
                    upsert_heard_contact(ctx, companion_contact_to_stored(&cc));
                    snapshot_refresh = true;
                } else {
                    show_toast(ctx.ui, "error", "Companion", "Could not import contact");
                }
            }
            CompanionIntent::ShareContact(pk) => {
                if ctx.heard_contacts.iter().any(|(c, _, _)| c.public_key == pk) {
                    *ctx.pending_advert.borrow_mut() = Some(String::from("flood"));
                } else {
                    companion_not_bridged(ctx.ui, "Share contact — unknown key");
                }
            }
            CompanionIntent::SetRadioParams {
                freq_khz,
                bw_khz,
                sf,
                cr,
            } => {
                ctx.ui.set_freq_mhz(SharedString::from(format!(
                    "{:.3}",
                    f64::from(freq_khz) / 1000.0
                )));
                ctx.ui
                    .set_bw_khz(SharedString::from(format!("{}", bw_khz)));
                ctx.ui.set_sf_val(SharedString::from(format!("{sf}")));
                ctx.ui.set_cr_val(SharedString::from(format!("{cr}")));
                *ctx.active_radio_cfg = RadioConfig::from_settings(
                    ctx.ui.get_freq_mhz().as_str(),
                    ctx.ui.get_bw_khz().as_str(),
                    ctx.ui.get_sf_val().as_str(),
                    ctx.ui.get_cr_val().as_str(),
                    ctx.ui.get_tx_dbm_str().as_str(),
                );
                snapshot_refresh = true;
            }
            CompanionIntent::SetRadioTxPower(pwr) => {
                ctx.ui
                    .set_tx_dbm_str(SharedString::from(format!("{pwr}")));
                *ctx.active_radio_cfg = RadioConfig::from_settings(
                    ctx.ui.get_freq_mhz().as_str(),
                    ctx.ui.get_bw_khz().as_str(),
                    ctx.ui.get_sf_val().as_str(),
                    ctx.ui.get_cr_val().as_str(),
                    ctx.ui.get_tx_dbm_str().as_str(),
                );
                snapshot_refresh = true;
            }
            CompanionIntent::SetTuningParams {
                rx_delay,
                af,
                tx_delay_factor,
            } => {
                COMP_RX_DELAY.lock(|c| c.set(rx_delay));
                COMP_AF.lock(|c| c.set(af));
                COMP_TX_DELAY.lock(|c| c.set(tx_delay_factor));
                snapshot_refresh = true;
            }
            CompanionIntent::SetOtherParams(v) => {
                COMP_AUTOADD.lock(|c| c.set(v));
                snapshot_refresh = true;
            }
            CompanionIntent::SetDevicePin(pin) => {
                if pin <= 999_999 {
                    ctx.ui.set_bt_pin(SharedString::from(format!("{pin:06}")));
                    wireless::send_cmd(wireless::WirelessCmd::SetBtPin { pin });
                }
            }
            CompanionIntent::SetPathHashMode(mode) => {
                ctx.ui.set_path_hash_bytes(i32::from(mode.saturating_add(1)));
            }
            CompanionIntent::Reboot => {
                crate::restart();
            }
            CompanionIntent::FactoryResetSettings => {
                let mut defaults = Settings::default();
                randomize_bt_pin_settings(&mut defaults);
                apply_settings(ctx.ui, &defaults);
                ctx.ui
                    .set_bt_pin(SharedString::from(defaults.bt_pin.as_str()));
                snapshot_refresh = true;
            }
            CompanionIntent::SetAutoAddConfig(v) => {
                COMP_AUTOADD.lock(|c| c.set(v));
                snapshot_refresh = true;
            }
            CompanionIntent::SetFloodScopeKey { scoped: _, key } => {
                if let Some(k) = key {
                    COMP_FLOOD_SCOPE_KEY.lock(|c| c.set(k));
                }
                snapshot_refresh = true;
            }
            CompanionIntent::SetDefaultFloodScope { name, key } => {
                COMP_FLOOD_SCOPE_NAME.lock(|c| *c.borrow_mut() = name);
                COMP_FLOOD_SCOPE_KEY.lock(|c| c.set(key));
                snapshot_refresh = true;
            }
            CompanionIntent::ClearDefaultFloodScope => {
                COMP_FLOOD_SCOPE_NAME.lock(|c| c.borrow_mut().clear());
                COMP_FLOOD_SCOPE_KEY.lock(|c| c.set([0u8; 16]));
                snapshot_refresh = true;
            }
            CompanionIntent::RunCli(cmd) => {
                println!("Metis Mesh OS: Companion CLI: {cmd}");
            }
            CompanionIntent::SendLogin { pubkey, password } => {
                let room = ctx
                    .heard_contacts
                    .iter()
                    .any(|(c, _, _)| c.public_key == pubkey && c.role == 2);
                companion_link::enqueue(TxJob::Login {
                    peer: pubkey,
                    password,
                    room,
                });
            }
            CompanionIntent::Logout(pk) => companion_link::logout(&pk),
            CompanionIntent::HasConnection(pk) => companion_link::reply_has_connection(&pk),
            CompanionIntent::SendStatusReq(pk) => {
                let body = req_body(ctx.rng, metis_mesh_core::meshcore::REQ_TYPE_GET_STATUS, 0);
                companion_link::enqueue(TxJob::Request {
                    peer: pk,
                    kind: ReqKind::Status,
                    body,
                });
            }
            CompanionIntent::SendTelemetryReq(pk) => {
                let body = req_body(ctx.rng, link::REQ_TYPE_GET_TELEMETRY_DATA, 0);
                companion_link::enqueue(TxJob::Request {
                    peer: pk,
                    kind: ReqKind::Telemetry,
                    body,
                });
            }
            CompanionIntent::SendPathDiscovery(pk) => {
                // Base telemetry only (inverse permission mask) + random blob, then Flood.
                let body = req_body(ctx.rng, link::REQ_TYPE_GET_TELEMETRY_DATA, !link::TELEM_PERM_BASE);
                companion_link::enqueue(TxJob::Request {
                    peer: pk,
                    kind: ReqKind::Discovery,
                    body,
                });
            }
            CompanionIntent::SendBinaryReq {
                pubkey,
                req_type,
                payload,
            } => {
                let mut body = Vec::with_capacity(1 + payload.len());
                body.push(req_type);
                body.extend_from_slice(&payload);
                companion_link::enqueue(TxJob::Request {
                    peer: pubkey,
                    kind: ReqKind::Binary,
                    body,
                });
            }
            CompanionIntent::SendAnonReq { pubkey, payload } => {
                let is_contact = ctx
                    .heard_contacts
                    .iter()
                    .any(|(c, _, _)| c.public_key == pubkey && !c.deleted);
                companion_link::enqueue(TxJob::Anon {
                    peer: pubkey,
                    data: payload,
                    is_contact,
                });
            }
            CompanionIntent::SendTracePath(frame) => {
                // `cmd | tag | auth | flags | path…` (validated by dispatch).
                if frame.len() > 10 {
                    let tag = u32::from_le_bytes([frame[1], frame[2], frame[3], frame[4]]);
                    let auth = u32::from_le_bytes([frame[5], frame[6], frame[7], frame[8]]);
                    companion_link::enqueue(TxJob::Trace {
                        tag,
                        auth,
                        flags: frame[9],
                        path: frame[10..].to_vec(),
                    });
                }
            }
            CompanionIntent::SendControlData(data) => {
                companion_link::enqueue(TxJob::Control(data));
            }
            other => {
                companion_not_bridged(
                    ctx.ui,
                    &format!("{other:?}"),
                );
            }
        }
    }
    if snapshot_refresh {
        let mv = u32::try_from(ctx.ui.get_battery_resting_mv().max(0)).unwrap_or(0);
        refresh_companion_snapshot(ctx, mv);
    }
}