//! MeshCore repeater admin: claim table, login session, Req/CliData TX and response decode.
//!
//! Slint callbacks only record intent in [`AdminEvents`]; the render loop runs
//! [`AdminState::process`] so LoRa TX and flash writes never happen inside a callback.

use alloc::{format, string::String, vec::Vec};
use core::cell::{Cell, RefCell};
use embassy_time::{Duration, Instant};
use esp_println::println;
use slint::{ModelRc, SharedString, VecModel};

use metis_mesh_core::claim_store::{decode_claims_blob, encode_claims_blob, ClaimEntry};
use metis_mesh_core::identity::{bytes_to_hex_upper, NodeIdentity};
use metis_mesh_core::meshcore::{
    encode_anon_login_payload, AnonLoginPlain, CliTextMsg, DedupCache, LoginOkResponse,
    NodeReqPlain, NodeRespPlain, Packet, PayloadType, PeerDatagram, RepeaterStats, RouteType,
};
use metis_mesh_core::records::StoredContact;
use metis_mesh_ui::{AdminAclEntry, AdminClaimedNode, AdminNeighbor, ContactItem, MetisMeshWindow};

use crate::radio::Sx1262Radio;
use crate::show_toast;
use crate::storage::{self, InternalFlash};

pub type Heard = [(StoredContact, ContactItem, Option<Instant>)];

const TX_GAP: Duration = Duration::from_secs(3);
const REPLY_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_CLI_LEN: usize = 120;
const NEIGHBOUR_PAGE: u8 = 8;
const SCREEN_STATUS: i32 = 3;
const SCREEN_NEIGHBOURS: i32 = 4;
const SCREEN_ACL: i32 = 5;
const SCREEN_RADIO: i32 = 6;
const SCREEN_DEVICE: i32 = 8;
const SCREEN_PATH_HASH: i32 = 9;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pending {
    Login,
    /// AnonReq sent to validate a Claim password before persisting it.
    ClaimVerify,
    Status,
    Neighbours,
    Acl,
    CliRadio,
    CliOther,
}

/// In-flight Claim password check (AnonReq login); drained via [`AdminState::take_claim_outcome`].
struct ClaimVerify {
    pubkey: [u8; 32],
    password: String,
}

/// Result of a Claim password check for the render loop to persist or abort.
pub enum ClaimOutcome {
    Verified {
        pubkey: [u8; 32],
        password: String,
    },
    Failed(&'static str),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CliKind {
    Radio,
    Perm,
    Reboot,
}

/// Intent recorded by Slint callbacks, drained once per render-loop iteration.
#[derive(Default)]
pub struct AdminEvents {
    pub select: Cell<Option<i32>>,
    /// `Some(true)` = saved password, `Some(false)` = blank password.
    pub connect: Cell<Option<bool>>,
    pub forget: Cell<bool>,
    pub section: Cell<Option<i32>>,
    pub refresh: Cell<bool>,
    pub cli: RefCell<Option<(CliKind, String)>>,
    pub copy_pubkey: Cell<bool>,
    pub set_position: Cell<bool>,
    /// `Some(false)` = force Flood; `Some(true)` = re-enable learned Direct path.
    pub path_direct: Cell<Option<bool>>,
}

#[allow(dead_code)]
pub struct AdminSession {
    pub peer_pubkey: [u8; 32],
    pub shared_secret: [u8; 32],
    pub permissions: u8,
    pub last_ok_at: Option<Instant>,
    pub logged_in: bool,
    pub is_admin: bool,
    /// Direct out-path toward the peer (reversed from PATH returns). Empty = zero-hop Direct.
    pub out_path: Vec<u8>,
    pub out_path_hash_size: u8,
    pub has_out_path: bool,
}

pub struct AdminState {
    pub claims: Vec<ClaimEntry>,
    pub selected: Option<[u8; 32]>,
    pub session: Option<AdminSession>,
    pending: Option<(Pending, Instant)>,
    last_tx: Option<Instant>,
    last_ts: u32,
    /// Password being checked with the repeater before we write the claim table.
    claim_verify: Option<ClaimVerify>,
    claim_outcome: Option<ClaimOutcome>,
    /// Queued CLI gets after Device → Pull (drained one-at-a-time with TX_GAP).
    cli_queue: Vec<String>,
}

/// Everything a TX needs, borrowed for one `process` call.
pub struct Link<'a, 'r, 'd, const N: usize> {
    pub ui: &'a MetisMeshWindow,
    pub identity: &'a NodeIdentity,
    pub radio: &'a mut Option<Sx1262Radio<'r, 'd>>,
    pub dedup: &'a mut DedupCache<N>,
    pub tx_flood_total: &'a mut i32,
    pub wall_unix: Option<u32>,
    /// Our GNSS fix as microdegrees, when available (distance + set position).
    pub our_loc: Option<(i32, i32)>,
}

impl AdminState {
    #[inline(never)]
    pub fn load(kv: &mut InternalFlash, identity: &NodeIdentity) -> Self {
        let blob = storage::load_claims(kv);
        let claims = if blob.is_empty() {
            println!("admin: claim table empty (nothing stored in kv yet)");
            Vec::new()
        } else {
            match decode_claims_blob(&identity.seed_bytes(), &blob) {
                Ok(v) => {
                    // Claims live in the kv DualSlot (not the OTA app image). A normal
                    // `espflash flash` of ota_0 must not erase them; if this prints 0 after a
                    // flash while the blob was non-empty, identity decrypt failed instead.
                    for e in v.iter() {
                        println!(
                            "admin: restored claim key={:02x}{:02x}{:02x}{:02x}…",
                            e.pubkey[0], e.pubkey[1], e.pubkey[2], e.pubkey[3]
                        );
                    }
                    v
                }
                Err(e) => {
                    // Blob is still on flash; a new identity cannot decrypt it. Do not
                    // overwrite the slot here — reclaiming under a new identity would.
                    println!(
                        "admin: claim table present ({} B) but unreadable ({e:?}) — check identity was not regenerated",
                        blob.len()
                    );
                    Vec::new()
                }
            }
        };
        println!("admin: {} claimed node(s)", claims.len());
        Self {
            claims,
            selected: None,
            session: None,
            pending: None,
            last_tx: None,
            last_ts: 0,
            claim_verify: None,
            claim_outcome: None,
            cli_queue: Vec::new(),
        }
    }

    /// Drains a finished Claim verify (success → persist password; failure → toast + abort).
    pub fn take_claim_outcome(&mut self) -> Option<ClaimOutcome> {
        self.claim_outcome.take()
    }

