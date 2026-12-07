//! Contact Exchange (BLE Transfer) screen state + pump, extracted from `main.rs`.
//!
//! Slint callbacks only set `TransferEvents` flags; the main loop's
//! `pump_transfer` does the BLE / persistence work. Kept `#[inline(never)]`
//! so the string literals stay out of the main task's Xtensa L32R literal pool.

use alloc::format;
use alloc::vec::Vec;
use core::cell::Cell;

use embassy_time::{Duration, Instant};
use esp_println::println;
use metis_mesh_core::identity::NodeIdentity;
use metis_mesh_core::records::StoredContact;
use metis_mesh_ui::{ContactItem, MetisMeshWindow};

use crate::history::SdAppendCursor;
use crate::sd::SdService;
use crate::storage::{ContactStore, InternalFlash};
use crate::contacts::{
    archive_contact_if_enabled, evict_stalest_disposable, stored_contact_to_item,
    sync_contacts_to_ui,
};
use crate::{show_toast, wireless};

/// Transfer screen intent flags (Slint callbacks only set these; the main
/// loop's `pump_transfer` does the BLE/persistence work).
#[derive(Default)]
pub struct TransferEvents {
    pub(crate) scan: Cell<bool>,
    pub(crate) send_to: Cell<Option<i32>>,
    pub(crate) decide: Cell<Option<bool>>,
    pub(crate) enable_bt: Cell<bool>,
    /// Mode switch from the app: Some(true) = Send, Some(false) = Receive.
    pub(crate) mode: Cell<Option<bool>>,
}

/// Bound wait for the peer's return card after a successful outbound send.
#[derive(Clone, Debug)]
pub(crate) struct ExpectReturn {
    pub(crate) deadline: Instant,
    pub(crate) peer_addr: [u8; 6],
    pub(crate) peer_random: bool,
    pub(crate) session_nonce: [u8; 8],
}

/// Firmware-side Contact Exchange screen state, owned by the main loop.
#[derive(Default)]
pub struct TransferState {
    /// Entry initialisation done for the current screen visit.
    pub(crate) ble_started: bool,
    /// Mode the current BLE work belongs to (true = receive/advertising).
    pub(crate) mode_recv: bool,
    /// Receive advertising actually requested (false while Bluetooth is off).
    pub(crate) recv_advertising: bool,
    pub(crate) open_since: Option<Instant>,
    pub(crate) timed_out: bool,
    pub(crate) peers: alloc::vec::Vec<wireless::XferPeer>,
    /// Contact awaiting the user's Save/Decline: (contact, arrival, sender
    /// BLE addr, sender addr is random, session nonce). The address + nonce
    /// bind the return card.
    pub(crate) pending: Option<(StoredContact, Instant, [u8; 6], bool, [u8; 8])>,
    /// Peer we last sent our card to: (addr, random, display name, session nonce).
    pub(crate) last_sent: Option<([u8; 6], bool, alloc::string::String, [u8; 8])>,
    /// Deadline + peer + nonce while we wait for the other device's card
    /// after a successful send (mutual exchange, auto-saved only when bound).
    pub(crate) expect_return: Option<ExpectReturn>,
    /// We are advertising (Xfer) purely to receive the return card.
    pub(crate) return_listening: bool,
    /// We queued our card back to a device whose card we just saved; the
    /// next send result belongs to that return leg.
    pub(crate) return_in_flight: bool,
    /// Presentation snapshot read by the `.mapp` host each tick (the engine
    /// owns these; nothing is pushed to Slint properties any more).
    pub(crate) status: alloc::string::String,
    pub(crate) countdown: i32,
    pub(crate) incoming_name: alloc::string::String,
    pub(crate) incoming_detail: alloc::string::String,
}

/// The "My Card" contact offered as a send source: our identity key, the
/// Settings node name and the Chat role. Never carries claim/RF state.
pub(crate) fn my_card_contact(ui: &MetisMeshWindow, identity: &NodeIdentity) -> StoredContact {
    StoredContact {
        public_key: identity.public_key_bytes(),
        name: alloc::string::String::from(ui.get_node_name().as_str()),
        role: 0,
        favorite: false,
        saved: true,
        claimed: false,
        deleted: false,
        rssi_dbm: 0,
        snr_x10: 0,
        hops: 0,
        last_seen_ts: 0,
        location_e6: None,
    }
}

