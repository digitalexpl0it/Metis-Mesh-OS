//! MeshCore phone companion peer link: contact Direct routes, expected ACKs, repeater
//! requests (login/status/telemetry/binary/anon/trace/discovery/control) and mesh → phone
//! pushes.
//!
//! Main-loop only. State lives in one static so mesh RX, the TX pump and the intent bridge
//! share it without threading more parameters through `main.rs`. Every `with` closure stays
//! tiny: ECDH, AES and radio TX run outside the critical section.

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::blocking_mutex::Mutex;
use embassy_time::Instant;
use esp_println::println;
use metis_mesh_core::companion::{
    encode_contact_msg_recv_v3, encode_error, encode_msg_sent, encode_ok, encode_push_advert,
    encode_push_binary_response, encode_push_control_data, encode_push_login_fail,
    encode_push_login_success, encode_push_new_advert, encode_push_path_discovery,
    encode_push_path_updated, encode_push_prefixed_response, encode_push_send_confirmed,
    encode_push_trace_data, err, link, push, MAX_PATH_SIZE,
};
use metis_mesh_core::identity::NodeIdentity;
use metis_mesh_core::mesh_crypto::encrypt_then_mac;
use metis_mesh_core::meshcore::{
    DedupCache, Packet, PayloadType, PeerDatagram, RouteType, RESP_SERVER_LOGIN_OK,
};
use metis_mesh_core::records::StoredContact;
use metis_mesh_ui::MetisMeshWindow;

use crate::clock::WallClock;
use crate::contacts::pubkey_is_full;
use crate::loop_mesh_rx::HeardContacts;
use crate::radio::{AirtimeTracker, RxMeta, Sx1262Radio, TxRoute};
use crate::{show_toast, wireless};

/// Set by the BLE task while an authenticated MeshCore app is attached; gates unsolicited
/// pushes so mesh traffic never floods the BLE command queue with undeliverable frames.
static PHONE_LIVE: AtomicBool = AtomicBool::new(false);

const MAX_ROUTES: usize = 128;
const MAX_SECRETS: usize = 16;
const ACK_SLOTS: usize = 8;
const MAX_JOBS: usize = 12;
const MAX_CONNECTIONS: usize = 8;
const MAX_DECRYPT_TRIES: usize = 6;
/// MeshCore login passwords are capped at 15 bytes on the wire.
const MAX_PASSWORD: usize = 15;

/// What a repeater `Req` is asking for (drives response matching).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReqKind {
    Status,
    Telemetry,
    Binary,
    Discovery,
}

/// One deferred companion radio job (drained by [`pump`] on the main loop).
#[derive(Clone, Debug)]
pub(crate) enum TxJob {
    /// Phone DM / CLI text. `MSG_SENT` was already answered by `dispatch`.
    Txt {
        peer: [u8; 32],
        timestamp: u32,
        txt_type: u8,
        attempt: u8,
        text: String,
    },
    Login {
        peer: [u8; 32],
        password: String,
        room: bool,
    },
    /// `body` is everything after the 4-byte tag (`req_type | data…`).
    Request {
        peer: [u8; 32],
        kind: ReqKind,
        body: Vec<u8>,
    },
    Anon {
        peer: [u8; 32],
        data: Vec<u8>,
        is_contact: bool,
    },
    Trace {
        tag: u32,
        auth: u32,
        flags: u8,
        path: Vec<u8>,
    },
    Control(Vec<u8>),
    /// ACK for a received DM: PATH return over Flood when it arrived Flood, else bare ACK.
    Ack {
        peer: [u8; 32],
        ack: Vec<u8>,
        flood_return: Option<(u8, Vec<u8>)>,
    },
    /// Reciprocal PATH return so the peer learns its Direct route back to us.
    PathReturn {
        peer: [u8; 32],
        in_len: u8,
        in_path: Vec<u8>,
        filler: [u8; 4],
    },
}

impl TxJob {
    /// Jobs whose command reply (`SENT` / error) is still owed to the phone.
    fn owes_reply(&self) -> bool {
        matches!(
            self,
            TxJob::Login { .. } | TxJob::Request { .. } | TxJob::Anon { .. } | TxJob::Trace { .. }
        )
    }
}

struct Route {
    pk: [u8; 32],
    len: u8,
    path: Vec<u8>,
}

#[derive(Clone, Copy)]
struct AckSlot {
    ack: u32,
    sent: Instant,
}