    pub fn claim_verify_in_flight(&self) -> bool {
        self.claim_verify.is_some()
            && self
                .pending
                .as_ref()
                .is_some_and(|(k, _)| *k == Pending::ClaimVerify)
    }

    pub fn password(&self, pk: &[u8; 32]) -> Option<&str> {
        self.claims
            .iter()
            .find(|e| e.pubkey == *pk || e.pubkey[..8] == pk[..8])
            .map(|e| e.password.as_str())
    }

    /// Resolves a UI `node_id` to the full claim-table pubkey (exact or 8-byte prefix).
    pub fn pubkey_for_node_id(&self, node_id: i32) -> Option<[u8; 32]> {
        self.claims
            .iter()
            .find(|e| node_id_from_pubkey(&e.pubkey) == node_id)
            .map(|e| e.pubkey)
    }

    /// Inserts/replaces a password and persists; RAM is only updated if flash write succeeded.
    #[inline(never)]
    pub fn set_claim(
        &mut self,
        kv: &mut InternalFlash,
        identity: &NodeIdentity,
        pk: [u8; 32],
        password: &str,
        salt: u8,
    ) -> Result<(), &'static str> {
        let mut next = self.claims.clone();
        if let Some(e) = next
            .iter_mut()
            .find(|e| e.pubkey == pk || e.pubkey[..8] == pk[..8])
        {
            e.pubkey = pk; // upgrade prefix-only claim keys to full Ed25519
            e.password = String::from(password);
        } else {
            next.push(ClaimEntry {
                pubkey: pk,
                password: String::from(password),
            });
        }
        persist(kv, identity, &next, salt)?;
        self.claims = next;
        Ok(())
    }

    #[inline(never)]
    pub fn remove_claim(
        &mut self,
        kv: &mut InternalFlash,
        identity: &NodeIdentity,
        pk: &[u8; 32],
        salt: u8,
    ) -> Result<(), &'static str> {
        if !self
            .claims
            .iter()
            .any(|e| e.pubkey == *pk || e.pubkey[..8] == pk[..8])
        {
            return Ok(());
        }
        let mut next = self.claims.clone();
        next.retain(|e| e.pubkey != *pk && e.pubkey[..8] != pk[..8]);
        persist(kv, identity, &next, salt)?;
        self.claims = next;
        Ok(())
    }

    /// Returns the selected node (for "forget password") and tears down its session.
    #[inline(never)]
    pub fn take_selected(&mut self, ui: &MetisMeshWindow) -> Option<[u8; 32]> {
        let pk = self.selected.take();
        self.reset_session(ui);
        ui.set_admin_target_name(SharedString::new());
        ui.set_admin_target_pubkey_short(SharedString::new());
        ui.set_admin_has_saved_password(false);
        pk
    }

    #[inline(never)]
    pub fn drain<const N: usize>(&mut self, ev: &AdminEvents, k: &mut Link<N>, heard: &Heard) {
        self.tick(k.ui);
        self.tick_cli_queue(k);
        if let Some(id) = ev.select.take() {
            self.select(k.ui, id, heard);
        }
        if let Some(saved) = ev.connect.take() {
            self.connect(k, saved);
        }
        if let Some(s) = ev.section.take() {
            self.open_section(k, s, heard);
        }
        if ev.refresh.take() {
            self.refresh(k, false);
        }
        if ev.copy_pubkey.take() {
            self.copy_pubkey(k.ui);
        }
        if ev.set_position.take() {
            self.queue_set_position(k);
        }
        if let Some(want_direct) = ev.path_direct.take() {
            self.set_path_mode(k.ui, want_direct);
        }
        if let Some((kind, cmd)) = ev.cli.borrow_mut().take() {
            self.send_cli(k, kind, &cmd);
        }
    }

    #[inline(never)]
    fn select(&mut self, ui: &MetisMeshWindow, node_id: i32, heard: &Heard) {
        // Prefer the encrypted claim table (source of truth) so Admin still works when the
        // matching contact fell out of the 128-contact restore window.
        let Some(pk) = self.pubkey_for_node_id(node_id).or_else(|| {
            heard
                .iter()
                .find(|(c, item, _)| {
                    !c.deleted
                        && item.node_id == node_id
                        && (c.claimed
                            || self
                                .claims
                                .iter()
                                .any(|e| e.pubkey == c.public_key || e.pubkey[..8] == c.public_key[..8]))
                })
                .map(|(c, _, _)| c.public_key)
        }) else {
            show_toast(ui, "warn", "Admin", "Node is no longer claimed");
            return;
        };
        let name = heard
            .iter()
            .find(|(c, _, _)| c.public_key == pk || c.public_key[..8] == pk[..8])
            .map(|(c, _, _)| c.name.clone())
            .unwrap_or_else(|| format!("Node-{}", short_hex(&pk)));
        let changed = self.selected != Some(pk);
        self.selected = Some(pk);
        ui.set_admin_target_name(SharedString::from(name.as_str()));
        ui.set_admin_target_pubkey_short(SharedString::from(short_hex(&pk).as_str()));
        ui.set_admin_has_saved_password(self.password(&pk).is_some());
        if changed {
            self.reset_session(ui);
        }
    }

    pub fn reset_session(&mut self, ui: &MetisMeshWindow) {
        self.session = None;
        self.pending = None;
        ui.set_admin_session_status(SharedString::from("Idle"));
        ui.set_admin_session_connected(false);
        ui.set_admin_session_admin(false);
        ui.set_admin_refresh_busy(false);
        clear_sections(ui);
    }

    #[inline(never)]
    fn tick(&mut self, ui: &MetisMeshWindow) {
        let Some((kind, at)) = self.pending else { return };
        if at.elapsed() < REPLY_TIMEOUT {
            return;
        }
        self.pending = None;
        ui.set_admin_refresh_busy(false);
        match kind {
            Pending::Login => {
                self.session = None;
                ui.set_admin_session_status(SharedString::from("No reply from repeater"));
                show_toast(ui, "warn", "Admin", "No reply from repeater");
            }
            Pending::ClaimVerify => {
                self.claim_verify = None;
                self.session = None;
                self.claim_outcome = Some(ClaimOutcome::Failed(
                    "No reply — check radio range / clock sync, then try again",
                ));
            }
            Pending::Status | Pending::Neighbours | Pending::Acl | Pending::CliRadio | Pending::CliOther => {
                show_toast(ui, "warn", "Admin", "No reply from repeater — tap Refresh to retry");
            }
        }
    }

    /// TX AnonReq with the typed Claim password. On Login-OK + admin, [`take_claim_outcome`]
    /// yields [`ClaimOutcome::Verified`] so the caller can persist; otherwise Failed.
    #[inline(never)]
    pub fn start_claim_verify<const N: usize>(
        &mut self,
        k: &mut Link<N>,
        pk: [u8; 32],
        password: String,
    ) -> Result<(), &'static str> {
        if self.claim_verify_in_flight() {
            return Err("Already verifying a claim");
        }
        let Some(ts) = self.gate(k, false) else {
            return Err(if k.wall_unix.is_none() {
                "Clock not synced yet — wait for GPS time"
            } else {
                "Please wait a few seconds"
            });
        };
        let secret = shared_secret(k.identity, &pk).ok_or("Node key is not a valid Ed25519 key")?;
        let plain = AnonLoginPlain {
            timestamp: ts,
            password: password.clone(),
        };
        let payload = login_payload(k.identity, &pk, &secret, &plain);
        let pkt = Packet::new(RouteType::Flood, PayloadType::AnonReq, payload);
        tx_packet(k, &pkt)?;
        self.last_tx = Some(Instant::now());
        self.selected = Some(pk);
        self.session = Some(AdminSession {
            peer_pubkey: pk,
            shared_secret: secret,
            permissions: 0,
            last_ok_at: None,
            logged_in: false,
            is_admin: false,
            out_path: Vec::new(),
            out_path_hash_size: 1,
            has_out_path: false,
        });
        self.claim_verify = Some(ClaimVerify { pubkey: pk, password });
        self.pending = Some((Pending::ClaimVerify, Instant::now()));
        self.claim_outcome = None;
        k.ui.set_passphrase_hint(SharedString::from(
            "Checking password with repeater…",
        ));
        println!(
            "admin: claim verify TX key={:02x}{:02x}{:02x}{:02x}…",
            pk[0], pk[1], pk[2], pk[3]
        );
        Ok(())
    }

    /// Rate limit + clock check. Returns the monotonic request timestamp.
    #[inline(never)]
    fn gate<const N: usize>(&mut self, k: &Link<N>, quiet: bool) -> Option<u32> {
        if self.last_tx.is_some_and(|t| t.elapsed() < TX_GAP) {
            if !quiet {
                show_toast(k.ui, "info", "Admin", "Please wait a few seconds");
            }
            return None;
        }
        let Some(base) = k.wall_unix else {
            if !quiet {
                show_toast(k.ui, "warn", "Admin", "Clock not synced yet");
            }
            return None;
        };
        let ts = base.max(self.last_ts.saturating_add(1));
        self.last_ts = ts;
        Some(ts)
    }

    #[inline(never)]
    fn connect<const N: usize>(&mut self, k: &mut Link<N>, saved: bool) {
        let Some(pk) = self.selected else {
            show_toast(k.ui, "warn", "Admin", "Pick a claimed node first");
            return;
        };
        let Some(ts) = self.gate(k, false) else { return };
        let password = if saved {
            self.password(&pk).map(String::from).unwrap_or_default()
        } else {
            String::new()
        };
        let secret = match shared_secret(k.identity, &pk) {
            Some(s) => s,
            None => {
                k.ui.set_admin_session_status(SharedString::from("Invalid node key"));
                show_toast(k.ui, "error", "Admin", "Node key is not a valid Ed25519 key");
                return;
            }
        };
        let plain = AnonLoginPlain {
            timestamp: ts,
            password,
        };
        let payload = login_payload(k.identity, &pk, &secret, &plain);
        let pkt = Packet::new(RouteType::Flood, PayloadType::AnonReq, payload);
        match tx_packet(k, &pkt) {
            Ok(()) => {
                self.last_tx = Some(Instant::now());
                self.session = Some(AdminSession {
                    peer_pubkey: pk,
                    shared_secret: secret,
                    permissions: 0,
                    last_ok_at: None,
                    logged_in: false,
                    is_admin: false,
                    out_path: Vec::new(),
                    out_path_hash_size: 1,
                    has_out_path: false,
                });
                self.pending = Some((Pending::Login, Instant::now()));
                k.ui.set_admin_session_connected(false);
                k.ui.set_admin_session_admin(false);
                k.ui.set_admin_session_status(SharedString::from("Logging in..."));
            }
            Err(e) => {
                k.ui.set_admin_session_status(SharedString::from(e));
                show_toast(k.ui, "error", "Admin", e);
            }
        }
    }

    #[inline(never)]
    fn open_section<const N: usize>(&mut self, k: &mut Link<N>, screen: i32, heard: &Heard) {
        // On-demand only: clear the panel and leave Refresh idle. Auto-fetching here raced
        // the post-login TX gap, left the header stuck on "…", and timed out with no hint.
        k.ui.set_admin_refresh_busy(false);
        self.cli_queue.clear();
        match screen {
            SCREEN_STATUS => k.ui.set_admin_status_text(SharedString::new()),
            SCREEN_NEIGHBOURS => {
                k.ui.set_admin_neighbors(ModelRc::new(VecModel::from(Vec::<AdminNeighbor>::new())))
            }
            SCREEN_ACL => {
                k.ui.set_admin_acl_entries(ModelRc::new(VecModel::from(Vec::<AdminAclEntry>::new())))
            }
            SCREEN_RADIO => k.ui.set_admin_radio_text(SharedString::new()),
            SCREEN_DEVICE => {
                k.ui.set_admin_device_text(SharedString::from(
                    device_local_blurb(self.selected.as_ref(), heard, k.our_loc, k.ui.get_distance_miles())
                        .as_str(),
                ));
            }
            SCREEN_PATH_HASH => {
                let route = self.session.as_ref().map(|s| {
                    if s.has_out_path {
                        if s.out_path.is_empty() {
                            String::from("Direct (0 hop)")
                        } else {
                            format!(
                                "Direct {} B path ({}-byte hashes)",
                                s.out_path.len(),
                                s.out_path_hash_size.max(1)
                            )
                        }
                    } else {
                        String::from("Flood (no learned path)")
                    }
                }).unwrap_or_else(|| String::from("Not connected"));
                k.ui.set_admin_device_text(SharedString::from(
                    format!(
                        "Route: {route}\nTap Refresh for path.hash.mode, or set 1 / 2 / 3 byte advert hash size."
                    )
                    .as_str(),
                ));
            }
            _ => {}
        }
    }

    #[inline(never)]
    fn refresh<const N: usize>(&mut self, k: &mut Link<N>, quiet: bool) {
        if !self.session.as_ref().is_some_and(|s| s.logged_in) {
            if !quiet {
                show_toast(k.ui, "warn", "Admin", "Connect to the repeater first");
            }
            return;
        }
        let screen = k.ui.get_admin_screen();
        self.fetch(k, screen, quiet);
    }

    #[inline(never)]
    fn fetch<const N: usize>(&mut self, k: &mut Link<N>, screen: i32, quiet: bool) {
        if self.pending.is_some() {
            if !quiet {
                show_toast(k.ui, "info", "Admin", "Waiting for previous reply");
            }
            return;
        }
        if screen == SCREEN_DEVICE {
            self.cli_queue = alloc::vec![
                String::from("get name"),
                String::from("get owner.info"),
                String::from("get lat"),
                String::from("get lon"),
                String::from("get path.hash.mode"),
            ];
            self.pump_cli_queue(k);
            return;
        }
        if screen == SCREEN_PATH_HASH {
            let Some(ts) = self.gate(k, quiet) else { return };
            let sent = self.send_txt(k, &CliTextMsg::cli_command(ts, "get path.hash.mode"));
            self.after_tx(k.ui, Pending::CliOther, sent);
            return;
        }
        let Some(ts) = self.gate(k, quiet) else { return };
        let (pend, sent) = match screen {
            SCREEN_STATUS => (
                Pending::Status,
                self.send_req(k, NodeReqPlain::get_status(ts)),
            ),
            SCREEN_NEIGHBOURS => (
                Pending::Neighbours,
                self.send_req(k, NodeReqPlain::get_neighbours(ts, NEIGHBOUR_PAGE, 0)),
            ),
            SCREEN_ACL => (Pending::Acl, self.send_req(k, NodeReqPlain::get_acl(ts))),
            SCREEN_RADIO => (
                Pending::CliRadio,
                self.send_txt(k, &CliTextMsg::cli_command(ts, "get radio")),
            ),
            _ => return,
        };
        self.after_tx(k.ui, pend, sent);
    }

    #[inline(never)]
    fn pump_cli_queue<const N: usize>(&mut self, k: &mut Link<N>) {
        if self.pending.is_some() {
            return;
        }
        let Some(cmd) = self.cli_queue.first().cloned() else {
            k.ui.set_admin_refresh_busy(false);
            return;
        };
        let Some(ts) = self.gate(k, false) else { return };
        let sent = self.send_txt(k, &CliTextMsg::cli_command(ts, &cmd));
        self.after_tx(k.ui, Pending::CliOther, sent);
    }

    #[inline(never)]
    fn send_cli<const N: usize>(&mut self, k: &mut Link<N>, kind: CliKind, cmd: &str) {
        let cmd = cmd.trim();
        if cmd.is_empty() || cmd.len() > MAX_CLI_LEN || cmd.chars().any(|c| c.is_control()) {
            show_toast(k.ui, "warn", "Admin", "Invalid command");
            return;
        }
        if !self.session.as_ref().is_some_and(|s| s.logged_in && s.is_admin) {
            show_toast(k.ui, "warn", "Admin", "Admin login required");
            return;
        }
        if self.pending.is_some() && kind != CliKind::Reboot {
            show_toast(k.ui, "info", "Admin", "Waiting for previous reply");
            return;
        }
        let Some(ts) = self.gate(k, false) else { return };
        let sent = self.send_txt(k, &CliTextMsg::cli_command(ts, cmd));
        if kind == CliKind::Reboot {
            match sent {
                Ok(()) => {
                    self.last_tx = Some(Instant::now());
                    self.reset_session(k.ui);
                    k.ui.set_admin_session_status(SharedString::from("Reboot sent"));
                    k.ui.set_admin_screen(1);
                    show_toast(k.ui, "success", "Admin", "Reboot command sent");
                }
                Err(e) => show_toast(k.ui, "error", "Admin", e),
            }
            return;
        }
        self.after_tx(k.ui, Pending::CliOther, sent);
    }

    fn after_tx(&mut self, ui: &MetisMeshWindow, pend: Pending, sent: Result<(), &'static str>) {
        match sent {
            Ok(()) => {
                self.last_tx = Some(Instant::now());
                self.pending = Some((pend, Instant::now()));
                ui.set_admin_refresh_busy(true);
            }
            Err(e) => show_toast(ui, "error", "Admin", e),
        }
    }

    fn peer_secret(&self) -> Option<([u8; 32], [u8; 32])> {
        self.session
            .as_ref()
            .map(|s| (s.peer_pubkey, s.shared_secret))
    }

    #[inline(never)]
    fn send_req<const N: usize>(&self, k: &mut Link<N>, req: NodeReqPlain) -> Result<(), &'static str> {
        let (pk, secret) = self.peer_secret().ok_or("Not connected")?;
        let payload = seal_payload(pk[0], k.identity.short_prefix(), &secret, &req.encode());
        self.tx_peer(k, PayloadType::Req, payload)
    }

    #[inline(never)]
    fn send_txt<const N: usize>(&self, k: &mut Link<N>, msg: &CliTextMsg) -> Result<(), &'static str> {
        let (pk, secret) = self.peer_secret().ok_or("Not connected")?;
        let payload = seal_payload(pk[0], k.identity.short_prefix(), &secret, &msg.encode());
        self.tx_peer(k, PayloadType::TxtMsg, payload)
    }

    /// Prefer Direct + learned out-path after a PATH return; otherwise Flood.
    #[inline(never)]
    fn tx_peer<const N: usize>(
        &self,
        k: &mut Link<N>,
        payload_type: PayloadType,
        payload: Vec<u8>,
    ) -> Result<(), &'static str> {
        let mut pkt = Packet::new(RouteType::Flood, payload_type, payload);
        if let Some(s) = self.session.as_ref() {
            if s.has_out_path {
                pkt.route = RouteType::Direct;
                pkt.path = s.out_path.clone();
                pkt.path_hash_size = s.out_path_hash_size.clamp(1, 3);
            }
        }
        // Login AnonReq still uses Flood via connect()/start_claim_verify.
        if matches!(payload_type, PayloadType::AnonReq) {
            pkt.route = RouteType::Flood;
            pkt.path.clear();
        }
        tx_packet(k, &pkt)
    }

    /// Handles a `Response` / `Path` / `TxtMsg` packet addressed to us from the active session peer.
    #[inline(never)]
    pub fn on_rx(
        &mut self,
        ui: &MetisMeshWindow,
        identity: &NodeIdentity,
        pkt: &Packet,
        heard: &mut Heard,
    ) {
        let Some((peer, secret)) = self.peer_secret() else { return };
        if self.pending.is_none() || pkt.payload.len() < 2 {
            return;
        }
        if pkt.payload[0] != identity.short_prefix() || pkt.payload[1] != peer[0] {
            return;
        }
        let Some(plain) = open_payload(&pkt.payload, &secret) else {
            // Same 1-byte hash can collide with unrelated Path packets — ignore quietly.
            return;
        };
        let (kind, body) = match pkt.payload_type {
            PayloadType::Response | PayloadType::TxtMsg => (pkt.payload_type, plain),
            PayloadType::Path => {
                if let Some((path, hash_size)) = path_bytes_from_return(&plain) {
                    if let Some(s) = self.session.as_mut() {
                        // Reverse hop units so we can Direct-route back to the peer.
                        s.out_path = reverse_path_hops(&path, hash_size);
                        s.out_path_hash_size = hash_size.clamp(1, 3) as u8;
                        s.has_out_path = true;
                        println!(
                            "admin: learned Direct path {} B (hash={} B)",
                            s.out_path.len(),
                            s.out_path_hash_size
                        );
                    }
                }
                match unwrap_path_return(&plain) {
                    Some(v) => v,
                    None => return,
                }
            }
            _ => return,
        };
        match kind {
            PayloadType::Response => self.on_response(ui, &body, &peer, identity, heard),
            PayloadType::TxtMsg => self.on_text(ui, &body, heard),
            _ => {}
        }
    }

    #[inline(never)]
    fn on_response(
        &mut self,
        ui: &MetisMeshWindow,
        body: &[u8],
        peer: &[u8; 32],
        identity: &NodeIdentity,
        heard: &Heard,
    ) {
        let Some((pend, _)) = self.pending else { return };
        match pend {
            Pending::Login | Pending::ClaimVerify => {
                let is_claim = pend == Pending::ClaimVerify;
                let Some(ok) = LoginOkResponse::decode(body) else {
                    self.pending = None;
                    if is_claim {
                        self.claim_verify = None;
                        self.session = None;
                        self.claim_outcome =
                            Some(ClaimOutcome::Failed("Wrong password — login rejected"));
                    } else {
                        ui.set_admin_session_status(SharedString::from("Login rejected"));
                        show_toast(ui, "error", "Admin", "Login rejected");
                    }
                    return;
                };
                self.pending = None;
                if is_claim {
                    let Some(pending) = self.claim_verify.take() else {
                        return;
                    };
                    if !ok.is_admin {
                        self.session = None;
                        self.claim_outcome = Some(ClaimOutcome::Failed(
                            "Password OK for guest only — need admin password",
                        ));
                        return;
                    }
                    if let Some(s) = self.session.as_mut() {
                        s.logged_in = true;
                        s.is_admin = true;
                        s.permissions = ok.permissions;
                        s.last_ok_at = Some(Instant::now());
                    }
                    ui.set_admin_session_connected(true);
                    ui.set_admin_session_admin(true);
                    ui.set_admin_session_status(SharedString::from("Logged in · admin"));
                    self.claim_outcome = Some(ClaimOutcome::Verified {
                        pubkey: pending.pubkey,
                        password: pending.password,
                    });
                    return;
                }
                if let Some(s) = self.session.as_mut() {
                    s.logged_in = true;
                    s.is_admin = ok.is_admin;
                    s.permissions = ok.permissions;
                    s.last_ok_at = Some(Instant::now());
                }
                ui.set_admin_session_connected(true);
                ui.set_admin_session_admin(ok.is_admin);
                ui.set_admin_session_status(SharedString::from(if ok.is_admin {
                    "Logged in · admin"
                } else {
                    "Logged in · guest"
                }));
                // Jump straight to the Manage hub so Status/Neighbors/ACL/Radio/Reboot
                // are visible even when the Connect card would clip Manage →.
                ui.set_admin_screen(2);
                show_toast(
                    ui,
                    "success",
                    "Admin",
                    if ok.is_admin {
                        "Repeater login OK"
                    } else {
                        "Logged in (guest) — limited access"
                    },
                );
                println!(
                    "admin: login OK admin={} perms=0x{:02x} fw={}",
                    ok.is_admin, ok.permissions, ok.firmware_ver_level
                );
            }
            Pending::Status => {
                let Some(stats) = NodeRespPlain::decode(body).and_then(|r| r.as_stats()) else { return };
                ui.set_admin_status_text(SharedString::from(status_text(&stats).as_str()));
                self.done(ui);
            }
            Pending::Neighbours => {
                let Some(resp) = NodeRespPlain::decode(body) else { return };
                let rows = neighbour_rows(&resp.body, heard);
                ui.set_admin_neighbors(ModelRc::new(VecModel::from(rows)));
                self.done(ui);
            }
            Pending::Acl => {
                let Some(resp) = NodeRespPlain::decode(body) else { return };
                let can_admin = self.session.as_ref().is_some_and(|s| s.is_admin);
                let rows = acl_rows(&resp.body, heard, identity, peer, can_admin);
                ui.set_admin_acl_entries(ModelRc::new(VecModel::from(rows)));
                self.done(ui);
            }
            Pending::CliRadio | Pending::CliOther => {}
        }
    }

    #[inline(never)]
    fn on_text(&mut self, ui: &MetisMeshWindow, body: &[u8], heard: &mut Heard) {
        let Some((pend, _)) = self.pending else { return };
        if !matches!(pend, Pending::CliRadio | Pending::CliOther) {
            return;
        }
        let Some(msg) = CliTextMsg::decode(body) else { return };
        let text = msg.message.trim_end_matches('\0').trim();
        let screen = ui.get_admin_screen();
        if pend == Pending::CliRadio || screen == SCREEN_RADIO {
            ui.set_admin_radio_text(SharedString::from(text));
            self.done(ui);
            return;
        }
        if screen == SCREEN_DEVICE || screen == SCREEN_PATH_HASH {
            let cmd = self.cli_queue.first().cloned().unwrap_or_default();
            if !self.cli_queue.is_empty() {
                self.cli_queue.remove(0);
            }
            if cmd == "get name" {
                let name = text.trim();
                if !name.is_empty() {
                    ui.set_admin_target_name(SharedString::from(name));
                    if let Some(pk) = self.selected.as_ref() {
                        if apply_contact_name(heard, pk, name) {
                            sync_claimed_list(ui, heard, &self.claims);
                        }
                    }
                }
            }
            let prev = ui.get_admin_device_text();
            let line = if cmd.is_empty() {
                String::from(text)
            } else {
                format!("{cmd} → {text}")
            };
            let placeholder = prev.is_empty()
                || prev.as_str().starts_with("Tap ")
                || prev.as_str().starts_with("Route:");
            let merged = if placeholder && (cmd.starts_with("get ") || cmd.is_empty()) {
                // Keep the local Device blurb (starts with Name:) and append pulls.
                if prev.as_str().starts_with("Name:") {
                    format!("{prev}\n—\n{line}")
                } else {
                    line
                }
            } else if prev.is_empty() {
                line
            } else {
                format!("{prev}\n{line}")
            };
            ui.set_admin_device_text(SharedString::from(merged.as_str()));
            self.pending = None;
            ui.set_admin_refresh_busy(!self.cli_queue.is_empty());
            return;
        }
        show_toast(ui, "success", "Repeater", text);
        self.done(ui);
    }

    fn copy_pubkey(&self, ui: &MetisMeshWindow) {
        let Some(pk) = self.selected.as_ref() else {
            show_toast(ui, "warn", "Admin", "No node selected");
            return;
        };
        let hex = bytes_to_hex_upper(pk);
        let prev = ui.get_admin_device_text();
        let line = format!("Pubkey:\n{hex}");
        let merged = if prev.is_empty() {
            line
        } else if prev.as_str().contains("Pubkey:") {
            String::from(prev.as_str())
        } else {
            format!("{prev}\n{line}")
        };
        ui.set_admin_device_text(SharedString::from(merged.as_str()));
        show_toast(ui, "success", "Admin", "Public key shown on screen");
    }

    fn queue_set_position<const N: usize>(&mut self, k: &mut Link<N>) {
        let Some((lat, lon)) = k.our_loc else {
            show_toast(k.ui, "warn", "Admin", "No GPS fix — wait for a lock");
            return;
        };
        let lat_s = format!("{:.5}", lat as f64 / 1_000_000.0);
        let lon_s = format!("{:.5}", lon as f64 / 1_000_000.0);
        self.cli_queue = alloc::vec![
            format!("set lat {lat_s}"),
            format!("set lon {lon_s}"),
            String::from("get lat"),
            String::from("get lon"),
        ];
        k.ui.set_admin_screen(SCREEN_DEVICE);
        self.pump_cli_queue(k);
    }

    fn set_path_mode(&mut self, ui: &MetisMeshWindow, want_direct: bool) {
        let Some(s) = self.session.as_mut() else {
            show_toast(ui, "warn", "Admin", "Connect first");
            return;
        };
        if want_direct {
            s.has_out_path = true;
            let msg = if s.out_path.is_empty() {
                "Using Direct (0 hop)"
            } else {
                "Using learned Direct path"
            };
            show_toast(ui, "success", "Admin", msg);
        } else {
            s.has_out_path = false;
            show_toast(ui, "info", "Admin", "Using Flood until a path is learned");
        }
        if ui.get_admin_screen() == SCREEN_PATH_HASH {
            let route = if s.has_out_path {
                if s.out_path.is_empty() {
                    String::from("Direct (0 hop)")
                } else {
                    format!("Direct {} B path", s.out_path.len())
                }
            } else {
                String::from("Flood")
            };
            ui.set_admin_device_text(SharedString::from(
                format!("Route: {route}\nTap Refresh for path.hash.mode, or set 1 / 2 / 3 byte advert hash size.")
                    .as_str(),
            ));
        }
    }

    /// Continue Device pull queue from the render loop (respects TX_GAP).
    pub fn tick_cli_queue<const N: usize>(&mut self, k: &mut Link<N>) {
        let screen = k.ui.get_admin_screen();
        if screen != SCREEN_DEVICE && screen != SCREEN_PATH_HASH {
            return;
        }
        if self.cli_queue.is_empty() || self.pending.is_some() {
            return;
        }
        self.pump_cli_queue(k);
    }

    fn done(&mut self, ui: &MetisMeshWindow) {
        self.pending = None;
        ui.set_admin_refresh_busy(false);
        if let Some(s) = self.session.as_mut() {
            s.last_ok_at = Some(Instant::now());
        }
    }
}