/// Persist a contact the user accepted on the Receive screen. Mirrors the
/// learned-contact path: heard-list merge (keeping local claim/favorite),
/// flash upsert (errors logged, never silent), optional SD archive, UI sync.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn save_received_contact(
    ui: &MetisMeshWindow,
    identity: &NodeIdentity,
    kv: &mut InternalFlash,
    contact_store: &mut ContactStore,
    sd: &mut Option<SdService>,
    sd_contact_archive: &mut SdAppendCursor,
    heard_contacts: &mut Vec<(StoredContact, ContactItem, Option<Instant>)>,
    mut stored: StoredContact,
    contacts_filter: i32,
    contacts_sort: i32,
    contacts_search: &str,
    contacts_page: &mut usize,
) {
    stored.saved = true;
    // Refuse own identity and zero-tail (prefix-only) cards from untrusted peers.
    if stored.public_key == identity.public_key_bytes()
        || !metis_mesh_core::contact_keys::pubkey_is_full(&stored.public_key)
    {
        show_toast(ui, "warn", "Contact Exchange", "Rejected invalid contact key");
        return;
    }
    // Exact key or prefix-only placeholder; never inherit claimed/favorite from a
    // different full key that only shares the 8-byte MeshCore node-id prefix.
    if let Some(entry) = heard_contacts.iter_mut().find(|(c, _, _)| {
        !c.deleted
            && metis_mesh_core::contact_keys::keys_match_secure(&c.public_key, &stored.public_key)
                .is_some()
    }) {
        stored.claimed = entry.0.claimed;
        stored.favorite = entry.0.favorite;
        entry.0 = stored.clone();
        entry.1 = stored_contact_to_item(&stored);
    } else if heard_contacts.len() < 128 || evict_stalest_disposable(heard_contacts) {
        let item = stored_contact_to_item(&stored);
        heard_contacts.push((stored.clone(), item, Some(Instant::now())));
    }
    match contact_store.upsert(kv, &stored) {
        Ok(()) => println!("Metis Mesh OS: contact upserted via Transfer: {}", stored.name),
        Err(e) => println!("Metis Mesh OS: Transfer contact persist failed ({e:?})"),
    }
    archive_contact_if_enabled(ui, sd, sd_contact_archive, &stored);
    sync_contacts_to_ui(
        ui,
        heard_contacts,
        contacts_filter,
        contacts_sort,
        contacts_search,
        contacts_page,
    );
}