struct LinkState {
    routes: Vec<Route>,
    secrets: Vec<([u8; 32], [u8; 32])>,
    acks: [Option<AckSlot>; ACK_SLOTS],
    next_ack: usize,
    jobs: VecDeque<TxJob>,
    pending_login: Option<[u8; 32]>,
    pending_status: Option<[u8; 32]>,
    pending_telemetry: Option<(u32, [u8; 32])>,
    pending_req: Option<u32>,
    pending_discovery: Option<u32>,
    pending_trace: Option<u32>,
    anon_peer: Option<[u8; 32]>,
    connections: Vec<[u8; 32]>,
    last_ts: u32,
    nonce: u8,
}

impl LinkState {
    const fn new() -> Self {
        Self {
            routes: Vec::new(),
            secrets: Vec::new(),
            acks: [None; ACK_SLOTS],
            next_ack: 0,
            jobs: VecDeque::new(),
            pending_login: None,
            pending_status: None,
            pending_telemetry: None,
            pending_req: None,
            pending_discovery: None,
            pending_trace: None,
            anon_peer: None,
            connections: Vec::new(),
            last_ts: 0,
            nonce: 0,
        }
    }

    /// MeshCore `clearPendingReqs`: only the newest request awaits a response.
    fn clear_pending(&mut self) {
        self.pending_login = None;
        self.pending_status = None;
        self.pending_telemetry = None;
        self.pending_req = None;
        self.pending_discovery = None;
    }
}

static STATE: Mutex<CriticalSectionRawMutex, RefCell<LinkState>> =
    Mutex::new(RefCell::new(LinkState::new()));

fn with<R>(f: impl FnOnce(&mut LinkState) -> R) -> R {
    STATE.lock(|c| f(&mut c.borrow_mut()))
}

pub(crate) fn set_phone_live(live: bool) {
    PHONE_LIVE.store(live, Ordering::Relaxed);
}

fn phone_live() -> bool {
    PHONE_LIVE.load(Ordering::Relaxed)
}

/// Unsolicited push: dropped while no app is attached (MeshCore `_serial->isConnected()`).
fn push_frame(frame: Vec<u8>) {
    if phone_live() {
        wireless::send_cmd(wireless::WirelessCmd::CompanionNotify(frame));
    }
}

/// Deferred command reply (the app is waiting on it).
fn reply(frame: Vec<u8>) {
    wireless::send_cmd(wireless::WirelessCmd::CompanionNotify(frame));
}

fn prefix6(pk: &[u8; 32]) -> [u8; 6] {
    let mut p = [0u8; 6];
    p.copy_from_slice(&pk[..6]);
    p
}

fn snr_x4(meta: &RxMeta) -> i8 {
    (i32::from(meta.snr_x10) * 4 / 10).clamp(-128, 127) as i8
}

/// Encoded MeshCore `path_len` byte for a received packet.
fn rx_path_len(pkt: &Packet) -> u8 {
    link::encode_path_len(pkt.path.len(), pkt.path_hash_size).unwrap_or(0)
}

fn is_flood(pkt: &Packet) -> bool {
    matches!(pkt.route, RouteType::Flood | RouteType::TransportFlood)
}

// ---- Routes -------------------------------------------------------------------------------

/// Out-path for a contact export: `(out_path_len, out_path)`; `0xFF` when unknown.
pub(crate) fn route_of(pk: &[u8; 32]) -> (u8, [u8; MAX_PATH_SIZE]) {
    with(|s| {
        let mut out = [0u8; MAX_PATH_SIZE];
        match s.routes.iter().find(|r| r.pk == *pk) {
            Some(r) => {
                let n = r.path.len().min(MAX_PATH_SIZE);
                out[..n].copy_from_slice(&r.path[..n]);
                (r.len, out)
            }
            None => (link::OUT_PATH_UNKNOWN, out),
        }
    })
}

/// Stores a Direct out-path (`len` is the encoded `path_len` byte). `0xFF` or an invalid
/// encoding clears it. Returns `true` when the stored route changed.
pub(crate) fn set_route(pk: &[u8; 32], len: u8, path: &[u8]) -> bool {
    let Some(n) = link::path_byte_len(len) else {
        return reset_route(pk);
    };
    let Some(bytes) = path.get(..n) else {
        return reset_route(pk);
    };
    with(|s| {
        if let Some(r) = s.routes.iter_mut().find(|r| r.pk == *pk) {
            if r.len == len && r.path == bytes {
                return false;
            }
            r.len = len;
            r.path = bytes.to_vec();
            return true;
        }
        if s.routes.len() >= MAX_ROUTES {
            s.routes.remove(0);
        }
        s.routes.push(Route {
            pk: *pk,
            len,
            path: bytes.to_vec(),
        });
        true
    })
}