#[inline(never)]
fn persist(
    kv: &mut InternalFlash,
    identity: &NodeIdentity,
    entries: &[ClaimEntry],
    salt: u8,
) -> Result<(), &'static str> {
    let blob = encode_claims_blob(&identity.seed_bytes(), entries, salt).map_err(|_| "Claim encode failed")?;
    storage::save_claims(kv, &blob).map_err(|e| {
        println!("admin: claim flash write failed ({e:?})");
        "Flash write failed"
    })
}

#[inline(never)]
fn shared_secret(identity: &NodeIdentity, pk: &[u8; 32]) -> Option<[u8; 32]> {
    identity.calc_shared_secret(pk).ok()
}

#[inline(never)]
fn login_payload(identity: &NodeIdentity, pk: &[u8; 32], secret: &[u8; 32], plain: &AnonLoginPlain) -> Vec<u8> {
    encode_anon_login_payload(pk[0], &identity.public_key_bytes(), secret, plain)
}

#[inline(never)]
fn seal_payload(dest: u8, src: u8, secret: &[u8; 32], plain: &[u8]) -> Vec<u8> {
    PeerDatagram::seal(dest, src, secret, plain).encode()
}

#[inline(never)]
fn open_payload(payload: &[u8], secret: &[u8; 32]) -> Option<Vec<u8>> {
    PeerDatagram::decode(payload)?.open(secret).ok()
}

