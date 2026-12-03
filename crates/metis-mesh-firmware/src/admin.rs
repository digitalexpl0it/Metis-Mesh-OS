//! MeshCore repeater admin: claim table, login session, Req/CliData TX and response decode.
//!
//! Slint callbacks only record intent in [`AdminEvents`]; the render loop runs
//! [`AdminState::process`] so LoRa TX and flash writes never happen inside a callback.

use alloc::{collections::VecDeque, format, string::String, vec::Vec};
use core::cell::{Cell, RefCell};
use embassy_time::{Duration, Instant};
use esp_println::println;
use slint::{ModelRc, SharedString, VecModel};

use metis_mesh_core::claim_store::{decode_claims_blob, encode_claims_blob, ClaimEntry};
use metis_mesh_core::identity::{bytes_to_hex_upper, NodeIdentity};
use metis_mesh_core::meshcore::{
    cli_reply_value, community_presets, encode_anon_login_payload, is_admin_password_changed_reply,
    parse_cli_f32, parse_cli_i32, parse_cli_on_off, parse_cli_path_hash_mode, parse_cli_radio,
    parse_cli_region_home, parse_cli_region_tree, AnonLoginPlain, CliTextMsg, DedupCache,
    LoginOkResponse, NodeReqPlain, NodeRespPlain, Packet, PayloadType, PeerDatagram, RepeaterStats,
    RouteType, TXT_TYPE_CLI_DATA,
};
use metis_mesh_core::records::StoredContact;
use metis_mesh_ui::{
    AdminAclEntry, AdminClaimedNode, AdminNeighbor, AdminRegion, ContactItem, MetisMeshWindow,
};

use crate::radio::Sx1262Radio;
use crate::show_toast;
use crate::storage::{self, InternalFlash};

pub type Heard = [(StoredContact, ContactItem, Option<Instant>)];