/// Forgets a learned route (Flood next time). Returns `true` if one existed.
pub(crate) fn reset_route(pk: &[u8; 32]) -> bool {
    with(|s| {
        let before = s.routes.len();
        s.routes.retain(|r| r.pk != *pk);
        before != s.routes.len()
    })
}

/// Drops all link state for a deleted contact.
pub(crate) fn forget_peer(pk: &[u8; 32]) {
    with(|s| {
        s.routes.retain(|r| r.pk != *pk);
        s.secrets.retain(|(k, _)| k != pk);
        s.connections.retain(|k| k != pk);
    });
}

pub(crate) fn has_connection(pk: &[u8; 32]) -> bool {
    with(|s| s.connections.contains(pk))
}

pub(crate) fn logout(pk: &[u8; 32]) {
    with(|s| {
        s.connections.retain(|k| k != pk);
        if s.pending_login == Some(*pk) {
            s.pending_login = None;
        }
    });
}

/// Queues a radio job. On overflow, jobs that owe the phone a reply are answered with
/// `TABLE_FULL` (MeshCore `MSG_SEND_FAILED`); returns `false`.
pub(crate) fn enqueue(job: TxJob) -> bool {
    let owes = job.owes_reply();
    let queued = with(|s| {
        if s.jobs.len() >= MAX_JOBS {
            false
        } else {
            s.jobs.push_back(job);
            true
        }
    });
    if !queued {
        println!("Metis Mesh OS: companion TX queue full");
        if owes {
            reply(encode_error(err::TABLE_FULL));
        }
    }
    queued
}

fn next_ts(wall: WallClock) -> u32 {
    let now = wall.now_unix();
    with(|s| {
        let ts = now.max(s.last_ts.wrapping_add(1));
        s.last_ts = ts;
        ts
    })
}

fn next_nonce() -> u8 {
    with(|s| {
        s.nonce = s.nonce.wrapping_add(0x9D);
        s.nonce
    })
}

fn secret_for(identity: &NodeIdentity, pk: &[u8; 32]) -> Option<[u8; 32]> {
    if let Some(sec) = with(|s| s.secrets.iter().find(|(k, _)| k == pk).map(|(_, v)| *v)) {
        return Some(sec);
    }
    let sec = identity.calc_shared_secret(pk).ok()?;
    with(|s| {
        if s.secrets.len() >= MAX_SECRETS {
            s.secrets.remove(0);
        }
        s.secrets.push((*pk, sec));
    });
    Some(sec)
}

/// Routes `pkt` Direct along the stored out-path when known. Returns the encoded route
/// length used for the send timeout (`0xFF` = Flood).
fn apply_route(pkt: &mut Packet, pk: &[u8; 32]) -> u8 {
    let route = with(|s| {
        s.routes
            .iter()
            .find(|r| r.pk == *pk)
            .map(|r| (r.len, r.path.clone()))
    });
    match route {
        Some((len, path)) => {
            pkt.route = RouteType::Direct;
            pkt.path = path;
            pkt.path_hash_size = link::path_hash_size(len);
            len
        }
        None => link::OUT_PATH_UNKNOWN,
    }
}

/// `dest_hash | sender_pubkey | mac | cipher` (MeshCore `createAnonDatagram`).
fn anon_payload(identity: &NodeIdentity, peer: &[u8; 32], secret: &[u8; 32], plain: &[u8]) -> Vec<u8> {
    let enc = encrypt_then_mac(secret, plain);
    let mut out = Vec::with_capacity(33 + enc.len());
    out.push(peer[0]);
    out.extend_from_slice(&identity.public_key_bytes());
    out.extend_from_slice(&enc);
    out
}

// ---- TX pump ------------------------------------------------------------------------------

/// Radio borrows for one [`pump`] call.
pub(crate) struct LinkTx<'a, 'r, 'd> {
    pub ui: &'a MetisMeshWindow,
    pub identity: &'a NodeIdentity,
    pub radio: &'a mut Option<Sx1262Radio<'r, 'd>>,
    pub airtime: &'a mut AirtimeTracker,
    pub dedup: &'a mut DedupCache<64>,
    pub tx_flood_total: &'a mut i32,
    pub wall_clock: WallClock,
}