#[inline(never)]
fn tx_packet<const N: usize>(k: &mut Link<N>, pkt: &Packet) -> Result<(), &'static str> {
    let Some(r) = k.radio.as_mut() else {
        return Err("Radio offline");
    };
    let wire = pkt.encode().map_err(|_| "Packet too long")?;
    r.transmit(&wire).map_err(|e| {
        println!("admin: LoRa TX failed ({e:?})");
        "LoRa TX failed"
    })?;
    k.dedup.check_and_insert(pkt.dedup_hash());
    *k.tx_flood_total += 1;
    k.ui.set_traffic_sent_flood(*k.tx_flood_total);
    println!("admin: TX {:?} ({} B)", pkt.payload_type, wire.len());
    Ok(())
}

/// `PATH` return plaintext: `path_len | path | extra_type | extra…` -> `(extra payload type, extra)`.
#[inline(never)]
fn unwrap_path_return(plain: &[u8]) -> Option<(PayloadType, Vec<u8>)> {
    let len_byte = *plain.first()?;
    let hash_size = usize::from(len_byte >> 6) + 1;
    let hop_count = usize::from(len_byte & 0x3F);
    let idx = 1 + hop_count * hash_size;
    let extra_type = PayloadType::from_u8(*plain.get(idx)? & 0x0F);
    if !matches!(extra_type, PayloadType::Response | PayloadType::TxtMsg) {
        return None;
    }
    Some((extra_type, plain.get(idx + 1..)?.to_vec()))
}