/// Transfer screen lifecycle pump: screen/mode entry starts the right BLE
/// work, leaving stops it, screens time out after 60 s, and an unanswered
/// incoming contact is declined after 30 s so senders never hang.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn pump_transfer(
    ui: &MetisMeshWindow,
    identity: &NodeIdentity,
    ev: &TransferEvents,
    state: &mut TransferState,
    heard_contacts: &mut Vec<(StoredContact, ContactItem, Option<Instant>)>,
    contact_store: &mut ContactStore,
    kv: &mut InternalFlash,
    sd: &mut Option<SdService>,
    sd_contact_archive: &mut SdAppendCursor,
    contacts_filter: i32,
    contacts_sort: i32,
    contacts_search: &str,
    contacts_page: &mut usize,
) {
    // The Contact Exchange screen is the seeded `XFER.MAP` app in the Market
    // player; the exchange only lives while that app is on screen.
    if ui.get_market_active_app_id().as_str() != "contact_exchange" {
        if state.recv_advertising || state.return_listening {
            wireless::send_cmd(wireless::WirelessCmd::XferReceiveStop);
        }
        if state.pending.take().is_some() {
            wireless::send_cmd(wireless::WirelessCmd::XferDecision(false));
        }
        state.ble_started = false;
        state.recv_advertising = false;
        state.return_listening = false;
        state.expect_return = None;
        state.last_sent = None;
        state.open_since = None;
        state.timed_out = false;
        // The app restarts in Receive (fresh VM registers), so the engine does too.
        state.mode_recv = true;
        return;
    }
    // Mode flips from the app restart the new mode's BLE work below.
    if let Some(send) = ev.mode.take() {
        state.mode_recv = !send;
        state.ble_started = false;
    }
    let recv = state.mode_recv;
    let bt_on = ui.get_bt_on();
    // Screen (re)entry or Receive/Send switch: (re)start this mode's BLE work.
    if !state.ble_started || state.mode_recv != recv {
        if state.recv_advertising || state.return_listening {
            wireless::send_cmd(wireless::WirelessCmd::XferReceiveStop);
            state.recv_advertising = false;
            state.return_listening = false;
        }
        state.expect_return = None;
        state.mode_recv = recv;
        state.ble_started = true;
        state.timed_out = false;
        state.open_since = Some(Instant::now());
        if recv {
            if bt_on {
                wireless::send_cmd(wireless::WirelessCmd::XferReceiveStart);
                state.recv_advertising = true;
                state.status = alloc::string::String::from("Advertising — waiting for a contact card");
            } else {
                state.status = alloc::string::String::from("Bluetooth is off");
            }
        } else if bt_on {
            wireless::send_cmd(wireless::WirelessCmd::XferScanReceivers);
            state.status = alloc::string::String::from("Scanning for nearby devices…");
        } else {
            state.status = alloc::string::String::from("Bluetooth is off");
        }
    }
    // Bluetooth switched on while sitting on the Receive screen.
    if recv && bt_on && !state.recv_advertising && !state.timed_out {
        wireless::send_cmd(wireless::WirelessCmd::XferReceiveStart);
        state.recv_advertising = true;
        state.status = alloc::string::String::from("Advertising — waiting for a contact card");
    }
    if !bt_on {
        state.recv_advertising = false;
    }
    // 60 s screen timeout: stop advertising and require a flip/re-entry.
    if let Some(since) = state.open_since {
        let elapsed = since.elapsed().as_secs();
        state.countdown = if state.timed_out {
            0
        } else {
            (60i64 - elapsed as i64).max(0) as i32
        };
        if elapsed >= 60 && !state.timed_out {
            state.timed_out = true;
            if state.recv_advertising || state.return_listening {
                wireless::send_cmd(wireless::WirelessCmd::XferReceiveStop);
                state.recv_advertising = false;
                state.return_listening = false;
            }
            state.expect_return = None;
            state.status = alloc::string::String::from("Timed out — flip Receive/Send to restart");
        }
    }
    // Return-card wait expired: our card landed, theirs never arrived.
    if let Some(ExpectReturn { deadline, .. }) = state.expect_return {
        if Instant::now() >= deadline {
            state.expect_return = None;
            if state.return_listening {
                wireless::send_cmd(wireless::WirelessCmd::XferReceiveStop);
                state.return_listening = false;
            }
            state.status = alloc::string::String::from(
                "They saved your card, but theirs didn't arrive — try Exchange again",
            );
        }
    }
    if ev.enable_bt.take() {
        // Turning BT on is enough — the main-loop BT watcher sends SetBtEnabled
        // with the current node name (and restarts advertising on rename).
        ui.set_bt_on(true);
        state.status = alloc::string::String::from("Starting Bluetooth…");
    }
    if ev.scan.take() {
        if !bt_on {
            show_toast(ui, "warn", "Contact Exchange", "Turn Bluetooth on first");
        } else if !state.timed_out {
            wireless::send_cmd(wireless::WirelessCmd::XferScanReceivers);
            state.status = alloc::string::String::from("Scanning for nearby devices…");
        }
    }
    if let Some(idx) = ev.send_to.take() {
        if !bt_on {
            show_toast(ui, "warn", "Contact Exchange", "Turn Bluetooth on first");
        } else if let Some(peer) = state.peers.get(idx as usize) {
            // Exchange always sends this device's own card (My Card).
            let (addr, random) = (peer.addr, peer.random);
            let peer_name = if peer.name.trim().is_empty() {
                alloc::string::String::from("Metis T-Deck")
            } else {
                peer.name.clone()
            };
            let mut session_nonce = [0u8; 8];
            crate::hw_rng::fill_bytes(&mut session_nonce);
            let payload = metis_mesh_core::transfer::encode_contact_envelope(
                &my_card_contact(ui, identity),
                &session_nonce,
            );
            state.last_sent = Some((addr, random, peer_name.clone(), session_nonce));
            wireless::send_cmd(wireless::WirelessCmd::XferSendContact {
                addr,
                random,
                payload,
            });
            state.status = format!("Sending your card to {peer_name}…");
        }
    }
    if let Some(ok) = ev.decide.take() {
        if let Some((contact, _, from_addr, from_random, session_nonce)) = state.pending.take() {
            if ok {
                let name = if contact.name.trim().is_empty() {
                    alloc::string::String::from("contact")
                } else {
                    contact.name.clone()
                };
                save_received_contact(
                    ui,
                    identity,
                    kv,
                    contact_store,
                    sd,
                    sd_contact_archive,
                    heard_contacts,
                    contact,
                    contacts_filter,
                    contacts_sort,
                    contacts_search,
                    contacts_page,
                );
                wireless::send_cmd(wireless::WirelessCmd::XferDecision(true));
                // Complete the exchange: send our card back with the same
                // session nonce so the peer's auto-save stays bound.
                let payload = metis_mesh_core::transfer::encode_contact_envelope(
                    &my_card_contact(ui, identity),
                    &session_nonce,
                );
                state.return_in_flight = true;
                wireless::send_cmd(wireless::WirelessCmd::XferSendContact {
                    addr: from_addr,
                    random: from_random,
                    payload,
                });
                state.status = alloc::string::String::from("Saved — sending your card back…");
                show_toast(ui, "success", "Contact Exchange", &format!("Saved {name}"));
            } else {
                wireless::send_cmd(wireless::WirelessCmd::XferDecision(false));
                state.status = alloc::string::String::from("Contact declined");
                show_toast(ui, "info", "Contact Exchange", "Contact declined");
            }
        }
    }
    // Unanswered incoming contact: decline after 30 s so the sender's
    // screen resolves instead of hanging until its own timeout.
    if let Some((_, at, _, _, _)) = &state.pending {
        if at.elapsed() >= Duration::from_secs(30) {
            state.pending = None;
            wireless::send_cmd(wireless::WirelessCmd::XferDecision(false));
            state.status = alloc::string::String::from("Missed a contact (no answer in 30 s)");
        }
    }
}