impl LinkTx<'_, '_, '_> {
    fn send(&mut self, pkt: &Packet) -> Result<usize, &'static str> {
        let route = if is_flood(pkt) { TxRoute::Flood } else { TxRoute::Direct };
        crate::radio::tx_packet(
            self.radio,
            self.dedup,
            self.airtime,
            self.tx_flood_total,
            None,
            route,
            pkt,
        )
    }

    /// MeshCore send timeout for `pkt` given the route length it used.
    fn timeout(&self, wire_len: usize, route_len: u8) -> u32 {
        let airtime = self
            .radio
            .as_ref()
            .map(|r| r.config().estimate_airtime_ms(wire_len))
            .unwrap_or(0);
        link::est_timeout_ms(airtime, route_len)
    }
}

/// Sends at most one queued companion job. Deferred (not dropped) while the spectrum sweep
/// owns the radio.
#[inline(never)]
pub(crate) fn pump(tx: &mut LinkTx<'_, '_, '_>, spec_owns_radio: bool) {
    if spec_owns_radio {
        return;
    }
    let Some(job) = with(|s| s.jobs.pop_front()) else {
        return;
    };
    let owes = job.owes_reply();
    if tx.radio.is_none() {
        if owes {
            reply(encode_error(err::BAD_STATE));
        }
        if matches!(job, TxJob::Txt { .. }) {
            show_toast(tx.ui, "warn", "Radio Offline", "SX1262 did not initialize at boot.");
        }
        return;
    }
    let result = run_job(tx, job);
    if let Err(e) = result {
        println!("Metis Mesh OS: companion TX failed ({e})");
        if owes {
            reply(encode_error(err::BAD_STATE));
        }
    }
}