fn path_bytes_from_return(plain: &[u8]) -> Option<(Vec<u8>, usize)> {
    let len_byte = *plain.first()?;
    let hash_size = usize::from(len_byte >> 6) + 1;
    let hop_count = usize::from(len_byte & 0x3F);
    let end = 1 + hop_count * hash_size;
    if plain.len() < end {
        return None;
    }
    // Empty path = zero-hop Direct neighbor (still mark has_out_path).
    Some((plain[1..end].to_vec(), hash_size))
}

fn reverse_path_hops(path: &[u8], hash_size: usize) -> Vec<u8> {
    let size = hash_size.max(1);
    if path.is_empty() || path.len() % size != 0 {
        return path.iter().rev().copied().collect();
    }
    let mut out = Vec::with_capacity(path.len());
    for hop in path.chunks(size).rev() {
        out.extend_from_slice(hop);
    }
    out
}

fn approx_distance_m(a: (i32, i32), b: (i32, i32)) -> f32 {
    let dlat_m = (b.0 - a.0) as f32 / 1_000_000.0 * 111_320.0;
    let mean_lat = (a.0 + b.0) as f32 / 2_000_000.0;
    let lat_rad = mean_lat * 0.017_453_292;
    // cos(x) ≈ 1 - x²/2 + x⁴/24 (enough for distance labels)
    let cos_lat = 1.0 - (lat_rad * lat_rad) / 2.0 + (lat_rad * lat_rad * lat_rad * lat_rad) / 24.0;
    let dlon_m = (b.1 - a.1) as f32 / 1_000_000.0 * 111_320.0 * cos_lat;
    libm::sqrtf(dlat_m * dlat_m + dlon_m * dlon_m)
}

