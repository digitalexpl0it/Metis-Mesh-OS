//! LoRa RX pump: signal meters, `Packet::decode`, advert / control / admin / group-text
//! handling and the 24 h packet graph (carved from `async fn main`).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use embassy_time::{Duration, Instant};
use esp_hal::rng::Rng;
use esp_hal::rtc_cntl::Rtc;
use esp_println::println;
use metis_mesh_core::audio::Cue;
use metis_mesh_core::gps::{format_time_hm, parse_tz_offset_secs};
use metis_mesh_core::identity::NodeIdentity;
use metis_mesh_core::meshcore::{
    ChannelSecret, DedupCache, GroupMessage, NodeAdvert, NodeRole, Packet, PayloadType, RouteType,
};
use metis_mesh_core::records::{StoredContact, StoredMessage};
use metis_mesh_core::settings::{csv_contains_id, is_blocked_sender};
use metis_mesh_ui::passphrase::{self as passphrase_ui, EntrySlot, Purpose};
use metis_mesh_ui::{ContactItem, MessageItem, MetisMeshWindow, RxHeardEntry};
use slint::{ModelRc, SharedString, VecModel};

use crate::discover::{
    handle_discover_control_rx, sync_discover_to_ui, upsert_discover_entry, DiscoverEntry,
};
use crate::display::EmojiRegistry;
use crate::history::SdAppendCursor;
use crate::loop_time_gps::apply_clock_to_ui;
use crate::radio::{self, AirtimeTracker, RxMeta, Sx1262Radio};
use crate::sd::SdService;
use crate::storage::{ContactStore, InternalFlash, MessageStore};
use crate::contacts::{
    archive_contact_if_enabled, is_placeholder_node_name, pubkey_is_full, stored_contact_to_item,
};
use crate::chat_ui::{
    contains_mention_ci, format_snr_x10, node_role_to_u8, stored_message_to_item,
    sync_public_messages_to_ui,
};
use crate::clock::{
    record_peer_clock_vote, rtc_save_wall_clock, WallClock, MIN_VALID_UNIX,
};
use crate::admin_ui::apply_admin_outcomes;
use crate::{admin, audio, companion_link, show_toast, ExtraChannel, DEFAULT_VISIBLE_MESSAGES};
/// Live heard-node / contact table capacity.
const MAX_HEARD: usize = 128;
/// RAM window per conversation; older bubbles stay in the flash ring only.
const MAX_RAM_MESSAGES: usize = 64;
/// RX Heard Log: tracked sent messages and repeater entries per message.
const MAX_HEARD_LOGS: usize = 32;
/// Contacts heard again are re-persisted at most this often unless their metadata changed.
const CONTACT_RESAVE: Duration = Duration::from_secs(600);

pub(crate) type HeardContacts = Vec<(StoredContact, ContactItem, Option<Instant>)>;

/// What the render loop must do after an RX poll.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RxFlow {
    /// Carry on with the rest of this render-loop iteration.
    Proceed,
    /// Skip the rest of this iteration (blocked #Public sender), matching the original
    /// in-loop `continue`.
    SkipIteration,
}