fn run_job(tx: &mut LinkTx<'_, '_, '_>, job: TxJob) -> Result<(), &'static str> {
    let own = tx.identity.short_prefix();
    match job {
        TxJob::Txt {
            peer,
            timestamp,
            txt_type,
            attempt,
            text,
        } => {
            let secret = secret_for(tx.identity, &peer).ok_or("Invalid contact key")?;
            let ts = if txt_type == link::TXT_TYPE_PLAIN {
                timestamp
            } else {
                next_ts(tx.wall_clock)
            };
            let (plain, ack_len) = link::dm_plaintext(ts, txt_type, attempt, text.as_bytes());
            let payload = PeerDatagram::seal(peer[0], own, &secret, &plain).encode();
            let mut pkt = Packet::new(RouteType::Flood, PayloadType::TxtMsg, payload);
            let route_len = apply_route(&mut pkt, &peer);
            match tx.send(&pkt) {
                Ok(n) => {
                    if txt_type == link::TXT_TYPE_PLAIN {
                        let ack = link::expected_ack(
                            &plain[..ack_len],
                            &tx.identity.public_key_bytes(),
                        );
                        with(|s| {
                            let i = s.next_ack;
                            s.acks[i] = Some(AckSlot {
                                ack,
                                sent: Instant::now(),
                            });
                            s.next_ack = (i + 1) % ACK_SLOTS;
                        });
                    }
                    println!(
                        "Metis Mesh OS: companion DM TX {n} B ({}) to {:02X?}…",
                        if route_len == link::OUT_PATH_UNKNOWN { "flood" } else { "direct" },
                        &peer[..4]
                    );
                    Ok(())
                }
                Err(e) => {
                    show_toast(tx.ui, "error", "Companion DM Failed", e);
                    Err(e)
                }
            }
        }
        TxJob::Login {
            peer,
            password,
            room,
        } => {
            let secret = secret_for(tx.identity, &peer).ok_or("Invalid contact key")?;
            let ts = next_ts(tx.wall_clock);
            let pw = password.as_bytes();
            let mut plain = Vec::with_capacity(8 + MAX_PASSWORD);
            plain.extend_from_slice(&ts.to_le_bytes());
            if room {
                plain.extend_from_slice(&0u32.to_le_bytes()); // sync_since
            }
            plain.extend_from_slice(&pw[..pw.len().min(MAX_PASSWORD)]);
            let payload = anon_payload(tx.identity, &peer, &secret, &plain);
            let mut pkt = Packet::new(RouteType::Flood, PayloadType::AnonReq, payload);
            let route_len = apply_route(&mut pkt, &peer);
            let wire = tx.send(&pkt)?;
            with(|s| {
                s.clear_pending();
                s.pending_login = Some(peer);
            });
            let tag = u32::from_le_bytes([peer[0], peer[1], peer[2], peer[3]]);
            reply(encode_msg_sent(
                route_len == link::OUT_PATH_UNKNOWN,
                tag,
                tx.timeout(wire, route_len),
            ));
            println!("Metis Mesh OS: companion login TX to {:02X?}…", &peer[..4]);
            Ok(())
        }
        TxJob::Request { peer, kind, body } => {
            let secret = secret_for(tx.identity, &peer).ok_or("Invalid contact key")?;
            let tag = next_ts(tx.wall_clock);
            let mut plain = Vec::with_capacity(4 + body.len());
            plain.extend_from_slice(&tag.to_le_bytes());
            plain.extend_from_slice(&body);
            let payload = PeerDatagram::seal(peer[0], own, &secret, &plain).encode();
            let mut pkt = Packet::new(RouteType::Flood, PayloadType::Req, payload);
            // Path discovery always floods so the reply carries both directions.
            let route_len = if kind == ReqKind::Discovery {
                link::OUT_PATH_UNKNOWN
            } else {
                apply_route(&mut pkt, &peer)
            };
            let wire = tx.send(&pkt)?;
            with(|s| {
                s.clear_pending();
                match kind {
                    ReqKind::Status => s.pending_status = Some(peer),
                    ReqKind::Telemetry => s.pending_telemetry = Some((tag, peer)),
                    ReqKind::Binary => s.pending_req = Some(tag),
                    ReqKind::Discovery => s.pending_discovery = Some(tag),
                }
            });
            reply(encode_msg_sent(
                route_len == link::OUT_PATH_UNKNOWN,
                tag,
                tx.timeout(wire, route_len),
            ));
            println!("Metis Mesh OS: companion {kind:?} req TX to {:02X?}…", &peer[..4]);
            Ok(())
        }
        TxJob::Anon {
            peer,
            data,
            is_contact,
        } => {
            let secret = secret_for(tx.identity, &peer).ok_or("Invalid node key")?;
            let tag = next_ts(tx.wall_clock);
            let mut plain = Vec::with_capacity(4 + data.len());
            plain.extend_from_slice(&tag.to_le_bytes());
            plain.extend_from_slice(&data);
            let payload = anon_payload(tx.identity, &peer, &secret, &plain);
            let mut pkt = Packet::new(RouteType::Flood, PayloadType::AnonReq, payload);
            let mut route_len = apply_route(&mut pkt, &peer);
            if route_len == link::OUT_PATH_UNKNOWN && !is_contact {
                // MeshCore v13+: unknown nodes default to zero-hop Direct.
                pkt.route = RouteType::Direct;
                route_len = 0;
            }
            let wire = tx.send(&pkt)?;
            with(|s| {
                s.clear_pending();
                s.pending_req = Some(tag);
                s.anon_peer = Some(peer);
            });
            reply(encode_msg_sent(
                route_len == link::OUT_PATH_UNKNOWN,
                tag,
                tx.timeout(wire, route_len),
            ));
            Ok(())
        }
        TxJob::Trace {
            tag,
            auth,
            flags,
            path,
        } => {
            let mut payload = Vec::with_capacity(9 + path.len());
            payload.extend_from_slice(&tag.to_le_bytes());
            payload.extend_from_slice(&auth.to_le_bytes());
            payload.push(flags);
            payload.extend_from_slice(&path);
            // TRACE carries its hop list in the payload; the header path collects SNRs.
            let pkt = Packet::new(RouteType::Direct, PayloadType::Trace, payload);
            let wire = tx.send(&pkt)?;
            with(|s| s.pending_trace = Some(tag));
            let hops = (path.len() >> (flags & 0x03)).min(0x3F) as u8;
            reply(encode_msg_sent(false, tag, tx.timeout(wire, hops)));
            Ok(())
        }
        TxJob::Control(data) => {
            let pkt = Packet::new(RouteType::Direct, PayloadType::Control, data);
            tx.send(&pkt).map(|_| ())
        }
        TxJob::Ack {
            peer,
            ack,
            flood_return,
        } => {
            let pkt = match flood_return {
                Some((in_len, in_path)) => {
                    let secret = secret_for(tx.identity, &peer).ok_or("Invalid contact key")?;
                    let plain = link::path_return_plain(
                        in_len,
                        &in_path,
                        Some(PayloadType::Ack as u8),
                        &ack,
                    );
                    let payload = PeerDatagram::seal(peer[0], own, &secret, &plain).encode();
                    Packet::new(RouteType::Flood, PayloadType::Path, payload)
                }
                None => {
                    let mut pkt = Packet::new(RouteType::Flood, PayloadType::Ack, ack);
                    apply_route(&mut pkt, &peer);
                    pkt
                }
            };
            tx.send(&pkt).map(|_| ())
        }
        TxJob::PathReturn {
            peer,
            in_len,
            in_path,
            filler,
        } => {
            let secret = secret_for(tx.identity, &peer).ok_or("Invalid contact key")?;
            let plain = link::path_return_plain(in_len, &in_path, None, &filler);
            let payload = PeerDatagram::seal(peer[0], own, &secret, &plain).encode();
            let mut pkt = Packet::new(RouteType::Flood, PayloadType::Path, payload);
            if apply_route(&mut pkt, &peer) == link::OUT_PATH_UNKNOWN {
                return Ok(()); // reciprocal path only makes sense Direct
            }
            tx.send(&pkt).map(|_| ())
        }
    }
}

// ---- RX -----------------------------------------------------------------------------------

/// Render-loop borrows for one [`on_rx`] call.
pub(crate) struct LinkRx<'a> {
    pub ui: &'a MetisMeshWindow,
    pub identity: &'a NodeIdentity,
    pub heard: &'a HeardContacts,
    pub contacts_dirty: &'a mut bool,
}