fn fmt_distance(meters: f32, miles: bool) -> String {
    if miles {
        let mi = meters / 1609.344;
        if mi < 0.1 {
            format!("{:.0} ft", meters * 3.28084)
        } else {
            format!("{mi:.1} mi")
        }
    } else if meters < 1000.0 {
        format!("{meters:.0} m")
    } else {
        format!("{:.1} km", meters / 1000.0)
    }
}

fn device_local_blurb(
    selected: Option<&[u8; 32]>,
    heard: &Heard,
    our_loc: Option<(i32, i32)>,
    miles: bool,
) -> String {
    let Some(pk) = selected else {
        return String::from("No node selected.");
    };
    let contact = heard.iter().find(|(c, _, _)| {
        !c.deleted && (c.public_key == *pk || c.public_key[..8] == pk[..8])
    });
    let mut lines = Vec::new();
    if let Some((c, item, seen)) = contact {
        lines.push(format!("Name: {}", c.name));
        lines.push(format!("Role: {}", item.kind_label.as_str()));
        let hops = if c.hops == 0 {
            String::from("Direct")
        } else {
            format!("{} hop(s)", c.hops)
        };
        lines.push(format!("Hops: {hops}"));
        lines.push(format!("Last advert: {}", item.last_heard.as_str()));
        if let Some(ago) = seen {
            lines.push(format!("Seen: {}s ago", ago.elapsed().as_secs()));
        }
        if let Some((lat, lon)) = c.location_e6 {
            lines.push(format!(
                "Position: {:.5},{:.5}",
                lat as f64 / 1_000_000.0,
                lon as f64 / 1_000_000.0
            ));
            if let Some(us) = our_loc {
                let d = approx_distance_m(us, (lat, lon));
                lines.push(format!("Distance: {}", fmt_distance(d, miles)));
            } else {
                lines.push(String::from("Distance: (no GPS fix)"));
            }
        } else {
            lines.push(String::from("Position: (unknown)"));
            lines.push(String::from("Distance: —"));
        }
    } else {
        lines.push(format!("Name: Node-{}", short_hex(pk)));
        lines.push(String::from("Hops: (not in contacts)"));
        lines.push(String::from("Last advert: —"));
    }
    lines.push(format!("Pubkey: {}", bytes_to_hex_upper(pk)));
    lines.push(String::from(
        "Refresh pulls name / owner / lat / lon / path.hash.mode.",
    ));
    lines.join("\n")
}