/// Render-loop state borrowed by the RX pump for one poll.
pub(crate) struct MeshRx<'a, 'sb, 'sa> {
    pub ui: &'a MetisMeshWindow,
    pub identity: &'a NodeIdentity,
    pub rtc: &'a Rtc<'a>,
    pub public_secret: &'a ChannelSecret,
    pub rx_buf: &'a mut [u8],
    pub airtime: &'a mut AirtimeTracker,
    pub dedup: &'a mut DedupCache<64>,
    pub smoothed_rssi_dbm: &'a mut Option<i16>,
    pub smoothed_snr_x10: &'a mut Option<i16>,
    pub rx_flood_total: &'a mut i32,
    pub rx_direct_total: &'a mut i32,
    pub wall_clock: &'a mut WallClock,
    pub pkt_graph_dirty: &'a mut bool,
    pub contacts_dirty: &'a mut bool,
    pub peer_clock_votes: &'a mut Vec<([u8; 32], u32, Instant)>,
    pub heard_nodes: &'a mut Vec<([u8; 32], NodeRole)>,
    pub heard_contacts: &'a mut HeardContacts,
    pub contact_store: &'a mut ContactStore,
    pub msg_store: &'a mut MessageStore,
    pub kv: &'a mut InternalFlash,
    pub rng: &'a mut Rng,
    pub sd: &'a mut Option<SdService<'sb, 'sa>>,
    pub sd_contact_archive: &'a mut SdAppendCursor,
    pub sd_msg_archive: &'a mut SdAppendCursor,
    pub contacts_filter: i32,
    pub contacts_sort: i32,
    pub contacts_search: &'a str,
    pub contacts_page: &'a mut usize,
    pub discover_results: &'a mut Vec<DiscoverEntry>,
    pub discover_scanning: bool,
    pub discover_repeaters_only: bool,
    pub discover_countdown: i32,
    pub discover_scan_tag: u32,
    pub admin: &'a mut admin::AdminState,
    pub claims_dirty: &'a mut bool,
    pub pending_claim_prefix: &'a mut Option<[u8; 8]>,
    pub claim_target: &'a Cell<Option<[u8; 32]>>,
    pub passphrase: &'a EntrySlot,
    pub recent_tx_hashes: &'a [([u8; 8], i32, i32)],
    pub heard_logs: &'a RefCell<Vec<(i32, Vec<RxHeardEntry>)>>,
    pub open_heard_msg_id: &'a Cell<i32>,
    pub public_messages: &'a RefCell<Vec<MessageItem>>,
    pub public_visible_limit: &'a Cell<usize>,
    pub public_unread: &'a Cell<i32>,
    pub mention_unread: &'a Cell<i32>,
    pub extra_channels: &'a RefCell<Vec<ExtraChannel>>,
    pub blocked_senders: &'a RefCell<Vec<String>>,
    pub next_msg_id: &'a Cell<i32>,
    pub emoji_registry: &'a RefCell<EmojiRegistry>,
    pub refresh_public_conv: &'a dyn Fn(&MetisMeshWindow, &str, &str, i32),
    pub packets_heard_total: &'a mut i32,
    pub pkt_day_num: &'a mut Option<i64>,
    pub pkt_slots: &'a mut [u32; 48],
    /// Ephemeral Market packet log (API v2.2).
    pub pkt_log: &'a mut crate::pkt_log::PktLogRing,
}

/// Non-blocking SX1262 RX poll (a single GPIO read when idle) plus full packet handling.
#[inline(never)]
pub(crate) fn pump_rx(radio: &mut Sx1262Radio<'_, '_>, cx: &mut MeshRx<'_, '_, '_>) -> RxFlow {
    match radio.poll_rx(cx.rx_buf) {
        Ok(Some(meta)) => {
            cx.airtime.note_rx(radio.config().estimate_airtime_ms(meta.len));
            let snr_label = cx.update_signal_meters(&meta);
            match Packet::decode(&cx.rx_buf[..meta.len]) {
                Ok(pkt) => {
                    if cx.handle_packet(&pkt, &meta, &snr_label) == RxFlow::SkipIteration {
                        return RxFlow::SkipIteration;
                    }
                }
                Err(e) => println!(
                    "Metis Mesh OS: LoRa RX non-MeshCore frame ({} B, RSSI {} dBm, {e:?})",
                    meta.len, meta.rssi_dbm
                ),
            }
            // Runs after Packet::decode so any clock sync from this packet is already reflected.
            cx.count_packet();
        }
        Ok(None) => {}
        Err(radio::RadioError::CrcError) => {
            cx.airtime.note_err();
            println!("Metis Mesh OS: LoRa RX CRC error (discarded)");
        }
        Err(e) => {
            cx.airtime.note_err();
            println!("Metis Mesh OS: LoRa RX error ({e:?})");
        }
    }
    RxFlow::Proceed
}