/// Handles companion-relevant mesh packets: ACKs, PATH returns, DMs, repeater responses,
/// TRACE completions and CONTROL pushes. Runs after Admin had first pick of peer replies.
#[inline(never)]
pub(crate) fn on_rx(cx: &mut LinkRx<'_>, pkt: &Packet, meta: &RxMeta, is_dup: bool) {
    match pkt.payload_type {
        // A completed TRACE comes back with the payload we sent (dedup says "dup").
        PayloadType::Trace => on_trace(pkt, meta),
        _ if is_dup => {}
        PayloadType::Ack => {
            if pkt.payload.len() >= 4 {
                process_ack(&pkt.payload[..4]);
            }
        }
        // MeshCore only surfaces zero-hop Direct control frames with the high bit set.
        PayloadType::Control => {
            let zero_hop = pkt.route == RouteType::Direct && pkt.path.is_empty();
            if phone_live() && zero_hop && pkt.payload.first().is_some_and(|b| b & 0x80 != 0) {
                push_frame(encode_push_control_data(
                    snr_x4(meta),
                    meta.rssi_dbm.clamp(-128, 127) as i8,
                    rx_path_len(pkt),
                    &pkt.payload,
                ));
            }
        }
        PayloadType::TxtMsg | PayloadType::Response | PayloadType::Path => {
            if let Some((peer, plain)) = open_from_peer(cx, pkt) {
                match pkt.payload_type {
                    PayloadType::TxtMsg => on_text(cx, pkt, meta, &peer, &plain),
                    PayloadType::Response => on_response(&peer, &plain),
                    _ => on_path(cx, pkt, &peer, &plain),
                }
            }
        }
        _ => {}
    }
}

/// Finds which known peer sealed this datagram to us and decrypts it.
fn open_from_peer(cx: &LinkRx<'_>, pkt: &Packet) -> Option<([u8; 32], Vec<u8>)> {
    let dg = PeerDatagram::decode(&pkt.payload)?;
    if dg.dest_hash != cx.identity.short_prefix() {
        return None;
    }
    let mut candidates: Vec<[u8; 32]> = Vec::new();
    let extra = with(|s| {
        let mut v: Vec<[u8; 32]> = Vec::new();
        v.extend(s.pending_login);
        v.extend(s.pending_status);
        v.extend(s.pending_telemetry.map(|(_, pk)| pk));
        v.extend(s.anon_peer);
        v.extend(s.connections.iter().copied());
        v
    });
    for pk in extra
        .into_iter()
        .chain(cx.heard.iter().filter(|(c, _, _)| !c.deleted).map(|(c, _, _)| c.public_key))
    {
        if pk[0] == dg.src_hash && pubkey_is_full(&pk) && !candidates.contains(&pk) {
            candidates.push(pk);
            if candidates.len() >= MAX_DECRYPT_TRIES {
                break;
            }
        }
    }
    candidates.into_iter().find_map(|pk| {
        let secret = secret_for(cx.identity, &pk)?;
        dg.open(&secret).ok().map(|plain| (pk, plain))
    })
}