fn short_hex(pk: &[u8; 32]) -> String {
    bytes_to_hex_upper(&pk[..4])
}

fn is_placeholder_name(name: &str) -> bool {
    let rest = match name.strip_prefix("Node-") {
        Some(r) if !r.is_empty() => r,
        _ => return false,
    };
    rest.len() <= 16 && rest.chars().all(|c| c.is_ascii_hexdigit())
}

/// Updates a matching contact's display name; returns true when it changed.
fn apply_contact_name(heard: &mut Heard, pk: &[u8; 32], name: &str) -> bool {
    let Some((c, item, _)) = heard.iter_mut().find(|(c, _, _)| {
        !c.deleted && (c.public_key == *pk || c.public_key[..8] == pk[..8])
    }) else {
        return false;
    };
    if c.name == name {
        return false;
    }
    c.name = String::from(name);
    item.name = SharedString::from(name);
    true
}

fn clear_sections(ui: &MetisMeshWindow) {
    ui.set_admin_status_text(SharedString::new());
    ui.set_admin_radio_text(SharedString::new());
    ui.set_admin_device_text(SharedString::new());
    ui.set_admin_neighbors(ModelRc::new(VecModel::from(Vec::<AdminNeighbor>::new())));
    ui.set_admin_acl_entries(ModelRc::new(VecModel::from(Vec::<AdminAclEntry>::new())));
}

fn node_id_from_pubkey(pk: &[u8; 32]) -> i32 {
    i32::from_le_bytes([pk[0], pk[1], pk[2], pk[3]]).wrapping_abs()
}