// Next step is only sent after the previous reply (or timeout), so the gap
// mostly covers the repeater's TX turnaround — 1.5 s keeps multi-step
// refreshes snappy without colliding with the reply still on air.
const TX_GAP: Duration = Duration::from_millis(1500);
// Replies from a reachable repeater land in ~1-3 s; 12 s is generous for
// multi-hop Flood while keeping a lost reply from stalling a section.
const REPLY_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_CLI_LEN: usize = 160;
const NEIGHBOUR_PAGE: u8 = 8;
const SCREEN_STATUS: i32 = 3;
const SCREEN_NEIGHBOURS: i32 = 4;
const SCREEN_ACL: i32 = 5;
const SCREEN_RADIO: i32 = 6;
const SCREEN_DEVICE: i32 = 8;
const SCREEN_PATH_HASH: i32 = 9;
const SCREEN_POSITION: i32 = 10;
const SCREEN_SECURITY: i32 = 11;
const SCREEN_MAINT: i32 = 12;
/// Job tag for Terminal-app commands (replies go to the terminal, not a section).
const SCREEN_TERMINAL: i32 = 90;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pending {
    Login,
    /// AnonReq sent to validate a Claim password before persisting it.
    ClaimVerify,
    Status,
    Neighbours,
    Acl,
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

pub struct RadioApply {
    pub freq: String,
    pub bw: String,
    pub sf: String,
    pub cr: String,
    pub tx: String,
    pub repeat: bool,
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
    pub apply_position: RefCell<Option<(String, String)>>,
    pub apply_radio: RefCell<Option<RadioApply>>,
    pub apply_preset: RefCell<Option<String>>,
    /// `(is_admin_password, new_password)` — never logged.
    pub password_change: RefCell<Option<(bool, String)>>,
    pub confirm_save_password: Cell<bool>,
    pub neighbor_remove: RefCell<Option<String>>,
    pub discover_neighbors: Cell<bool>,
}

#[allow(dead_code)]
pub struct AdminSession {
    pub peer_pubkey: [u8; 32],
    pub shared_secret: [u8; 32],
    pub permissions: u8,
    pub firmware_ver_level: u8,
    pub last_ok_at: Option<Instant>,
    pub logged_in: bool,
    pub is_admin: bool,
    /// Direct out-path toward the peer (reversed from PATH returns). Empty = zero-hop Direct.
    pub out_path: Vec<u8>,
    pub out_path_hash_size: u8,
    pub has_out_path: bool,
    /// Learned path timed out; prefer Flood until a fresh path is learned.
    pub route_stale: bool,
}

/// A learned fact Admin cannot persist itself; drained by the firmware main loop.
pub enum AdminOutcome {
    ContactNameLearned { pubkey: [u8; 32], name: String },
    ContactPositionLearned { pubkey: [u8; 32], lat_e6: i32, lon_e6: i32 },
    AdminPasswordChanged { pubkey: [u8; 32], new_password: String },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BinaryKind {
    Status,
    Neighbours(u16),
    Acl,
}

#[derive(Clone)]
struct JobStep {
    cmd: String,
    binary: Option<BinaryKind>,
    attempts: u8,
    /// Fire-and-forget (e.g. `reboot`): the repeater sends no reply, so the
    /// step completes as soon as it is transmitted instead of timing out.
    no_reply: bool,
}

impl JobStep {
    fn cli(cmd: impl Into<String>) -> Self {
        Self { cmd: cmd.into(), binary: None, attempts: 0, no_reply: false }
    }
    fn cli_no_reply(cmd: impl Into<String>) -> Self {
        Self { cmd: cmd.into(), binary: None, attempts: 0, no_reply: true }
    }
    fn binary(kind: BinaryKind) -> Self {
        Self { cmd: String::new(), binary: Some(kind), attempts: 0, no_reply: false }
    }
    fn is_mutating(&self) -> bool {
        if self.binary.is_some() {
            return false;
        }
        is_mutating_cmd(&self.cmd)
    }
}

struct AdminJob {
    screen: i32,
    steps: VecDeque<JobStep>,
    /// Step count at enqueue time (progress display; paging may append more).
    total: usize,
}

struct ActiveReq {
    kind: Pending,
    at: Instant,
    screen: i32,
    cmd: String,
    request_ts: u32,
    session_gen: u32,
}

pub struct AdminState {
    pub claims: Vec<ClaimEntry>,
    pub selected: Option<[u8; 32]>,
    pub session: Option<AdminSession>,
    pending: Option<ActiveReq>,
    active_job: Option<AdminJob>,
    jobs: VecDeque<AdminJob>,
    session_gen: u32,
    last_tx: Option<Instant>,
    last_ts: u32,
    /// Password being checked with the repeater before we write the claim table.
    claim_verify: Option<ClaimVerify>,
    claim_outcome: Option<ClaimOutcome>,
    outcomes: Vec<AdminOutcome>,
    neighbour_accum: Vec<AdminNeighbor>,
    fetched_lat_e6: Option<i32>,
    fetched_lon_e6: Option<i32>,
    position_outcome_sent: bool,
    pending_admin_password: Option<String>,
    password_relogin_needed: bool,
    login_is_password_verify: bool,
    /// Last CLI reply body + the step it answered (duplicate-copy suppression).
    last_cli_raw: String,
    last_cli_cmd: String,
    last_cli_at: Option<Instant>,
    /// Single automatic retry for claim-verify / login when no reply arrives
    /// (one lost Flood packet must not fail the whole attempt).
    claim_attempts: u8,
    claim_retry_needed: bool,
    login_attempts: u8,
    login_retry_needed: bool,
    login_saved: bool,
    /// Terminal command waiting for a saved-password login to complete.
    terminal_wait: Option<String>,
    /// Terminal output lines produced by logins/replies/timeouts; the main
    /// loop drains these into the Terminal screen's line model.
    terminal_out: Vec<String>,
}

/// Everything a TX needs, borrowed for one `process` call.
pub struct Link<'a, 'r, 'd, const N: usize> {
    pub ui: &'a MetisMeshWindow,
    pub identity: &'a NodeIdentity,
    pub radio: &'a mut Option<Sx1262Radio<'r, 'd>>,
    pub dedup: &'a mut DedupCache<N>,
    pub tx_flood_total: &'a mut i32,
    /// Session airtime accounting (Airtime app) — Admin/Terminal TX counts too.
    pub airtime: &'a mut crate::radio::AirtimeTracker,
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
            active_job: None,
            jobs: VecDeque::new(),
            session_gen: 0,
            last_tx: None,
            last_ts: 0,
            claim_verify: None,
            claim_outcome: None,
            outcomes: Vec::new(),
            neighbour_accum: Vec::new(),
            fetched_lat_e6: None,
            fetched_lon_e6: None,
            position_outcome_sent: false,
            pending_admin_password: None,
            password_relogin_needed: false,
            login_is_password_verify: false,
            last_cli_raw: String::new(),
            last_cli_cmd: String::new(),
            last_cli_at: None,
            claim_attempts: 0,
            claim_retry_needed: false,
            login_attempts: 0,
            login_retry_needed: false,
            login_saved: true,
            terminal_wait: None,
            terminal_out: Vec::new(),
        }
    }

    /// Drains pending Terminal output lines (login results, CLI replies).
    pub fn take_terminal_lines(&mut self) -> Vec<String> {
        core::mem::take(&mut self.terminal_out)
    }

    /// Drains a finished Claim verify (success → persist password; failure → toast + abort).
    pub fn take_claim_outcome(&mut self) -> Option<ClaimOutcome> {
        self.claim_outcome.take()
    }

    pub fn take_outcomes(&mut self) -> Vec<AdminOutcome> {
        core::mem::take(&mut self.outcomes)
    }

    pub fn claim_verify_in_flight(&self) -> bool {
        self.claim_verify.is_some()
            && self
                .pending
                .as_ref()
                .is_some_and(|a| a.kind == Pending::ClaimVerify)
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
        if self.password_relogin_needed {
            self.password_relogin_needed = false;
            self.start_password_relogin(k);
        }
        if self.claim_retry_needed {
            self.claim_retry_needed = false;
            self.resend_claim_verify(k);
        }
        if self.login_retry_needed {
            self.login_retry_needed = false;
            let saved = self.login_saved;
            self.connect(k, saved);
            self.login_attempts = 1; // the retry itself must not re-arm another
        }
        self.tick_jobs(k);
        if let Some(id) = ev.select.take() {
            self.select(k.ui, id, heard);
        }
        if let Some(saved) = ev.connect.take() {
            self.login_attempts = 0;
            self.login_saved = saved;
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
        if let Some((lat, lon)) = ev.apply_position.borrow_mut().take() {
            self.queue_apply_position(k.ui, &lat, &lon);
        }
        if let Some(r) = ev.apply_radio.borrow_mut().take() {
            self.queue_apply_radio(k.ui, &r);
        }
        if let Some(name) = ev.apply_preset.borrow_mut().take() {
            self.apply_preset(k.ui, &name);
        }
        if let Some((is_admin, pw)) = ev.password_change.borrow_mut().take() {
            self.queue_password_change(k.ui, is_admin, pw);
        }
        if ev.confirm_save_password.take() {
            if let (Some(pk), Some(pw)) = (self.selected, self.pending_admin_password.take()) {
                self.outcomes.push(AdminOutcome::AdminPasswordChanged { pubkey: pk, new_password: pw });
                k.ui.set_admin_password_verify_failed(false);
                show_toast(k.ui, "success", "Admin", "New password saved on this device");
            }
        }
        if let Some(prefix) = ev.neighbor_remove.borrow_mut().take() {
            self.enqueue_job(SCREEN_NEIGHBOURS, alloc::vec![
                JobStep::cli(format!("neighbor.remove {prefix}")),
                JobStep::binary(BinaryKind::Neighbours(0)),
            ]);
        }
        if ev.discover_neighbors.take() {
            self.enqueue_job(SCREEN_NEIGHBOURS, alloc::vec![
                JobStep::cli("discover.neighbors"),
                JobStep::binary(BinaryKind::Neighbours(0)),
            ]);
        }
        if let Some((kind, cmd)) = ev.cli.borrow_mut().take() {
            self.send_cli(k, kind, &cmd);
        }
        self.tick_jobs(k);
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
        self.active_job = None;
        self.jobs.clear();
        self.session_gen = self.session_gen.wrapping_add(1);
        self.neighbour_accum.clear();
        self.pending_admin_password = None;
        self.password_relogin_needed = false;
        self.login_is_password_verify = false;
        self.claim_retry_needed = false;
        self.login_retry_needed = false;
        self.claim_attempts = 0;
        self.login_attempts = 0;
        self.terminal_wait = None;
        ui.set_admin_session_status(SharedString::from("Idle"));
        ui.set_admin_session_connected(false);
        ui.set_admin_session_admin(false);
        ui.set_admin_refresh_busy(false);
        ui.set_admin_password_verify_failed(false);
        clear_sections(ui);
    }

    #[inline(never)]
    fn tick(&mut self, ui: &MetisMeshWindow) {
        let Some(active) = self.pending.take() else { return };
        if active.at.elapsed() < REPLY_TIMEOUT {
            self.pending = Some(active);
            return;
        }
        // Recomputed below for step timeouts; login/claim timeouts end the session.
        ui.set_admin_refresh_busy(false);
        match active.kind {
            Pending::Login => {
                let was_pw_verify = self.login_is_password_verify;
                self.login_is_password_verify = false;
                if !was_pw_verify && self.login_attempts == 0 {
                    // One lost Flood packet must not fail the login: retry once.
                    self.login_attempts = 1;
                    self.login_retry_needed = true;
                    ui.set_admin_session_status(SharedString::from("No reply — retrying login…"));
                    println!("admin: login no reply — scheduling one retry");
                } else {
                    self.session = None;
                    if was_pw_verify {
                        ui.set_admin_password_verify_failed(true);
                        show_toast(ui, "warn", "Admin", "Password changed but re-login timed out — confirm save below");
                    } else {
                        ui.set_admin_session_status(SharedString::from("No reply from repeater"));
                        show_toast(ui, "warn", "Admin", "No reply from repeater");
                        if self.terminal_wait.take().is_some() {
                            self.terminal_out.push(String::from(
                                "No reply from repeater — login timed out. Check range and try again.",
                            ));
                        }
                    }
                }
            }
            Pending::ClaimVerify => {
                if self.claim_attempts == 0 && self.claim_verify.is_some() {
                    // Same one-shot retry for claim password verification.
                    self.claim_attempts = 1;
                    self.claim_retry_needed = true;
                    ui.set_passphrase_hint(SharedString::from(
                        "No reply yet — retrying password check…",
                    ));
                    println!("admin: claim verify no reply — scheduling one retry");
                } else {
                    self.claim_verify = None;
                    self.session = None;
                    self.claim_outcome = Some(ClaimOutcome::Failed(
                        "No reply — check radio range / clock sync, then try again",
                    ));
                }
            }
            Pending::Status | Pending::Neighbours | Pending::Acl | Pending::CliOther => {
                // Fail or retry this step only; never wedge the whole section queue.
                let mut retry_step = None;
                if let Some(job) = self.active_job.as_mut() {
                    if let Some(step) = job.steps.pop_front() {
                        if !step.is_mutating() && step.attempts == 0 {
                            let mut s = step;
                            s.attempts = 1;
                            retry_step = Some(s);
                        }
                    }
                }
                if let Some(step) = retry_step {
                    if let Some(s) = self.session.as_mut() {
                        if s.has_out_path {
                            s.route_stale = true;
                            println!("admin: Direct path timed out — retrying via Flood");
                        }
                    }
                    if let Some(job) = self.active_job.as_mut() {
                        job.steps.push_front(step);
                    }
                    ui.set_admin_section_status(SharedString::from("No reply — retrying via Flood…"));
                } else {
                    ui.set_admin_section_status(SharedString::from("No reply from repeater"));
                    show_toast(ui, "warn", "Admin", "No reply — section step skipped");
                    if active.screen == SCREEN_TERMINAL {
                        self.terminal_out
                            .push(String::from("No reply from repeater (command timed out)."));
                    }
                }
                if self.active_job.as_ref().is_some_and(|j| j.steps.is_empty()) {
                    self.active_job = None;
                }
                ui.set_admin_refresh_busy(self.active_job.is_some() || !self.jobs.is_empty());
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
        self.claim_attempts = 0;
        self.tx_claim_login(k, pk, &password)?;
        self.claim_verify = Some(ClaimVerify { pubkey: pk, password });
        self.claim_outcome = None;
        Ok(())
    }

    /// Re-sends the claim login after a no-reply timeout (one automatic retry).
    fn resend_claim_verify<const N: usize>(&mut self, k: &mut Link<N>) {
        let Some(cv) = self
            .claim_verify
            .as_ref()
            .map(|c| (c.pubkey, c.password.clone()))
        else {
            return;
        };
        if let Err(e) = self.tx_claim_login(k, cv.0, &cv.1) {
            self.claim_verify = None;
            self.session = None;
            self.claim_outcome = Some(ClaimOutcome::Failed(e));
        }
    }

    /// TXs the AnonReq login for a claim check and arms the ClaimVerify pending.
    fn tx_claim_login<const N: usize>(
        &mut self,
        k: &mut Link<N>,
        pk: [u8; 32],
        password: &str,
    ) -> Result<(), &'static str> {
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
            password: String::from(password),
        };
        let payload = login_payload(k.identity, &pk, &secret, &plain);
        let pkt = Packet::new(RouteType::Flood, PayloadType::AnonReq, payload);
        tx_packet(k, &pkt)?;
        self.last_tx = Some(Instant::now());
        self.selected = Some(pk);
        self.session_gen = self.session_gen.wrapping_add(1);
        self.session = Some(AdminSession {
            peer_pubkey: pk,
            shared_secret: secret,
            permissions: 0,
            firmware_ver_level: 0,
            last_ok_at: None,
            logged_in: false,
            is_admin: false,
            out_path: Vec::new(),
            out_path_hash_size: 1,
            has_out_path: false,
            route_stale: false,
        });
        self.pending = Some(ActiveReq {
            kind: Pending::ClaimVerify,
            at: Instant::now(),
            screen: 1,
            cmd: String::new(),
            request_ts: ts,
            session_gen: self.session_gen,
        });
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
                self.session_gen = self.session_gen.wrapping_add(1);
                self.session = Some(AdminSession {
                    peer_pubkey: pk,
                    shared_secret: secret,
                    permissions: 0,
                    firmware_ver_level: 0,
                    last_ok_at: None,
                    logged_in: false,
                    is_admin: false,
                    out_path: Vec::new(),
                    out_path_hash_size: 1,
                    has_out_path: false,
                    route_stale: false,
                });
                self.pending = Some(ActiveReq {
                    kind: Pending::Login,
                    at: Instant::now(),
                    screen: 1,
                    cmd: String::new(),
                    request_ts: ts,
                    session_gen: self.session_gen,
                });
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
        // On-demand only, and cached: opening a section binds prior fetched state.
        // It must not clear models, drafts, or queued jobs.
        if screen == SCREEN_DEVICE && k.ui.get_admin_device_text().is_empty() {
            k.ui.set_admin_device_text(SharedString::from(
                device_local_blurb(self.selected.as_ref(), heard, k.our_loc, k.ui.get_distance_miles())
                    .as_str(),
            ));
        }
        if screen == SCREEN_PATH_HASH && k.ui.get_admin_path_text().is_empty() {
            k.ui.set_admin_path_text(SharedString::from(
                "Tap Refresh for path.hash.mode and regions.",
            ));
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

    fn enqueue_job(&mut self, screen: i32, steps: Vec<JobStep>) {
        if steps.is_empty() {
            return;
        }
        let total = steps.len();
        self.jobs.push_back(AdminJob { screen, steps: steps.into(), total });
    }

    /// True when a job for `screen` is already running or queued (Refresh coalescing).
    fn job_pending_for(&self, screen: i32) -> bool {
        self.active_job.as_ref().is_some_and(|j| j.screen == screen)
            || self.jobs.iter().any(|j| j.screen == screen)
    }

    #[inline(never)]
    fn fetch<const N: usize>(&mut self, k: &mut Link<N>, screen: i32, _quiet: bool) {
        // Coalesce: a second Refresh tap while this section is already being
        // fetched would otherwise queue a duplicate job behind the first,
        // making the section look hung when the stale job finally runs.
        if self.job_pending_for(screen) {
            k.ui.set_admin_section_status(SharedString::from("Already refreshing…"));
            return;
        }
        k.ui.set_admin_section_status(SharedString::from("Refreshing…"));
        let cli = |c: &str| JobStep::cli(c);
        match screen {
            SCREEN_STATUS => self.enqueue_job(screen, alloc::vec![
                JobStep::binary(BinaryKind::Status),
                cli("clock"),
                cli("ver"),
            ]),
            SCREEN_NEIGHBOURS => {
                self.neighbour_accum.clear();
                self.enqueue_job(screen, alloc::vec![JobStep::binary(BinaryKind::Neighbours(0))]);
            }
            SCREEN_ACL => self.enqueue_job(screen, alloc::vec![JobStep::binary(BinaryKind::Acl)]),
            SCREEN_RADIO => self.enqueue_job(screen, alloc::vec![cli("get radio"), cli("get tx"), cli("get repeat")]),
            SCREEN_DEVICE => self.enqueue_job(screen, alloc::vec![cli("get name"), cli("get owner.info")]),
            SCREEN_POSITION => {
                self.fetched_lat_e6 = None;
                self.fetched_lon_e6 = None;
                self.position_outcome_sent = false;
                self.enqueue_job(screen, alloc::vec![cli("get lat"), cli("get lon")]);
            }
            SCREEN_PATH_HASH => self.enqueue_job(screen, alloc::vec![
                cli("get path.hash.mode"),
                cli("region"),
                cli("region home"),
            ]),
            SCREEN_SECURITY => self.enqueue_job(screen, alloc::vec![cli("get guest.password")]),
            SCREEN_MAINT => self.enqueue_job(screen, alloc::vec![
                cli("clock"),
                cli("ver"),
                cli("get flood.advert.interval"),
                cli("get advert.interval"),
            ]),
            _ => {}
        }
    }

    /// Scheduler: one outstanding request, silent TX-gap handling.
    pub fn tick_jobs<const N: usize>(&mut self, k: &mut Link<N>) {
        if self.pending.is_some() {
            return;
        }
        if self.active_job.is_none() {
            self.active_job = self.jobs.pop_front();
        }
        let Some(step) = self.active_job.as_ref().and_then(|j| j.steps.front().cloned()) else {
            if self.active_job.is_some() {
                self.active_job = None;
            }
            k.ui.set_admin_refresh_busy(false);
            return;
        };
        if self.last_tx.is_some_and(|t| t.elapsed() < TX_GAP) {
            return;
        }
        let Some(ts) = self.gate(k, true) else {
            k.ui.set_admin_section_status(SharedString::from("Clock not synced yet"));
            return;
        };
        let screen = self.active_job.as_ref().map(|j| j.screen).unwrap_or(0);
        let (kind, sent) = if let Some(binary) = step.binary {
            let req = match binary {
                BinaryKind::Status => NodeReqPlain::get_status(ts),
                BinaryKind::Neighbours(off) => NodeReqPlain::get_neighbours(ts, NEIGHBOUR_PAGE, off),
                BinaryKind::Acl => NodeReqPlain::get_acl(ts),
            };
            let kind = match binary {
                BinaryKind::Status => Pending::Status,
                BinaryKind::Neighbours(_) => Pending::Neighbours,
                BinaryKind::Acl => Pending::Acl,
            };
            (kind, self.send_req(k, req))
        } else if step.cmd.starts_with("get ") || step.cmd == "clock" || step.cmd == "ver" || step.cmd == "region" || step.cmd.starts_with("region ") {
            (Pending::CliOther, self.send_txt(k, &CliTextMsg::cli_command(ts, &step.cmd)))
        } else {
            (Pending::CliOther, self.send_txt(k, &CliTextMsg::cli_command(ts, &step.cmd)))
        };
        match sent {
            Ok(()) => {
                self.last_tx = Some(Instant::now());
                if step.no_reply {
                    // Nothing will answer (e.g. `reboot`): complete the step
                    // now, drop the (about to die) session, and report.
                    if let Some(job) = self.active_job.as_mut() {
                        job.steps.pop_front();
                        if job.steps.is_empty() {
                            self.active_job = None;
                        }
                    }
                    if step.cmd == "reboot" {
                        self.session = None;
                    }
                    if screen == SCREEN_TERMINAL {
                        self.terminal_out.push(String::from(
                            "Reboot sent — no reply expected; reconnect shortly.",
                        ));
                    }
                    k.ui.set_admin_refresh_busy(
                        self.active_job.is_some() || !self.jobs.is_empty(),
                    );
                    return;
                }
                self.pending = Some(ActiveReq {
                    kind,
                    at: Instant::now(),
                    screen,
                    cmd: step.cmd.clone(),
                    request_ts: ts,
                    session_gen: self.session_gen,
                });
                k.ui.set_admin_refresh_busy(true);
                // Per-step progress (counts only — never echoes command text,
                // so password steps stay secret).
                if let Some(job) = self.active_job.as_ref() {
                    let idx = (job.total + 1).saturating_sub(job.steps.len()).min(job.total.max(1));
                    k.ui.set_admin_section_status(SharedString::from(
                        format!("Working… step {idx}/{}", job.total.max(1)).as_str(),
                    ));
                }
            }
            Err(e) => {
                show_toast(k.ui, "error", "Admin", e);
                if let Some(job) = self.active_job.as_mut() {
                    job.steps.pop_front();
                }
            }
        }
    }

    /// Queues one Terminal command. `status`/`stats`/`neighbors` have no CLI
    /// text form on a MeshCore repeater (they are binary Req payloads — the
    /// repeater answers the text forms with "Unknown command"), so they map
    /// to binary steps; `reboot` is fire-and-forget.
    fn enqueue_terminal(&mut self, cmd: &str) {
        match cmd.to_ascii_lowercase().as_str() {
            "status" | "stats" => {
                self.enqueue_job(SCREEN_TERMINAL, alloc::vec![JobStep::binary(BinaryKind::Status)]);
            }
            "neighbors" | "neighbours" => {
                self.neighbour_accum.clear();
                self.enqueue_job(
                    SCREEN_TERMINAL,
                    alloc::vec![JobStep::binary(BinaryKind::Neighbours(0))],
                );
            }
            "reboot" => {
                self.enqueue_job(SCREEN_TERMINAL, alloc::vec![JobStep::cli_no_reply("reboot")]);
            }
            _ => {
                self.enqueue_job(SCREEN_TERMINAL, alloc::vec![JobStep::cli(cmd)]);
            }
        }
    }

    /// Terminal app entry point: run one raw CLI command on a claimed device.
    ///
    /// Uses the cached (saved) admin password: when no live admin session for
    /// `pk` exists, this logs in first and runs the command once Login-OK
    /// arrives. All feedback lands in `terminal_out` for the Terminal screen —
    /// previously the Terminal had no firmware handler at all, so commands
    /// silently did nothing (and never logged in).
    #[inline(never)]
    pub fn terminal_command<const N: usize>(&mut self, k: &mut Link<N>, pk: [u8; 32], cmd: &str) {
        let cmd = cmd.trim();
        if cmd.is_empty() || cmd.len() > MAX_CLI_LEN || cmd.chars().any(|c| c.is_control()) {
            self.terminal_out.push(String::from("Invalid command."));
            return;
        }
        if is_blocked_cli(cmd) {
            self.terminal_out
                .push(String::from("That command is blocked here — use the Admin app screens."));
            return;
        }
        self.selected = Some(pk);
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.peer_pubkey == pk && s.logged_in && s.is_admin)
        {
            self.enqueue_terminal(cmd);
            return;
        }
        if self.password(&pk).is_none() {
            self.terminal_out.push(String::from(
                "No saved admin password for this device — claim it first (Discover → Device Info → Claim).",
            ));
            return;
        }
        if self.pending.is_some() || self.claim_verify.is_some() {
            self.terminal_out
                .push(String::from("Busy — wait for the current request to finish."));
            return;
        }
        self.terminal_out
            .push(String::from("Logging in with saved admin password…"));
        self.terminal_wait = Some(String::from(cmd));
        self.login_attempts = 0;
        self.login_saved = true;
        self.connect(k, true);
        if self.pending.is_none() && self.terminal_wait.is_some() {
            // Login could not even start (TX gate: clock not synced / too fast).
            self.terminal_wait = None;
            self.terminal_out.push(String::from(
                "Could not start login — wait for a GPS clock sync and try again.",
            ));
        }
    }

    #[inline(never)]
    fn send_cli<const N: usize>(&mut self, k: &mut Link<N>, kind: CliKind, cmd: &str) {
        let cmd = cmd.trim();
        if cmd.is_empty() || cmd.len() > MAX_CLI_LEN || cmd.chars().any(|c| c.is_control()) {
            show_toast(k.ui, "warn", "Admin", "Invalid command");
            return;
        }
        if is_blocked_cli(cmd) {
            show_toast(k.ui, "warn", "Admin", "Use the guided Security/Device screens for that");
            return;
        }
        if !self.session.as_ref().is_some_and(|s| s.logged_in && s.is_admin) {
            show_toast(k.ui, "warn", "Admin", "Admin login required");
            return;
        }
        if kind == CliKind::Reboot {
            let Some(ts) = self.gate(k, false) else { return };
            match self.send_txt(k, &CliTextMsg::cli_command(ts, "reboot")) {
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
        let screen = k.ui.get_admin_screen();
        let mut steps = alloc::vec![JobStep::cli(cmd)];
        steps.extend(verify_steps_for(cmd));
        self.enqueue_job(screen, steps);
    }

    fn finish_step(&mut self, ui: &MetisMeshWindow) {
        self.pending = None;
        if let Some(job) = self.active_job.as_mut() {
            job.steps.pop_front();
            if job.steps.is_empty() {
                self.active_job = None;
            }
        }
        if let Some(s) = self.session.as_mut() {
            s.last_ok_at = Some(Instant::now());
        }
        ui.set_admin_refresh_busy(self.pending.is_some() || self.active_job.is_some() || !self.jobs.is_empty());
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
            if s.has_out_path && !s.route_stale {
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
                        s.route_stale = false;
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
        let Some(active) = self.pending.as_ref() else { return };
        if active.session_gen != self.session_gen {
            return;
        }
        let pend = active.kind;
        let request_ts = active.request_ts;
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
                    } else if self.login_is_password_verify {
                        self.login_is_password_verify = false;
                        ui.set_admin_password_verify_failed(true);
                        show_toast(ui, "warn", "Admin", "Password changed but re-login was rejected");
                    } else {
                        ui.set_admin_session_status(SharedString::from("Login rejected"));
                        show_toast(ui, "error", "Admin", "Login rejected");
                        if self.terminal_wait.take().is_some() {
                            self.terminal_out.push(String::from(
                                "Login rejected — the saved password is not accepted as admin. Re-claim from Device Info.",
                            ));
                        }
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
                        s.firmware_ver_level = ok.firmware_ver_level;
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
                let was_pw_verify = self.login_is_password_verify;
                self.login_is_password_verify = false;
                if let Some(s) = self.session.as_mut() {
                    s.logged_in = true;
                    s.is_admin = ok.is_admin;
                    s.permissions = ok.permissions;
                    s.firmware_ver_level = ok.firmware_ver_level;
                    s.last_ok_at = Some(Instant::now());
                }
                ui.set_admin_session_connected(true);
                ui.set_admin_session_admin(ok.is_admin);
                if was_pw_verify && ok.is_admin {
                    if let (Some(pk), Some(pw)) = (self.selected, self.pending_admin_password.take()) {
                        self.outcomes.push(AdminOutcome::AdminPasswordChanged { pubkey: pk, new_password: pw });
                    }
                    ui.set_admin_password_verify_failed(false);
                    ui.set_admin_session_status(SharedString::from("Logged in · admin (new password)"));
                    show_toast(ui, "success", "Admin", "New admin password verified and saved");
                    return;
                }
                // A Terminal command was waiting on this login: run it now
                // (admin only) and leave the Admin app's screen state alone.
                if let Some(cmd) = self.terminal_wait.take() {
                    if ok.is_admin {
                        self.terminal_out.push(String::from("Logged in · admin"));
                        self.enqueue_terminal(cmd.as_str());
                    } else {
                        self.terminal_out.push(String::from(
                            "Saved password is guest-only — admin commands need the admin password. Re-claim from Device Info.",
                        ));
                    }
                    return;
                }
                ui.set_admin_session_status(SharedString::from(if ok.is_admin {
                    "Logged in · admin"
                } else {
                    "Logged in · guest"
                }));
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
            Pending::Status | Pending::Neighbours | Pending::Acl => {
                let Some(resp) = NodeRespPlain::decode(body) else {
                    ui.set_admin_section_status(SharedString::from("Bad reply from repeater"));
                    self.finish_step(ui);
                    return;
                };
                if resp.echo_timestamp != request_ts {
                    return; // stale reply for an older request
                }
                match pend {
                    Pending::Status => {
                        let Some(stats) = resp.as_stats() else {
                            ui.set_admin_section_status(SharedString::from("Bad status reply"));
                            self.finish_step(ui);
                            return;
                        };
                        ui.set_admin_status_text(SharedString::from(status_text(&stats).as_str()));
                        if active.screen == SCREEN_TERMINAL {
                            self.terminal_out.push(status_text(&stats));
                        }
                        self.finish_step(ui);
                    }
                    Pending::Neighbours => {
                        let total = if resp.body.len() >= 2 {
                            usize::from(u16::from_le_bytes([resp.body[0], resp.body[1]]))
                        } else {
                            0
                        };
                        let rows = neighbour_rows(&resp.body, heard);
                        let got = rows.len();
                        if active.screen == SCREEN_TERMINAL {
                            // Terminal prints the first page verbatim; no paging.
                            if got == 0 {
                                self.terminal_out.push(String::from("No neighbours heard."));
                            }
                            for r in rows.iter().take(8) {
                                self.terminal_out
                                    .push(format!("{} · {}", r.name, r.detail));
                            }
                            self.finish_step(ui);
                            return;
                        }
                        self.neighbour_accum.extend(rows);
                        ui.set_admin_neighbors(ModelRc::new(VecModel::from(self.neighbour_accum.clone())));
                        if total > self.neighbour_accum.len() && got > 0 {
                            let off = self.neighbour_accum.len() as u16;
                            if let Some(job) = self.active_job.as_mut() {
                                job.steps.push_back(JobStep::binary(BinaryKind::Neighbours(off)));
                            }
                        }
                        self.finish_step(ui);
                    }
                    _ => {
                        let can_admin = self.session.as_ref().is_some_and(|s| s.is_admin);
                        let rows = acl_rows(&resp.body, heard, identity, peer, can_admin);
                        ui.set_admin_acl_entries(ModelRc::new(VecModel::from(rows)));
                        self.finish_step(ui);
                    }
                }
            }
            Pending::CliOther => {}
        }
    }

    #[inline(never)]
    fn on_text(&mut self, ui: &MetisMeshWindow, body: &[u8], heard: &mut Heard) {
        let Some(active) = self.pending.as_ref() else { return };
        if active.kind != Pending::CliOther {
            return;
        }
        if active.session_gen != self.session_gen {
            return;
        }
        let cmd = active.cmd.clone();
        let screen = active.screen;
        let Some(msg) = CliTextMsg::decode(body) else { return };
        if msg.txt_type != TXT_TYPE_CLI_DATA {
            return;
        }
        let raw = msg.message.trim_end_matches('\0').trim();

        // A reply can reach us twice (Direct + a re-flooded copy seconds later).
        // The first copy completes its step; an exact repeat landing on the NEXT
        // step would be mistaken for that step's answer (e.g. the owner field
        // filled with the repeater name). Drop repeats of a just-answered `get …`
        // while a different step is outstanding; keep waiting for the real reply.
        if !raw.is_empty()
            && raw == self.last_cli_raw
            && cmd != self.last_cli_cmd
            && self.last_cli_cmd.starts_with("get ")
            && self.last_cli_at.is_some_and(|t| t.elapsed() < Duration::from_secs(20))
        {
            println!("admin: duplicate CLI reply copy ignored (active step '{cmd}')");
            return;
        }

        // Admin password: never render or log the echoed secret.
        if cmd.starts_with("password ") {
            if is_admin_password_changed_reply(raw) {
                ui.set_admin_section_status(SharedString::from("Password changed — verifying new login…"));
                self.password_relogin_needed = true;
            } else {
                ui.set_admin_section_status(SharedString::from("Password change failed"));
                self.pending_admin_password = None;
                show_toast(ui, "error", "Admin", "Password change failed");
            }
            self.finish_step(ui);
            return;
        }

        self.last_cli_raw = String::from(raw);
        self.last_cli_cmd = cmd.clone();
        self.last_cli_at = Some(Instant::now());

        // Terminal jobs show the repeater's raw CLI output verbatim.
        if screen == SCREEN_TERMINAL {
            self.terminal_out.push(String::from(raw));
            self.finish_step(ui);
            return;
        }

        let value = match cli_reply_value(raw) {
            Ok(v) => v,
            Err(e) => {
                ui.set_admin_section_status(SharedString::from(e.as_str()));
                show_toast(ui, "error", "Repeater", e.as_str());
                self.finish_step(ui);
                return;
            }
        };

        match cmd.as_str() {
            "get name" => {
                let name = value.trim();
                if !name.is_empty() {
                    ui.set_admin_target_name(SharedString::from(name));
                    ui.set_admin_name_draft(SharedString::from(name));
                    if let Some(pk) = self.selected {
                        if !apply_contact_name(heard, &pk, name) {
                            println!(
                                "admin: get name '{name}' — no heard contact matches {:02x}{:02x}{:02x}{:02x}… (outcome will create it)",
                                pk[0], pk[1], pk[2], pk[3]
                            );
                        }
                        sync_claimed_list(ui, heard, &self.claims);
                        self.outcomes.push(AdminOutcome::ContactNameLearned {
                            pubkey: pk,
                            name: String::from(name),
                        });
                    }
                }
                append_text(ui.get_admin_device_text(), &format!("get name → {name}"), |s| ui.set_admin_device_text(s));
            }
            "get owner.info" => {
                ui.set_admin_owner_draft(SharedString::from(value.as_str()));
                append_text(ui.get_admin_device_text(), &format!("get owner.info → {value}"), |s| ui.set_admin_device_text(s));
            }
            "get lat" | "get lon" => {
                if let Some(v) = parse_cli_f32(raw) {
                    let e6 = (v * 1_000_000.0) as i32;
                    if cmd == "get lat" {
                        ui.set_admin_lat_draft(SharedString::from(format!("{v:.5}").as_str()));
                        self.fetched_lat_e6 = Some(e6);
                    } else {
                        ui.set_admin_lon_draft(SharedString::from(format!("{v:.5}").as_str()));
                        self.fetched_lon_e6 = Some(e6);
                    }
                    if let (Some(pk), Some(la), Some(lo)) =
                        (self.selected, self.fetched_lat_e6, self.fetched_lon_e6)
                    {
                        if !self.position_outcome_sent {
                            self.position_outcome_sent = true;
                            self.outcomes.push(AdminOutcome::ContactPositionLearned {
                                pubkey: pk,
                                lat_e6: la,
                                lon_e6: lo,
                            });
                        }
                    }
                }
            }
            "get radio" => {
                if let Some(r) = parse_cli_radio(raw) {
                    ui.set_admin_radio_freq_draft(SharedString::from(format!("{:.3}", r.freq_mhz).trim_end_matches('0').trim_end_matches('.')));
                    ui.set_admin_radio_bw_draft(SharedString::from(format!("{:.1}", r.bw_khz).trim_end_matches('0').trim_end_matches('.')));
                    ui.set_admin_radio_sf_draft(SharedString::from(format!("{}", r.sf).as_str()));
                    ui.set_admin_radio_cr_draft(SharedString::from(format!("{}", r.cr).as_str()));
                    ui.set_admin_radio_text(SharedString::from(
                        format!("{:.3} MHz · {:.1} kHz · SF{} · CR{}", r.freq_mhz, r.bw_khz, r.sf, r.cr).as_str(),
                    ));
                } else {
                    ui.set_admin_radio_text(SharedString::from(value.as_str()));
                }
            }
            "get tx" => {
                if let Some(v) = parse_cli_i32(raw) {
                    ui.set_admin_radio_tx_draft(SharedString::from(format!("{v}").as_str()));
                }
            }
            "get repeat" => {
                if let Some(on) = parse_cli_on_off(raw) {
                    ui.set_admin_radio_repeat_on(on);
                }
            }
            "get path.hash.mode" => {
                if let Some(mode) = parse_cli_path_hash_mode(raw) {
                    ui.set_admin_path_hash_mode(i32::from(mode));
                    ui.set_admin_path_text(SharedString::from(
                        format!("path.hash.mode → {} ({}-byte advert hashes)", mode, mode + 1).as_str(),
                    ));
                }
            }
            "region" => {
                let regions = parse_cli_region_tree(raw);
                let rows: Vec<AdminRegion> = regions
                    .iter()
                    .map(|r| AdminRegion {
                        name: SharedString::from(r.name.as_str()),
                        detail: SharedString::from(
                            format!(
                                "{}{}{}",
                                "  ".repeat(r.depth),
                                if r.is_home { "home " } else { "" },
                                if r.flood_allowed { "F" } else { "" }
                            )
                            .as_str(),
                        ),
                    })
                    .collect();
                ui.set_admin_regions(ModelRc::new(VecModel::from(rows)));
                ui.set_admin_region_text(SharedString::from(value.as_str()));
            }
            "region home" => {
                if let Some(home) = parse_cli_region_home(raw) {
                    ui.set_admin_region_home(SharedString::from(home.as_str()));
                }
                append_text(ui.get_admin_region_text(), &format!("region home → {value}"), |s| ui.set_admin_region_text(s));
            }
            "clock" => {
                append_text(ui.get_admin_maint_text(), &format!("Clock: {value}"), |s| ui.set_admin_maint_text(s));
                ui.set_admin_section_status(SharedString::from(format!("Remote clock: {value}").as_str()));
            }
            "ver" => {
                ui.set_admin_fw_version(SharedString::from(value.as_str()));
                append_text(ui.get_admin_maint_text(), &format!("Version: {value}"), |s| ui.set_admin_maint_text(s));
            }
            "get flood.advert.interval" => {
                ui.set_admin_flood_interval_draft(SharedString::from(value.trim()));
            }
            "get advert.interval" => {
                ui.set_admin_zero_interval_draft(SharedString::from(value.trim()));
            }
            "get guest.password" => {
                ui.set_admin_guest_password_draft(SharedString::from(value.trim()));
            }
            _ => {
                if cmd.starts_with("set radio") {
                    ui.set_admin_radio_reboot_needed(true);
                    ui.set_admin_section_status(SharedString::from("Radio saved — reboot repeater to apply"));
                }
                if cmd.starts_with("set name ") {
                    let name = cmd.trim_start_matches("set name ").trim();
                    ui.set_admin_name_draft(SharedString::from(name));
                    ui.set_admin_target_name(SharedString::from(name));
                }
                // Route the acknowledgement to the section that issued it.
                match screen {
                    SCREEN_RADIO => append_text(ui.get_admin_radio_text(), &format!("{cmd} → {value}"), |s| ui.set_admin_radio_text(s)),
                    SCREEN_DEVICE => append_text(ui.get_admin_device_text(), &format!("{cmd} → {value}"), |s| ui.set_admin_device_text(s)),
                    SCREEN_PATH_HASH => {
                        if cmd.starts_with("region") {
                            append_text(ui.get_admin_region_text(), &format!("{cmd} → {value}"), |s| ui.set_admin_region_text(s))
                        } else {
                            append_text(ui.get_admin_path_text(), &format!("{cmd} → {value}"), |s| ui.set_admin_path_text(s))
                        }
                    }
                    SCREEN_POSITION => {
                        ui.set_admin_section_status(SharedString::from(format!("{cmd} → {value}").as_str()))
                    }
                    SCREEN_MAINT => append_text(ui.get_admin_maint_text(), &format!("{cmd} → {value}"), |s| ui.set_admin_maint_text(s)),
                    SCREEN_SECURITY => {
                        ui.set_admin_section_status(SharedString::from("Saved on repeater"))
                    }
                    _ => {
                        ui.set_admin_section_status(SharedString::from(value.as_str()));
                    }
                }
            }
        }
        self.finish_step(ui);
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
        self.queue_apply_position(k.ui, &lat_s, &lon_s);
        k.ui.set_admin_screen(SCREEN_POSITION);
    }

    fn queue_apply_position(&mut self, ui: &MetisMeshWindow, lat_s: &str, lon_s: &str) {
        let (Ok(lat), Ok(lon)) = (lat_s.trim().parse::<f32>(), lon_s.trim().parse::<f32>()) else {
            show_toast(ui, "warn", "Admin", "Enter valid latitude/longitude");
            return;
        };
        if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
            show_toast(ui, "warn", "Admin", "Position out of range");
            return;
        }
        self.fetched_lat_e6 = None;
        self.fetched_lon_e6 = None;
        self.position_outcome_sent = false;
        self.enqueue_job(SCREEN_POSITION, alloc::vec![
            JobStep::cli(format!("set lat {lat:.5}")),
            JobStep::cli(format!("set lon {lon:.5}")),
            JobStep::cli("get lat"),
            JobStep::cli("get lon"),
        ]);
    }

    fn queue_apply_radio(&mut self, ui: &MetisMeshWindow, r: &RadioApply) {
        let (Ok(freq), Ok(bw), Ok(sf), Ok(cr), Ok(tx)) = (
            r.freq.trim().parse::<f32>(),
            r.bw.trim().parse::<f32>(),
            r.sf.trim().parse::<u8>(),
            r.cr.trim().parse::<u8>(),
            r.tx.trim().parse::<i32>(),
        ) else {
            show_toast(ui, "warn", "Admin", "Check radio values");
            return;
        };
        if !(150.0..=2500.0).contains(&freq)
            || !(7.0..=500.0).contains(&bw)
            || !(5..=12).contains(&sf)
            || !(5..=8).contains(&cr)
            || !(-9..=22).contains(&tx)
        {
            show_toast(ui, "warn", "Admin", "Radio value out of range");
            return;
        }
        self.enqueue_job(SCREEN_RADIO, alloc::vec![
            JobStep::cli(format!("set radio {freq:.3},{bw:.1},{sf},{cr}")),
            JobStep::cli(format!("set tx {tx}")),
            JobStep::cli(if r.repeat { "set repeat on" } else { "set repeat off" }),
            JobStep::cli("get tx"),
            JobStep::cli("get repeat"),
        ]);
    }

    fn apply_preset(&mut self, ui: &MetisMeshWindow, name: &str) {
        let Some(p) = community_presets().into_iter().find(|p| p.name == name) else {
            show_toast(ui, "warn", "Admin", "Unknown preset");
            return;
        };
        ui.set_admin_radio_freq_draft(SharedString::from(p.freq_mhz));
        ui.set_admin_radio_bw_draft(SharedString::from(p.bw_khz));
        ui.set_admin_radio_sf_draft(SharedString::from(p.sf_val));
        ui.set_admin_radio_cr_draft(SharedString::from(p.cr_val));
        ui.set_admin_radio_tx_draft(SharedString::from(p.tx_dbm_str));
        ui.set_admin_section_status(SharedString::from("Preset loaded — tap Apply Radio"));
    }

    fn queue_password_change(&mut self, ui: &MetisMeshWindow, is_admin: bool, pw: String) {
        if pw.is_empty() || pw.len() > 15 || pw.chars().any(|c| c.is_control()) {
            show_toast(ui, "warn", "Admin", "Password must be 1-15 characters");
            return;
        }
        if !self.session.as_ref().is_some_and(|s| s.logged_in && s.is_admin) {
            show_toast(ui, "warn", "Admin", "Admin login required");
            return;
        }
        if is_admin {
            self.pending_admin_password = Some(pw.clone());
            ui.set_admin_password_verify_failed(false);
            self.enqueue_job(SCREEN_SECURITY, alloc::vec![JobStep::cli(format!("password {pw}"))]);
        } else {
            self.enqueue_job(SCREEN_SECURITY, alloc::vec![
                JobStep::cli(format!("set guest.password {pw}")),
                JobStep::cli("get guest.password"),
            ]);
        }
    }

    fn start_password_relogin<const N: usize>(&mut self, k: &mut Link<N>) {
        let (Some(pk), Some(pw)) = (self.selected, self.pending_admin_password.clone()) else {
            return;
        };
        if self.last_tx.is_some_and(|t| t.elapsed() < TX_GAP) {
            self.password_relogin_needed = true;
            return;
        }
        let Some(ts) = self.gate(k, true) else {
            k.ui.set_admin_password_verify_failed(true);
            return;
        };
        let secret = match shared_secret(k.identity, &pk) {
            Some(s) => s,
            None => {
                k.ui.set_admin_password_verify_failed(true);
                return;
            }
        };
        let plain = AnonLoginPlain { timestamp: ts, password: pw };
        let payload = login_payload(k.identity, &pk, &secret, &plain);
        let pkt = Packet::new(RouteType::Flood, PayloadType::AnonReq, payload);
        match tx_packet(k, &pkt) {
            Ok(()) => {
                self.last_tx = Some(Instant::now());
                self.session_gen = self.session_gen.wrapping_add(1);
                // Preserve learned route across the re-login.
                let old = self.session.take();
                self.session = Some(AdminSession {
                    peer_pubkey: pk,
                    shared_secret: secret,
                    permissions: 0,
                    firmware_ver_level: old.as_ref().map(|s| s.firmware_ver_level).unwrap_or(0),
                    last_ok_at: None,
                    logged_in: false,
                    is_admin: false,
                    out_path: old.as_ref().map(|s| s.out_path.clone()).unwrap_or_default(),
                    out_path_hash_size: old.as_ref().map(|s| s.out_path_hash_size).unwrap_or(1),
                    has_out_path: old.as_ref().is_some_and(|s| s.has_out_path),
                    route_stale: old.as_ref().is_some_and(|s| s.route_stale),
                });
                self.login_is_password_verify = true;
                self.pending = Some(ActiveReq {
                    kind: Pending::Login,
                    at: Instant::now(),
                    screen: SCREEN_SECURITY,
                    cmd: String::new(),
                    request_ts: ts,
                    session_gen: self.session_gen,
                });
            }
            Err(e) => {
                k.ui.set_admin_password_verify_failed(true);
                show_toast(k.ui, "error", "Admin", e);
            }
        }
    }

    fn set_path_mode(&mut self, ui: &MetisMeshWindow, want_direct: bool) {
        let Some(s) = self.session.as_mut() else {
            show_toast(ui, "warn", "Admin", "Connect first");
            return;
        };
        if want_direct {
            if s.has_out_path {
                s.route_stale = false;
                show_toast(ui, "success", "Admin", "Using learned Direct path");
            } else {
                show_toast(ui, "warn", "Admin", "No learned path yet — refresh first");
                return;
            }
        } else {
            s.route_stale = true;
            show_toast(ui, "info", "Admin", "Using Flood");
        }
        let route = if s.has_out_path && !s.route_stale {
            if s.out_path.is_empty() {
                String::from("Direct (0 hop)")
            } else {
                format!("Direct {} B path", s.out_path.len())
            }
        } else {
            String::from("Flood")
        };
        ui.set_admin_path_text(SharedString::from(
            format!("Route: {route}\nTap Refresh for path.hash.mode and regions.").as_str(),
        ));
    }

}

fn append_text(prev: SharedString, line: &str, set: impl FnOnce(SharedString)) {
    let merged = if prev.is_empty() {
        String::from(line)
    } else {
        format!("{prev}\n{line}")
    };
    set(SharedString::from(merged.as_str()));
}

fn is_mutating_cmd(cmd: &str) -> bool {
    let c = cmd.trim();
    c.starts_with("set ")
        || c.starts_with("password ")
        || c.starts_with("setperm")
        || c.starts_with("neighbor.remove")
        || c.starts_with("discover.neighbors")
        || c == "clock sync"
        || c == "advert"
        || c == "advert.zerohop"
        || c == "reboot"
        || (c.starts_with("region ")
            && c != "region home"
            && !c.starts_with("region get"))
}

fn is_blocked_cli(cmd: &str) -> bool {
    let c = cmd.trim().to_ascii_lowercase();
    c.contains("prv.key")
        || c.contains("prv_key")
        || c.starts_with("password")
        || c.contains("guest.password")
        || c.contains("identity")
}

fn verify_steps_for(cmd: &str) -> Vec<JobStep> {
    let c = cmd.trim();
    if c.starts_with("set name ") {
        alloc::vec![JobStep::cli("get name")]
    } else if c.starts_with("set owner.info ") {
        alloc::vec![JobStep::cli("get owner.info")]
    } else if c.starts_with("set lat ") {
        alloc::vec![JobStep::cli("get lat")]
    } else if c.starts_with("set lon ") {
        alloc::vec![JobStep::cli("get lon")]
    } else if c.starts_with("set tx ") {
        alloc::vec![JobStep::cli("get tx")]
    } else if c.starts_with("set repeat ") {
        alloc::vec![JobStep::cli("get repeat")]
    } else if c.starts_with("set path.hash.mode ") {
        alloc::vec![JobStep::cli("get path.hash.mode")]
    } else if c.starts_with("setperm ") {
        alloc::vec![JobStep::binary(BinaryKind::Acl)]
    } else if c.starts_with("neighbor.remove ") {
        alloc::vec![JobStep::binary(BinaryKind::Neighbours(0))]
    } else {
        Vec::new()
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
    if let Err(e) = r.transmit(&wire) {
        println!("admin: LoRa TX failed ({e:?})");
        k.airtime.note_err();
        return Err("LoRa TX failed");
    }
    k.airtime.note_tx(r.config().estimate_airtime_ms(wire.len()));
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
    ui.set_admin_path_text(SharedString::new());
    ui.set_admin_region_text(SharedString::new());
    ui.set_admin_maint_text(SharedString::new());
    ui.set_admin_section_status(SharedString::new());
    ui.set_admin_neighbors(ModelRc::new(VecModel::from(Vec::<AdminNeighbor>::new())));
    ui.set_admin_acl_entries(ModelRc::new(VecModel::from(Vec::<AdminAclEntry>::new())));
    ui.set_admin_regions(ModelRc::new(VecModel::from(Vec::<AdminRegion>::new())));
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
        // Prefer a duplicate/prefix entry that already has a real name over a
        // placeholder first match, so a learned name is never masked.
        let contact = heard
            .iter()
            .filter(|(c, _, _)| {
                !c.deleted && (c.public_key == e.pubkey || c.public_key[..8] == e.pubkey[..8])
            })
            .max_by_key(|(c, _, _)| !c.name.is_empty() && !is_placeholder_name(&c.name));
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
            pubkey_prefix: SharedString::from(bytes_to_hex_upper(&chunk[..8]).as_str()),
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