fn contact_name(heard: &HeardContacts, pk: &[u8; 32]) -> Option<String> {
    heard
        .iter()
        .find(|(c, _, _)| c.public_key == *pk && !c.deleted)
        .map(|(c, _, _)| c.name.clone())
}

fn on_text(cx: &mut LinkRx<'_>, pkt: &Packet, meta: &RxMeta, peer: &[u8; 32], plain: &[u8]) {
    let Some(msg) = link::parse_dm_plain(plain) else { return };
    if !matches!(
        msg.txt_type,
        link::TXT_TYPE_PLAIN | link::TXT_TYPE_SIGNED_PLAIN | link::TXT_TYPE_CLI_DATA
    ) {
        return;
    }
    let text = String::from_utf8_lossy(msg.text);
    let path_len = if is_flood(pkt) { rx_path_len(pkt) } else { link::OUT_PATH_UNKNOWN };
    wireless::send_cmd(wireless::WirelessCmd::CompanionEnqueueMsg(
        encode_contact_msg_recv_v3(
            snr_x4(meta),
            prefix6(peer),
            path_len,
            msg.txt_type,
            msg.timestamp,
            msg.extra,
            &text,
        ),
    ));
    if msg.txt_type == link::TXT_TYPE_CLI_DATA {
        return; // repeater CLI replies expect no ACK
    }

    let mut ack = Vec::with_capacity(6);
    if msg.txt_type == link::TXT_TYPE_PLAIN {
        ack.extend_from_slice(&link::expected_ack(msg.ack_input, peer).to_le_bytes());
        // Extended attempt + random byte keep retried ACK packets hash-unique.
        ack.push(if msg.attempt > 3 { msg.attempt } else { 0 });
        ack.push(next_nonce());
    } else {
        ack.extend_from_slice(
            &link::expected_ack(msg.ack_input, &cx.identity.public_key_bytes()).to_le_bytes(),
        );
    }
    enqueue(TxJob::Ack {
        peer: *peer,
        ack,
        flood_return: is_flood(pkt).then(|| (rx_path_len(pkt), pkt.path.clone())),
    });

    let name = contact_name(cx.heard, peer).unwrap_or_else(|| String::from("Contact"));
    let preview: String = text.chars().take(80).collect();
    show_toast(cx.ui, "info", &alloc::format!("DM · {name}"), &preview);
    println!("Metis Mesh OS: companion DM RX from {:02X?}… ({} B)", &peer[..4], msg.text.len());
}

/// MeshCore `MyMesh::onContactResponse`.
fn on_response(peer: &[u8; 32], data: &[u8]) {
    if data.len() < 4 {
        return;
    }
    let tag = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let prefix = prefix6(peer);
    enum Matched {
        Login,
        Status,
        Telemetry,
        Req,
        None,
    }
    let matched = with(|s| {
        if s.pending_login == Some(*peer) {
            s.pending_login = None;
            Matched::Login
        } else if data.len() > 4 && s.pending_status == Some(*peer) {
            s.pending_status = None;
            Matched::Status
        } else if data.len() > 4 && s.pending_telemetry.is_some_and(|(t, _)| t == tag) {
            s.pending_telemetry = None;
            Matched::Telemetry
        } else if data.len() > 4 && s.pending_req == Some(tag) {
            s.pending_req = None;
            Matched::Req
        } else {
            Matched::None
        }
    });
    let frame = match matched {
        Matched::Login => {
            if data.get(4..6) == Some(b"OK".as_slice()) {
                encode_push_login_success(0, &prefix, None)
            } else if data.get(4) == Some(&RESP_SERVER_LOGIN_OK) {
                with(|s| {
                    if !s.connections.contains(peer) {
                        if s.connections.len() >= MAX_CONNECTIONS {
                            s.connections.remove(0);
                        }
                        s.connections.push(*peer);
                    }
                });
                let at = |i: usize| data.get(i).copied().unwrap_or(0);
                encode_push_login_success(at(6), &prefix, Some((tag, at(7), at(12))))
            } else {
                encode_push_login_fail(&prefix)
            }
        }
        Matched::Status => {
            encode_push_prefixed_response(push::STATUS_RESPONSE, &prefix, &data[4..])
        }
        Matched::Telemetry => {
            encode_push_prefixed_response(push::TELEMETRY_RESPONSE, &prefix, &data[4..])
        }
        Matched::Req => encode_push_binary_response(Some(tag), &data[4..]),
        // Stale / superseded reply (MeshCore keeps only the newest request outstanding).
        Matched::None => return,
    };
    push_frame(frame);
}