/// Pushes the claimed-node list for the Admin app.
///
/// The encrypted claim table is the source of truth (passwords survive even when the
/// matching contact falls out of the 128-contact restore window). Contact metadata is
/// joined when present; orphaned `claimed` contact bits still appear as a fallback.
#[inline(never)]
pub fn sync_claimed_list(ui: &MetisMeshWindow, heard: &Heard, claims: &[ClaimEntry]) {
    let mut rows: Vec<AdminClaimedNode> = Vec::new();
    for e in claims.iter() {
        let contact = heard.iter().find(|(c, _, _)| {
            !c.deleted && (c.public_key == e.pubkey || c.public_key[..8] == e.pubkey[..8])
        });
        let (name, role, node_id) = if let Some((c, item, _)) = contact {
            (c.name.as_str(), item.kind_label.as_str(), item.node_id)
        } else {
            // Synthesize a stable row so Admin is usable without a restored contact.
            (
                "",
                "Repeater",
                node_id_from_pubkey(&e.pubkey),
            )
        };
        let display = if name.is_empty() || is_placeholder_name(name) {
            // Keep placeholder only when we truly have nothing better yet.
            if name.is_empty() {
                format!("Node-{}", short_hex(&e.pubkey))
            } else {
                String::from(name)
            }
        } else {
            String::from(name)
        };
        rows.push(AdminClaimedNode {
            node_id,
            name: SharedString::from(display.as_str()),
            pubkey_short: SharedString::from(short_hex(&e.pubkey).as_str()),
            role_label: SharedString::from(role),
        });
    }
    // Contacts flagged claimed but missing from the password table (legacy / partial unclaim).
    for (c, item, _) in heard.iter() {
        if c.deleted || !c.claimed {
            continue;
        }
        let already = claims.iter().any(|e| {
            e.pubkey == c.public_key || e.pubkey[..8] == c.public_key[..8]
        });
        if already {
            continue;
        }
        rows.push(AdminClaimedNode {
            node_id: item.node_id,
            name: SharedString::from(c.name.as_str()),
            pubkey_short: SharedString::from(short_hex(&c.public_key).as_str()),
            role_label: item.kind_label.clone(),
        });
    }
    println!(
        "admin: sync claimed list → {} row(s) ({} claim(s))",
        rows.len(),
        claims.len()
    );
    ui.set_admin_claimed_nodes(ModelRc::new(VecModel::from(rows)));
}

/// Re-applies `claimed` on heard contacts that match the claim table (prefix or exact).
/// Returns how many contacts were updated in RAM (caller should persist if desired).
#[inline(never)]
pub fn reconcile_claimed_bits(heard: &mut Heard, claims: &[ClaimEntry]) -> usize {
    let mut n = 0;
    for e in claims.iter() {
        if let Some((c, item, _)) = heard.iter_mut().find(|(c, _, _)| {
            !c.deleted && (c.public_key == e.pubkey || c.public_key[..8] == e.pubkey[..8])
        }) {
            // Prefer the full claim pubkey when the contact only had an 8-byte prefix.
            if c.public_key != e.pubkey {
                c.public_key = e.pubkey;
            }
            if !c.claimed {
                c.claimed = true;
                c.saved = true;
                item.claimed = true;
                item.saved = true;
                n += 1;
            }
        }
    }
    n
}

fn fmt_snr_q4(q4: i32) -> String {
    let x10 = q4 * 10 / 4;
    format!("{}{}.{}", if x10 < 0 { "-" } else { "" }, x10.abs() / 10, x10.abs() % 10)
}

fn fmt_dur(secs: u32) -> String {
    let (d, h, m) = (secs / 86_400, (secs % 86_400) / 3600, (secs % 3600) / 60);
    if d > 0 {
        format!("{d}d {h}h {m}m")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m {}s", secs % 60)
    }
}

#[inline(never)]
fn status_text(s: &RepeaterStats) -> String {
    let mv = u32::from(s.batt_milli_volts);
    format!(
        "Battery {}.{:02} V\nUptime {}\nNoise {} dBm · RSSI {} dBm\nSNR {} dB\nPackets rx {} / tx {}\nFlood rx {} / tx {}\nDirect rx {} / tx {}\nAirtime tx {} · rx {}\nTX queue {} · errors {}",
        mv / 1000,
        (mv % 1000) / 10,
        fmt_dur(s.total_up_time_secs),
        s.noise_floor,
        s.last_rssi,
        fmt_snr_q4(i32::from(s.last_snr_q4)),
        s.n_packets_recv,
        s.n_packets_sent,
        s.n_recv_flood,
        s.n_sent_flood,
        s.n_recv_direct,
        s.n_sent_direct,
        fmt_dur(s.total_air_time_secs),
        fmt_dur(s.total_rx_air_time_secs),
        s.curr_tx_queue_len,
        s.err_events,
    )
}

fn name_for(heard: &Heard, prefix: &[u8]) -> String {
    heard
        .iter()
        .find(|(c, _, _)| c.public_key.starts_with(prefix))
        .map(|(c, _, _)| c.name.clone())
        .unwrap_or_else(|| bytes_to_hex_upper(&prefix[..prefix.len().min(4)]))
}

/// Neighbour body: `total u16 | results u16 | (pubkey[8] | heard_secs_ago u32 | snr_q4 i8)*`.
#[inline(never)]
fn neighbour_rows(body: &[u8], heard: &Heard) -> Vec<AdminNeighbor> {
    const ENTRY: usize = 8 + 4 + 1;
    let mut rows = Vec::new();
    if body.len() < 4 {
        return rows;
    }
    let count = usize::from(u16::from_le_bytes([body[2], body[3]]));
    for chunk in body[4..].chunks_exact(ENTRY).take(count.min(32)) {
        let secs = u32::from_le_bytes([chunk[8], chunk[9], chunk[10], chunk[11]]);
        let ago = if secs < 90 {
            format!("{secs}s")
        } else if secs < 5400 {
            format!("{}m", secs / 60)
        } else {
            format!("{}h", secs / 3600)
        };
        let detail = format!("{ago} ago · SNR {} dB", fmt_snr_q4(i32::from(chunk[12] as i8)));
        rows.push(AdminNeighbor {
            name: SharedString::from(name_for(heard, &chunk[..8]).as_str()),
            detail: SharedString::from(detail.as_str()),
        });
    }
    rows
}

/// ACL body: `(pubkey[6] | permissions u8)*`.
#[inline(never)]
fn acl_rows(
    body: &[u8],
    heard: &Heard,
    identity: &NodeIdentity,
    peer: &[u8; 32],
    can_admin: bool,
) -> Vec<AdminAclEntry> {
    let own = identity.public_key_bytes();
    let mut rows = Vec::new();
    for chunk in body.chunks_exact(7).take(32) {
        let perms = chunk[6];
        if perms == 0 {
            continue;
        }
        let prefix = &chunk[..6];
        let role = perms & 0x03;
        let is_self = own.starts_with(prefix) || peer.starts_with(prefix);
        let label = match role {
            0 => "Guest",
            1 => "Read-only",
            2 => "Read/write",
            _ => "Admin",
        };
        rows.push(AdminAclEntry {
            name: SharedString::from(name_for(heard, prefix).as_str()),
            perm_label: SharedString::from(label),
            can_revoke: can_admin && !is_self,
            revoke_cmd: SharedString::from(format!("setperm {} 0", bytes_to_hex_upper(prefix)).as_str()),
        });
    }
    rows
}