impl MeshRx<'_, '_, '_> {
    /// Smooths top-bar RSSI/SNR (75% previous + 25% new) so distant nodes don't make the
    /// signal bars flicker between local and far repeaters. Returns the raw-SNR log label.
    fn update_signal_meters(&mut self, meta: &RxMeta) -> String {
        let disp_rssi = match *self.smoothed_rssi_dbm {
            Some(prev) => (prev * 3 + meta.rssi_dbm) / 4,
            None => meta.rssi_dbm,
        };
        let disp_snr = match *self.smoothed_snr_x10 {
            Some(prev) => (prev * 3 + meta.snr_x10) / 4,
            None => meta.snr_x10,
        };
        *self.smoothed_rssi_dbm = Some(disp_rssi);
        *self.smoothed_snr_x10 = Some(disp_snr);

        self.ui.set_rssi_dbm(i32::from(disp_rssi));
        let snr_whole = disp_snr / 10;
        let snr_frac = (disp_snr % 10).abs();
        let snr_sign = if disp_snr >= 0 { "+" } else { "" };
        let label = format!("{snr_sign}{snr_whole}.{snr_frac}");
        self.ui.set_snr_str(SharedString::from(format!("{label} dB").as_str()));
        // Map SNR (-15..+12 dB) -> 0..100% quality bar and 1..4 signal bars.
        let snr_pct = ((i32::from(disp_snr) + 150) * 100 / 270).clamp(5, 100);
        self.ui.set_snr_pct(snr_pct);
        let bars = if disp_rssi >= -85 {
            4
        } else if disp_rssi >= -100 {
            3
        } else if disp_rssi >= -115 {
            2
        } else {
            1
        };
        self.ui.set_signal_bars(bars);
        label
    }

    fn handle_packet(&mut self, pkt: &Packet, meta: &RxMeta, snr_label: &str) -> RxFlow {
        let is_dup = self.dedup.check_and_insert(pkt.dedup_hash());
        if matches!(pkt.route, RouteType::Flood | RouteType::TransportFlood) {
            *self.rx_flood_total += 1;
        } else {
            *self.rx_direct_total += 1;
        }
        println!(
            "Metis Mesh OS: LoRa RX {:?}/{:?} {} B (RSSI {} dBm, SNR {} dB, hops={}, dup={})",
            pkt.route,
            pkt.payload_type,
            meta.len,
            meta.rssi_dbm,
            snr_label,
            pkt.path.len(),
            is_dup
        );
        if !is_dup {
            self.record_pkt_log(pkt, meta);
        }
        let mut admin_took = false;
        if !is_dup && pkt.payload_type == PayloadType::Advert {
            match NodeAdvert::parse_and_verify(&pkt.payload) {
                Ok(adv) => self.handle_advert(&adv, pkt, meta),
                Err(e) => println!("Metis Mesh OS: advert rejected ({e:?})"),
            }
        } else if pkt.payload_type == PayloadType::Control {
            if self.discover_scanning {
                handle_discover_control_rx(
                    self.ui,
                    &pkt.payload,
                    self.discover_scan_tag,
                    meta.rssi_dbm,
                    meta.snr_x10,
                    self.discover_results,
                    self.heard_contacts,
                    self.discover_repeaters_only,
                    self.discover_countdown,
                );
            }
        } else if self.admin.session.is_some()
            && matches!(
                pkt.payload_type,
                PayloadType::Response | PayloadType::Path | PayloadType::TxtMsg
            )
        {
            // Admin correlates replies itself; the shared dedup cache must not veto a reply
            // whose first copy arrived before the request was outstanding.
            admin_took = self.admin.on_rx(self.ui, self.identity, pkt, self.heard_contacts);
            *self.claims_dirty |= apply_admin_outcomes(
                self.ui,
                self.identity,
                self.kv,
                self.rng,
                self.admin,
                self.heard_contacts,
                self.contact_store,
                self.sd,
                self.sd_contact_archive,
                self.contacts_filter,
                self.contacts_sort,
                self.contacts_search,
                self.contacts_page,
            );
        } else if is_dup && pkt.payload_type == PayloadType::GrpTxt {
            self.handle_own_echo(pkt, meta);
        } else if !is_dup && pkt.payload_type == PayloadType::GrpTxt {
            return self.handle_group_text(pkt, meta);
        }
        if !admin_took
            && matches!(
                pkt.payload_type,
                PayloadType::Ack
                    | PayloadType::Control
                    | PayloadType::Trace
                    | PayloadType::TxtMsg
                    | PayloadType::Response
                    | PayloadType::Path
            )
        {
            companion_link::on_rx(
                &mut companion_link::LinkRx {
                    ui: self.ui,
                    identity: self.identity,
                    heard: self.heard_contacts,
                    contacts_dirty: self.contacts_dirty,
                },
                pkt,
                meta,
                is_dup,
            );
        }
        RxFlow::Proceed
    }

    /// Feeds a peer timestamp into the mesh clock: a consensus of peers syncs (and persists)
    /// the wall clock, a single peer only seeds an unsynced one. GPS time always wins.
    fn note_peer_clock(&mut self, peer_key: [u8; 32], ts: u32) {
        if ts < MIN_VALID_UNIX || self.wall_clock.source() == Some(2) {
            return;
        }
        if let Some(consensus) = record_peer_clock_vote(self.peer_clock_votes, peer_key, ts) {
            self.wall_clock.set(consensus, 1);
            rtc_save_wall_clock(self.rtc, consensus);
            let _ = crate::storage::save_wall_clock_unix(self.kv, consensus);
            apply_clock_to_ui(self.ui, consensus);
            println!(
                "Metis Mesh OS: clock synced from mesh consensus (unix={})",
                consensus
            );
        } else if self.wall_clock.source() != Some(1) {
            self.wall_clock.set(ts, 0);
            apply_clock_to_ui(self.ui, ts);
        }
    }

    fn time_label(&self, ts: u32) -> String {
        if ts >= MIN_VALID_UNIX {
            let tz = parse_tz_offset_secs(self.ui.get_timezone().as_str());
            format_time_hm(ts, tz, self.ui.get_use_24h())
        } else {
            String::from("now")
        }
    }

    /// Verified advert: mesh clock vote, heard-node counters, contact upsert/persist,
    /// Discover name fill-in, claimed-node refresh and deferred Claim resume.
    fn handle_advert(&mut self, adv: &NodeAdvert, pkt: &Packet, meta: &RxMeta) {
        self.note_peer_clock(adv.public_key, adv.timestamp);
        if let Some(slot) = self.heard_nodes.iter_mut().find(|(pk, _)| *pk == adv.public_key) {
            slot.1 = adv.role;
        } else if self.heard_nodes.len() < MAX_HEARD {
            self.heard_nodes.push((adv.public_key, adv.role));
        }
        let repeaters = self
            .heard_nodes
            .iter()
            .filter(|(_, role)| *role == NodeRole::Repeater)
            .count() as i32;
        self.ui.set_nodes_heard(self.heard_nodes.len() as i32);
        self.ui.set_repeaters_heard(repeaters);

        // Upsert into live + persistent Contacts list.
        let display_name = if adv.name.is_empty() {
            format!("Node-{:02X}{:02X}", adv.public_key[0], adv.public_key[1])
        } else {
            adv.name.clone()
        };
        let mut prefix = [0u8; 8];
        prefix.copy_from_slice(&adv.public_key[..8]);
        // NODE_DISCOVER_RESP has no name — fill Discover rows from Adverts even after the
        // scan window (and for Flood/multi-hop adverts).
        let mut discover_name_updated = false;
        if let Some(entry) = self.discover_results.iter_mut().find(|e| e.pubkey_prefix == prefix) {
            entry.full_pubkey = Some(adv.public_key);
            if !adv.name.is_empty()
                && (is_placeholder_node_name(&entry.name) || entry.name != adv.name)
            {
                entry.name = adv.name.clone();
                discover_name_updated = true;
            }
        }
        let now = Instant::now();
        let role_u8 = node_role_to_u8(adv.role);
        let mut stored = StoredContact {
            public_key: adv.public_key,
            name: display_name.clone(),
            role: role_u8,
            favorite: false,
            saved: true,
            claimed: false,
            deleted: false,
            rssi_dbm: meta.rssi_dbm,
            snr_x10: meta.snr_x10,
            hops: pkt.path.len().min(u8::MAX as usize) as u8,
            last_seen_ts: (now.as_secs() & 0xFFFF_FFFF) as u32,
            location_e6: adv.location_e6,
        };
        let mut should_persist = false;
        let mut is_new = false;
        // Exact key, or prefix-only Discover/Claim placeholder. Never merge a different
        // full key that only shares the 8-byte MeshCore node-id prefix.
        if let Some(existing) = self.heard_contacts.iter_mut().find(|(c, _, _)| {
            !c.deleted
                && (c.public_key == adv.public_key
                    || (!pubkey_is_full(&c.public_key) && c.public_key[..8] == prefix))
        }) {
            stored.favorite = existing.0.favorite;
            stored.claimed = existing.0.claimed;
            let key_upgraded = existing.0.public_key != adv.public_key;
            // Never replace a real name with empty/Node-XXXX from a bad parse.
            if !adv.name.is_empty() {
                stored.name = adv.name.clone();
            } else if !existing.0.name.is_empty() {
                stored.name = existing.0.name.clone();
            }
            let meta_changed = existing.0.name != stored.name
                || existing.0.role != stored.role
                || existing.0.location_e6 != stored.location_e6
                || key_upgraded;
            let stale_save = existing.2.map_or(true, |t| t.elapsed() >= CONTACT_RESAVE);
            should_persist = meta_changed || stale_save;
            existing.0 = stored.clone();
            let mut item = stored_contact_to_item(&stored);
            item.last_heard = SharedString::from("just now");
            existing.1 = item;
            if should_persist {
                existing.2 = Some(now);
            }
        } else if self.heard_contacts.len() < MAX_HEARD {
            should_persist = true;
            is_new = true;
            let mut item = stored_contact_to_item(&stored);
            item.last_heard = SharedString::from("just now");
            self.heard_contacts.push((stored.clone(), item, Some(now)));
        }
        if should_persist {
            let _ = self.contact_store.upsert(self.kv, &stored);
            archive_contact_if_enabled(
                self.ui,
                self.sd,
                self.sd_contact_archive,
                &stored,
            );
        }
        *self.contacts_dirty = true;
        companion_link::notify_advert(&stored, is_new);
        if self.discover_scanning && pkt.path.is_empty() {
            upsert_discover_entry(
                self.discover_results,
                prefix,
                Some(adv.public_key),
                Some(display_name.clone()),
                role_u8,
                meta.rssi_dbm,
                meta.snr_x10,
                None,
                now,
            );
            discover_name_updated = true;
        }
        if discover_name_updated || (should_persist && stored.claimed) {
            if discover_name_updated {
                sync_discover_to_ui(
                    self.ui,
                    self.discover_results,
                    self.heard_contacts,
                    self.discover_repeaters_only,
                    self.discover_scanning,
                    self.discover_countdown,
                );
            }
            if stored.claimed
                || self.admin.claims.iter().any(|e| {
                    metis_mesh_core::contact_keys::keys_match_secure(&e.pubkey, &adv.public_key).is_some()
                })
            {
                admin::sync_claimed_list(self.ui, self.heard_contacts, &self.admin.claims);
            }
        }
        // A Claim tapped before this advert arrived was deferred (prefix only). Now that the
        // full key is known, open the password prompt automatically.
        if self.pending_claim_prefix.is_some_and(|p| p == prefix) {
            *self.pending_claim_prefix = None;
            self.claim_target.set(Some(adv.public_key));
            self.ui.set_device_info_open(false);
            passphrase_ui::open(self.ui, self.passphrase, Purpose::ClaimAdmin);
            show_toast(self.ui, "info", "Claim", "Node heard — enter its admin password");
            println!(
                "admin: deferred claim resumed for {:02x}{:02x}{:02x}{:02x}…",
                adv.public_key[0], adv.public_key[1], adv.public_key[2], adv.public_key[3]
            );
        }
        println!(
            "Metis Mesh OS: verified advert from '{}' ({:?})",
            display_name, adv.role
        );
    }

    /// Repeater echo of one of our own outgoing messages (any channel): bump the bubble's
    /// heard count / hops and record it for the sent-bubble RX Heard Log overlay.
    fn handle_own_echo(&mut self, pkt: &Packet, meta: &RxMeta) {
        let h = pkt.dedup_hash();
        let Some(&(_, msg_id, conv_id)) =
            self.recent_tx_hashes.iter().rev().find(|&&(hash, _, _)| hash == h)
        else {
            return;
        };
        let hop_n = pkt.path.len() as i32;
        let rpt_label = match pkt.path.last().copied() {
            Some(hash_byte) => {
                match self.heard_contacts.iter().find(|(c, _, _)| c.public_key[0] == hash_byte) {
                    Some((c, _, _)) => format!("{} ({}h, {} dBm)", c.name, hop_n, meta.rssi_dbm),
                    None => format!(
                        "Repeater #{:02X} ({}h, {} dBm)",
                        hash_byte, hop_n, meta.rssi_dbm
                    ),
                }
            }
            None => format!("Direct ({} dBm)", meta.rssi_dbm),
        };
        let entry = RxHeardEntry {
            node_name: SharedString::from(rpt_label.as_str()),
            snr: format_snr_x10(meta.snr_x10),
            positive: meta.snr_x10 >= 0,
        };
        {
            let mut logs = self.heard_logs.borrow_mut();
            let viewing = self.open_heard_msg_id.get() == msg_id;
            if let Some((_, list)) = logs.iter_mut().find(|(id, _)| *id == msg_id) {
                if list.len() < MAX_HEARD_LOGS {
                    list.push(entry);
                }
                if viewing {
                    self.ui.set_rx_heard_log(ModelRc::new(VecModel::from(list.clone())));
                }
            } else {
                if logs.len() >= MAX_HEARD_LOGS {
                    logs.remove(0);
                }
                let list = alloc::vec![entry];
                if viewing {
                    self.ui.set_rx_heard_log(ModelRc::new(VecModel::from(list.clone())));
                }
                logs.push((msg_id, list));
            }
        }
        let bump = |m: &mut MessageItem| {
            m.heard_count += 1;
            m.hops = m.hops.max(hop_n);
            m.status = SharedString::from("heard");
            (m.heard_count, m.hops)
        };
        if conv_id == 0 {
            let mut msgs = self.public_messages.borrow_mut();
            if let Some(m) = msgs.iter_mut().find(|m| m.id == msg_id) {
                let (hc, hp) = bump(m);
                if self.ui.get_open_conversation_id() == 0 {
                    sync_public_messages_to_ui(self.ui, &msgs, self.public_visible_limit.get());
                }
                println!(
                    "Metis Mesh OS: #Public TX id={} repeated by '{}' (heard={}, hops={})",
                    msg_id, rpt_label, hc, hp
                );
            }
        } else {
            let mut chs = self.extra_channels.borrow_mut();
            if let Some(ch) = chs.iter_mut().find(|c| c.id == conv_id) {
                if let Some(m) = ch.messages.iter_mut().find(|m| m.id == msg_id) {
                    let (hc, hp) = bump(m);
                    if self.ui.get_open_conversation_id() == conv_id {
                        sync_public_messages_to_ui(self.ui, &ch.messages, DEFAULT_VISIBLE_MESSAGES);
                    }
                    println!(
                        "Metis Mesh OS: Channel {} TX id={} repeated by '{}' (heard={}, hops={})",
                        conv_id, msg_id, rpt_label, hc, hp
                    );
                }
            }
        }
    }

    /// New group text: #Public first, then any user-joined channel whose hash matches.
    fn handle_group_text(&mut self, pkt: &Packet, meta: &RxMeta) -> RxFlow {
        let grp = match GroupMessage::decrypt(&pkt.payload, self.public_secret) {
            Ok(grp) => grp,
            Err(e) => {
                if self.handle_joined_channel_text(pkt, meta) {
                    let msgs = self.public_messages.borrow();
                    let preview = msgs
                        .last()
                        .map(|m| format!("{}: {}", m.sender_name, m.body))
                        .unwrap_or_else(|| String::from("MeshCore #Public channel"));
                    let last_time = msgs
                        .last()
                        .map(|m| m.timestamp.clone())
                        .unwrap_or_else(|| SharedString::from(""));
                    (self.refresh_public_conv)(
                        self.ui,
                        &preview,
                        last_time.as_str(),
                        self.public_unread.get(),
                    );
                } else {
                    println!("Metis Mesh OS: GrpTxt not #Public or invalid ({e:?})");
                }
                return RxFlow::Proceed;
            }
        };
        if is_blocked_sender(&self.blocked_senders.borrow(), &grp.sender) {
            println!(
                "Metis Mesh OS: ignoring #Public RX from blocked sender '{}'",
                grp.sender
            );
            return RxFlow::SkipIteration;
        }
        // Group texts are authenticated by channel secret only — sender name is
        // spoofable. Clock votes come solely from cryptographically verified NodeAdverts.
        // Clamp stored timestamps to wall-clock ±1 day when we have a trusted clock.
        const GRPTXT_SKEW_SECS: u32 = 86_400;
        let mut msg_ts = if grp.timestamp >= MIN_VALID_UNIX {
            grp.timestamp
        } else if let Some((base_unix, synced_at, _)) = **self.wall_clock {
            base_unix.saturating_add(synced_at.elapsed().as_secs() as u32)
        } else {
            grp.timestamp
        };
        if let Some((base_unix, synced_at, _)) = **self.wall_clock {
            let now = base_unix.saturating_add(synced_at.elapsed().as_secs() as u32);
            let lo = now.saturating_sub(GRPTXT_SKEW_SECS);
            let hi = now.saturating_add(GRPTXT_SKEW_SECS);
            if msg_ts < lo || msg_ts > hi {
                msg_ts = now;
            }
        }
        let time_label = self.time_label(msg_ts);
        let ui = self.ui;
        let local_name = ui.get_node_name();
        let has_mention =
            !local_name.is_empty() && contains_mention_ci(&grp.body, local_name.as_str());
        let id = self.next_msg_id.get();
        self.next_msg_id.set(id + 1);
        let stored = StoredMessage {
            id: id as u32,
            conversation_id: 0,
            timestamp_s: msg_ts,
            outgoing: false,
            tx_ok: true,
            has_self_mention: has_mention,
            hops: pkt.path.len().min(u8::MAX as usize) as u8,
            byte_len: grp.body.len().min(u16::MAX as usize) as u16,
            rssi_dbm: meta.rssi_dbm,
            snr_x10: meta.snr_x10,
            sender_name: grp.sender.clone(),
            body: grp.body.clone(),
            channel_tag: String::from("#Public"),
            time_label: time_label.clone(),
        };
        let _ = self.msg_store.append(self.kv, &stored);
        if ui.get_save_to_sd() {
            if let Some(service) = self.sd.as_mut().filter(|s| s.is_mounted()) {
                if let Err(e) = self.sd_msg_archive.append_message(service, &stored) {
                    println!("Metis Mesh OS: SD message archive append failed ({e:?})");
                }
            }
        }
        let item = stored_message_to_item(
            &stored,
            &self.emoji_registry.borrow(),
            local_name.as_str(),
        );
        let actively_viewing = !ui.get_locked()
            && ui.get_active_app().as_str() == "chat"
            && ui.get_open_conversation_id() == 0;
        {
            let mut msgs = self.public_messages.borrow_mut();
            if msgs.len() >= MAX_RAM_MESSAGES {
                msgs.remove(0);
            }
            msgs.push(item);
            if ui.get_open_conversation_id() == 0 {
                sync_public_messages_to_ui(ui, &msgs, self.public_visible_limit.get());
            }
        }
        if !actively_viewing {
            self.public_unread.set(self.public_unread.get() + 1);
            if has_mention {
                self.mention_unread.set(self.mention_unread.get() + 1);
                ui.set_unread_mentions(self.mention_unread.get());
            }
            ui.set_latest_rx_source(SharedString::from("#Public"));
            ui.set_latest_rx_sender(SharedString::from(grp.sender.as_str()));
            ui.set_latest_rx_body(SharedString::from(grp.body.as_str()));
            ui.set_latest_rx_count(self.public_unread.get());
            ui.set_latest_rx_is_dm(false);
        }
        (self.refresh_public_conv)(
            ui,
            &format!("{}: {}", grp.sender, grp.body),
            time_label.as_str(),
            self.public_unread.get(),
        );
        if has_mention {
            if !csv_contains_id(ui.get_muted_mentions_csv().as_str(), 0) {
                audio::play(Cue::Mention);
            }
        } else if !csv_contains_id(ui.get_muted_convs_csv().as_str(), 0) {
            audio::play(Cue::ChannelMessage);
        }
        println!("Metis Mesh OS: #Public RX from '{}': {}", grp.sender, grp.body);
        let snr_x4 = (meta.snr_x10 / 2).clamp(-128, 127) as i8;
        crate::companion_bridge::enqueue_channel_rx_for_companion(
            0,
            snr_x4,
            msg_ts,
            grp.sender.as_str(),
            grp.body.as_str(),
        );
        RxFlow::Proceed
    }

    /// Tries every user-joined channel whose 1-byte hash matches. Returns `true` on a match.
    fn handle_joined_channel_text(&mut self, pkt: &Packet, meta: &RxMeta) -> bool {
        let Some(&hdr_hash) = pkt.payload.first() else {
            return false;
        };
        let ui = self.ui;
        let mut chs = self.extra_channels.borrow_mut();
        for (idx, ch) in chs.iter_mut().enumerate() {
            if ch.secret.channel_hash() != hdr_hash {
                continue;
            }
            let Ok(grp) = GroupMessage::decrypt(&pkt.payload, &ch.secret) else {
                continue;
            };
            if is_blocked_sender(&self.blocked_senders.borrow(), &grp.sender) {
                println!(
                    "Metis Mesh OS: ignoring {} RX from blocked sender '{}'",
                    ch.name, grp.sender
                );
                return true;
            }
            let id = self.next_msg_id.get();
            self.next_msg_id.set(id + 1);
            let time_label = self.time_label(grp.timestamp);
            let stored = StoredMessage {
                id: id as u32,
                conversation_id: ch.id as u32,
                timestamp_s: grp.timestamp,
                outgoing: false,
                tx_ok: true,
                has_self_mention: false,
                hops: pkt.path.len().min(u8::MAX as usize) as u8,
                byte_len: grp.body.len().min(u16::MAX as usize) as u16,
                rssi_dbm: meta.rssi_dbm,
                snr_x10: meta.snr_x10,
                sender_name: grp.sender.clone(),
                body: grp.body.clone(),
                channel_tag: ch.name.clone(),
                time_label,
            };
            let _ = self.msg_store.append(self.kv, &stored);
            if ui.get_save_to_sd() {
                if let Some(service) = self.sd.as_mut().filter(|s| s.is_mounted()) {
                    if let Err(e) = self.sd_msg_archive.append_message(service, &stored) {
                        println!("Metis Mesh OS: SD message archive append failed ({e:?})");
                    }
                }
            }
            let item = stored_message_to_item(
                &stored,
                &self.emoji_registry.borrow(),
                ui.get_node_name().as_str(),
            );
            if ch.messages.len() >= MAX_RAM_MESSAGES {
                ch.messages.remove(0);
            }
            ch.messages.push(item);
            let is_open = !ui.get_locked()
                && ui.get_active_app().as_str() == "chat"
                && ui.get_open_conversation_id() == ch.id;
            if is_open {
                sync_public_messages_to_ui(ui, &ch.messages, DEFAULT_VISIBLE_MESSAGES);
            } else {
                ch.unread = ch.unread.saturating_add(1);
                // Drive the lock-screen / top-bar latest-RX toast (same as #Public).
                ui.set_latest_rx_source(SharedString::from(ch.name.as_str()));
                ui.set_latest_rx_sender(SharedString::from(grp.sender.as_str()));
                ui.set_latest_rx_body(SharedString::from(grp.body.as_str()));
                ui.set_latest_rx_count(ch.unread);
                ui.set_latest_rx_is_dm(false);
            }
            println!("Metis Mesh OS: {} RX from '{}': {}", ch.name, grp.sender, grp.body);
            let channel_idx = u8::try_from(idx.saturating_add(1)).unwrap_or(255);
            let snr_x4 = (meta.snr_x10 / 2).clamp(-128, 127) as i8;
            crate::companion_bridge::enqueue_channel_rx_for_companion(
                channel_idx,
                snr_x4,
                grp.timestamp,
                grp.sender.as_str(),
                grp.body.as_str(),
            );
            return true;
        }
        false
    }

    fn record_pkt_log(&mut self, pkt: &Packet, meta: &RxMeta) {
        use crate::pkt_log::{PktLogEntry, PKT_KIND_ADVERT, PKT_KIND_OTHER, PKT_KIND_TEXT};
        let (kind, detail) = match pkt.payload_type {
            PayloadType::Advert => (PKT_KIND_ADVERT, "advert"),
            PayloadType::GrpTxt | PayloadType::TxtMsg => (PKT_KIND_TEXT, "text"),
            PayloadType::Control => (PKT_KIND_OTHER, "control"),
            PayloadType::Response => (PKT_KIND_OTHER, "response"),
            PayloadType::Path => (PKT_KIND_OTHER, "path"),
            PayloadType::Req
            | PayloadType::Ack
            | PayloadType::GrpData
            | PayloadType::AnonReq
            | PayloadType::Trace
            | PayloadType::Multipart
            | PayloadType::RawCustom => (PKT_KIND_OTHER, "other"),
        };
        let mut name = String::from("?");
        let mut pubkey8 = String::new();
        if pkt.payload_type == PayloadType::Advert {
            if let Ok(adv) = NodeAdvert::parse_and_verify(&pkt.payload) {
                name = String::from(adv.name.as_str());
                if name.is_empty() {
                    name = String::from("?");
                }
                pubkey8 = adv
                    .public_key
                    .iter()
                    .take(4)
                    .map(|b| format!("{b:02X}"))
                    .collect::<String>();
            }
        }
        let unix_secs = (**self.wall_clock)
            .map(|(base, synced_at, _)| {
                base.saturating_add(synced_at.elapsed().as_secs() as u32) as i32
            })
            .unwrap_or(0);
        let route = match pkt.route {
            metis_mesh_core::meshcore::RouteType::Flood
            | metis_mesh_core::meshcore::RouteType::TransportFlood => 0u8,
            metis_mesh_core::meshcore::RouteType::Direct
            | metis_mesh_core::meshcore::RouteType::TransportDirect => 1u8,
        };
        self.pkt_log.push(PktLogEntry {
            kind,
            rssi_dbm: i32::from(meta.rssi_dbm),
            snr_x10: i32::from(meta.snr_x10),
            hops: pkt.path.len() as i32,
            unix_secs,
            payload_type: pkt.payload_type as u8,
            route,
            name,
            pubkey8,
            detail: String::from(detail),
        });
    }

    /// Per-30-min 24 h packet graph for today (resets at local midnight).
    fn count_packet(&mut self) {
        *self.packets_heard_total += 1;
        self.ui.set_packets_heard(*self.packets_heard_total);
        let Some((base_unix, synced_at, _)) = **self.wall_clock else {
            return;
        };
        let now_u = base_unix.saturating_add(synced_at.elapsed().as_secs() as u32) as i64;
        let tz = parse_tz_offset_secs(self.ui.get_timezone().as_str()) as i64;
        let local = now_u + tz;
        let cur_day = local.div_euclid(86_400);
        let cur_slot = ((local.rem_euclid(86_400) / 1_800) as usize).min(47);
        if self.pkt_day_num.is_some_and(|prev| prev != cur_day) {
            *self.pkt_slots = [0; 48];
            *self.packets_heard_total = 1;
            self.ui.set_packets_heard(1);
        }
        *self.pkt_day_num = Some(cur_day);
        self.pkt_slots[cur_slot] = self.pkt_slots[cur_slot].saturating_add(1);
        *self.pkt_graph_dirty = true;
    }
}