fn on_path(cx: &mut LinkRx<'_>, pkt: &Packet, peer: &[u8; 32], plain: &[u8]) {
    let Some(ret) = link::parse_path_return(plain) else { return };
    let resp = PayloadType::Response as u8;
    if ret.extra_type == resp && ret.extra.len() > 4 {
        let tag = u32::from_le_bytes([ret.extra[0], ret.extra[1], ret.extra[2], ret.extra[3]]);
        if with(|s| {
            let hit = s.pending_discovery == Some(tag);
            if hit {
                s.pending_discovery = None;
            }
            hit
        }) {
            // Discovery reports both directions and does not adopt the route.
            push_frame(encode_push_path_discovery(
                &prefix6(peer),
                ret.path_len,
                ret.path,
                rx_path_len(pkt),
                &pkt.path,
            ));
            return;
        }
    }
    if set_route(peer, ret.path_len, ret.path) {
        *cx.contacts_dirty = true;
        push_frame(encode_push_path_updated(peer));
        println!(
            "Metis Mesh OS: companion learned Direct path to {:02X?}… ({} B)",
            &peer[..4],
            ret.path.len()
        );
    }
    if ret.extra_type == PayloadType::Ack as u8 && ret.extra.len() >= 4 {
        process_ack(&ret.extra[..4]);
    } else if ret.extra_type == resp && !ret.extra.is_empty() {
        on_response(peer, ret.extra);
    }
    if is_flood(pkt) {
        enqueue(TxJob::PathReturn {
            peer: *peer,
            in_len: rx_path_len(pkt),
            in_path: pkt.path.clone(),
            filler: filler_bytes(),
        });
    }
}

/// Random-ish blob that keeps reciprocal PATH returns hash-unique (MeshCore uses RNG bytes).
fn filler_bytes() -> [u8; 4] {
    let n = u32::from(next_nonce());
    (Instant::now().as_micros() as u32 ^ (n << 24)).to_le_bytes()
}

/// MeshCore `processAck`: matches an outstanding DM and confirms it to the phone.
fn process_ack(bytes: &[u8]) {
    let ack = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let hit = with(|s| {
        s.acks.iter_mut().find_map(|slot| match slot {
            Some(a) if a.ack == ack => {
                let trip = a.sent.elapsed().as_millis() as u32;
                *slot = None;
                Some(trip)
            }
            _ => None,
        })
    });
    if let Some(trip) = hit {
        push_frame(encode_push_send_confirmed(ack, trip));
        println!("Metis Mesh OS: companion DM confirmed ({trip} ms)");
    }
}

fn on_trace(pkt: &Packet, meta: &RxMeta) {
    if pkt.route != RouteType::Direct || pkt.payload.len() < 9 {
        return;
    }
    let p = &pkt.payload;
    let tag = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
    if with(|s| s.pending_trace != Some(tag)) {
        return;
    }
    let flags = p[8];
    let hashes = &p[9..];
    // Complete once every listed hop appended its SNR (MeshCore `offset >= len`).
    if (pkt.path.len() << (flags & 0x03)) < hashes.len() {
        return;
    }
    with(|s| s.pending_trace = None);
    let auth = u32::from_le_bytes([p[4], p[5], p[6], p[7]]);
    push_frame(encode_push_trace_data(
        flags,
        tag,
        auth,
        hashes,
        &pkt.path,
        snr_x4(meta),
    ));
}

/// Mesh advert heard: `NEW_ADVERT` (full record) for a first-seen node, else `ADVERT`.
pub(crate) fn notify_advert(contact: &StoredContact, is_new: bool) {
    if !phone_live() {
        return;
    }
    let frame = if is_new {
        encode_push_new_advert(&crate::companion_bridge::contact_from_stored(contact))
    } else {
        encode_push_advert(&contact.public_key)
    };
    push_frame(frame);
}

/// `HAS_CONNECTION` reply from the live login table.
pub(crate) fn reply_has_connection(pk: &[u8; 32]) {
    reply(if has_connection(pk) {
        encode_ok()
    } else {
        encode_error(err::NOT_FOUND)
    });
}