/// BLE Contact Exchange events from `wireless_task` (drained by `wireless_events`).
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_wireless_xfer_event(
    ui: &MetisMeshWindow,
    identity: &NodeIdentity,
    kv: &mut InternalFlash,
    ev: crate::wireless::WirelessEvent,
    transfer_state: &mut TransferState,
    contact_store: &mut ContactStore,
    sd: &mut Option<SdService>,
    sd_contact_archive: &mut SdAppendCursor,
    heard_contacts: &mut Vec<(StoredContact, ContactItem, Option<Instant>)>,
    contacts_filter: i32,
    contacts_sort: i32,
    contacts_search: &str,
    contacts_page: &mut usize,
) {
    use metis_mesh_core::identity::bytes_to_hex_upper;

    match ev {
        crate::wireless::WirelessEvent::XferPeers(peers) => {
            transfer_state.peers = peers;
            if ui.get_market_active_app_id().as_str() == "contact_exchange" {
                transfer_state.status = alloc::string::String::from(
                    if transfer_state.peers.is_empty() {
                        "No devices found — open Receive on the other device"
                    } else {
                        "Nearby devices — tap Exchange to swap cards"
                    },
                );
            }
        }
        crate::wireless::WirelessEvent::XferIncoming(bytes, from_addr, from_random) => {
            let xfer_open = ui.get_market_active_app_id().as_str() == "contact_exchange";
            match metis_mesh_core::transfer::decode_contact_envelope(&bytes) {
                Some((mut contact, nonce))
                    if xfer_open
                        && transfer_state.expect_return.as_ref().is_some_and(|er| {
                            er.peer_addr == from_addr
                                && er.peer_random == from_random
                                && er.session_nonce == nonce
                        }) =>
                {
                    contact.name = contact.name.chars().take(32).collect();
                    let name = if contact.name.trim().is_empty() {
                        alloc::string::String::from("contact")
                    } else {
                        contact.name.clone()
                    };
                    save_received_contact(
                        ui,
                        identity,
                        kv,
                        contact_store,
                        sd,
                        sd_contact_archive,
                        heard_contacts,
                        contact,
                        contacts_filter,
                        contacts_sort,
                        contacts_search,
                        contacts_page,
                    );
                    wireless::send_cmd(wireless::WirelessCmd::XferDecision(true));
                    transfer_state.expect_return = None;
                    transfer_state.return_listening = false;
                    wireless::send_cmd(wireless::WirelessCmd::XferReceiveStop);
                    transfer_state.status =
                        format!("Exchange complete — {name} saved. You can DM them now.");
                    show_toast(
                        ui,
                        "success",
                        "Contact Exchange",
                        &format!("{name} is in your Contacts"),
                    );
                }
                Some((mut contact, nonce))
                    if xfer_open && transfer_state.pending.is_none() =>
                {
                    contact.name = contact.name.chars().take(32).collect();
                    let role = match contact.role {
                        1 => "Repeater",
                        2 => "Room server",
                        _ => "Companion",
                    };
                    let mut detail = format!(
                        "{role} · key {}…",
                        bytes_to_hex_upper(&contact.public_key[..4])
                    );
                    if contact.location_e6.is_some() {
                        detail.push_str(" · position included");
                    }
                    transfer_state.incoming_name = if contact.name.trim().is_empty() {
                        alloc::string::String::from("Unknown contact")
                    } else {
                        contact.name.clone()
                    };
                    transfer_state.incoming_detail = detail;
                    transfer_state.status = alloc::string::String::from("Incoming contact…");
                    if transfer_state.expect_return.is_some() {
                        transfer_state.expect_return = None;
                        transfer_state.return_listening = false;
                        wireless::send_cmd(wireless::WirelessCmd::XferReceiveStop);
                    }
                    transfer_state.pending =
                        Some((contact, Instant::now(), from_addr, from_random, nonce));
                }
                Some(_) => {
                    wireless::send_cmd(wireless::WirelessCmd::XferDecision(false));
                }
                None => {
                    wireless::send_cmd(wireless::WirelessCmd::XferDecision(false));
                    show_toast(
                        ui,
                        "error",
                        "Contact Exchange",
                        "Received unreadable contact data",
                    );
                }
            }
        }
        crate::wireless::WirelessEvent::XferSendResult(ok, msg) => {
            if transfer_state.return_in_flight {
                transfer_state.return_in_flight = false;
                let text = if ok {
                    "Exchange complete — your card was sent back"
                } else {
                    "Saved their card, but sending yours back failed"
                };
                transfer_state.status = alloc::string::String::from(text);
                show_toast(
                    ui,
                    if ok { "success" } else { "warn" },
                    "Contact Exchange",
                    text,
                );
            } else if ok {
                let (peer_addr, peer_random, peer_name, session_nonce) =
                    transfer_state.last_sent.take().unwrap_or((
                        [0u8; 6],
                        false,
                        alloc::string::String::from("device"),
                        [0u8; 8],
                    ));
                transfer_state.expect_return = Some(ExpectReturn {
                    deadline: Instant::now() + Duration::from_secs(25),
                    peer_addr,
                    peer_random,
                    session_nonce,
                });
                transfer_state.return_listening = true;
                wireless::send_cmd(wireless::WirelessCmd::XferReceiveStart);
                transfer_state.status =
                    format!("{peer_name} saved your card — waiting for theirs…");
                show_toast(ui, "success", "Contact Exchange", &msg);
            } else {
                transfer_state.last_sent = None;
                transfer_state.status = msg.clone();
                show_toast(ui, "warn", "Contact Exchange", &msg);
            }
        }
        crate::wireless::WirelessEvent::XferState(msg) => {
            transfer_state.status = msg;
        }
        _ => {}
    }
}
