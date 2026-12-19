//! Discover (NODE_DISCOVER_REQ scan) state + helpers, extracted from `main.rs`.
//!
//! Active-scan results live in `DiscoverEntry`; `sync_discover_to_ui` pushes
//! them (strongest RSSI first) into `DiscoverView`.

use alloc::format;
use alloc::vec::Vec;

use embassy_time::Instant;
use esp_println::println;
use metis_mesh_core::identity::bytes_to_hex_upper;
use metis_mesh_core::meshcore::{
    DedupCache, NodeDiscoverReq, NodeDiscoverResp, Packet, PayloadType, RouteType,
    DISCOVER_TYPE_ALL, DISCOVER_TYPE_REPEATER,
};
use metis_mesh_core::records::StoredContact;
use metis_mesh_ui::{ContactItem, DiscoveredNode, MetisMeshWindow};
use slint::{ModelRc, SharedString, VecModel};

use crate::history::SdAppendCursor;
use crate::radio::{AirtimeTracker, Sx1262Radio, TxRoute};
use crate::sd::SdService;
use crate::storage::{ContactStore, InternalFlash};
use crate::contacts::{
    archive_contact_if_enabled, is_placeholder_node_name, pubkey_is_full, resolve_contact_name,
    stored_contact_to_item, sync_contacts_to_ui,
};
use crate::show_toast;

/// Active Discover scan state (DISC.MAP host shell).
pub(crate) struct DiscoverState {
    pub scanning: bool,
    pub scan_tag: u32,
    pub results: Vec<DiscoverEntry>,
    /// UI filter: repeaters-only vs all node types.
    pub repeaters_only: bool,
    pub countdown: i32,
}

impl Default for DiscoverState {
    fn default() -> Self {
        Self {
            scanning: false,
            scan_tag: 0,
            results: Vec::new(),
            repeaters_only: true,
            countdown: 0,
        }
    }
}

/// One live result from an active `NODE_DISCOVER_REQ` scan (or zero-hop `Advert` heard during scan).
pub struct DiscoverEntry {
    pub(crate) id: i32,
    pub(crate) pubkey_prefix: [u8; 8],
    pub(crate) full_pubkey: Option<[u8; 32]>,
    pub(crate) name: alloc::string::String,
    pub(crate) role: u8,
    pub(crate) rssi_dbm: i16,
    pub(crate) local_snr_x10: i16,
    pub(crate) remote_snr_db: Option<i32>,
    pub(crate) seen_at: Instant,
}

pub(crate) fn send_discover_req<const N: usize>(
    ui: &MetisMeshWindow,
    radio: &mut Option<Sx1262Radio>,
    dedup: &mut DedupCache<N>,
    tx_direct_total: &mut i32,
    airtime: &mut AirtimeTracker,
    discover_scan_tag: &mut u32,
    discover_results: &[DiscoverEntry],
    heard_contacts: &[(StoredContact, ContactItem, Option<Instant>)],
    discover_repeaters_only: bool,
    discover_countdown: i32,
    reuse_tag: bool,
) {
    // Mid-scan re-probes reuse the tag so late replies to the first probe still count.
    if !reuse_tag {
        let ticks = Instant::now().as_micros() as u32;
        *discover_scan_tag = discover_scan_tag
            .wrapping_mul(1_664_525)
            .wrapping_add(1_013_904_223)
            ^ ticks
            ^ 0x5A3C_91E7;
        if *discover_scan_tag == 0 {
            *discover_scan_tag = 0x1357_9BDF;
        }
    }
    sync_discover_to_ui(
        ui,
        discover_results,
        heard_contacts,
        discover_repeaters_only,
        true,
        discover_countdown,
    );

    let req = NodeDiscoverReq {
        prefix_only: false,
        type_filter: if discover_repeaters_only {
            DISCOVER_TYPE_REPEATER
        } else {
            DISCOVER_TYPE_ALL
        },
        tag: *discover_scan_tag,
        since: None,
    };
    let pkt = Packet::new(RouteType::Direct, PayloadType::Control, req.encode());
    let mut unused_flood = 0i32;
    match crate::radio::tx_packet(
        radio,
        dedup,
        airtime,
        &mut unused_flood,
        Some(tx_direct_total),
        TxRoute::Direct,
        &pkt,
    ) {
        Ok(wire_len) => {
            println!(
                "Metis Mesh OS: TX NODE_DISCOVER_REQ tag=0x{:08x} filter=0x{:02x} ({} B)",
                *discover_scan_tag,
                req.type_filter,
                wire_len
            );
            if !reuse_tag {
                show_toast(
                    ui,
                    "info",
                    "Discover",
                    if discover_repeaters_only {
                        "Scanning nearby repeaters..."
                    } else {
                        "Scanning nearby nodes..."
                    },
                );
            }
        }
        Err("Radio offline") => {
            show_toast(ui, "error", "Discover", "LoRa radio unavailable");
        }
        Err(_) => {
            show_toast(ui, "error", "Discover", "LoRa TX failed");
        }
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_discover_control_rx(
    ui: &MetisMeshWindow,
    payload: &[u8],
    discover_scan_tag: u32,
    rssi_dbm: i16,
    snr_x10: i16,
    discover_results: &mut Vec<DiscoverEntry>,
    heard_contacts: &[(StoredContact, ContactItem, Option<Instant>)],
    discover_repeaters_only: bool,
    discover_countdown: i32,
) {
    if let Some(resp) = NodeDiscoverResp::decode(payload) {
        if resp.tag == discover_scan_tag && resp.pubkey.len() >= 8 {
            let mut prefix = [0u8; 8];
            prefix.copy_from_slice(&resp.pubkey[..8]);
            let full_pk = if resp.pubkey.len() >= 32 {
                let mut full = [0u8; 32];
                full.copy_from_slice(&resp.pubkey[..32]);
                Some(full)
            } else {
                None
            };
            let role_u8 = match resp.node_type {
                2 => 1, // Repeater
                3 => 2, // Room
                4 => 3, // Sensor
                _ => 0, // Companion / Chat
            };
            // RESP wire format has no name — prefer a known contact / prior Advert name.
            let known_name = resolve_contact_name(heard_contacts, &prefix, full_pk.as_ref());
            upsert_discover_entry(
                discover_results,
                prefix,
                full_pk,
                known_name,
                role_u8,
                rssi_dbm,
                snr_x10,
                Some(resp.remote_snr_db()),
                Instant::now(),
            );
            sync_discover_to_ui(
                ui,
                discover_results,
                heard_contacts,
                discover_repeaters_only,
                true,
                discover_countdown,
            );
            println!(
                "Metis Mesh OS: RX NODE_DISCOVER_RESP type={} rssi={} remote_snr={}dB key={:02x}{:02x}{:02x}{:02x}",
                resp.node_type,
                rssi_dbm,
                resp.remote_snr_db(),
                prefix[0], prefix[1], prefix[2], prefix[3]
            );
        }
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn upsert_discover_entry(
    results: &mut Vec<DiscoverEntry>,
    pubkey_prefix: [u8; 8],
    full_pubkey: Option<[u8; 32]>,
    name_opt: Option<alloc::string::String>,
    role: u8,
    rssi_dbm: i16,
    local_snr_x10: i16,
    remote_snr_db: Option<i32>,
    seen_at: Instant,
) {
    if let Some(existing) = results.iter_mut().find(|e| e.pubkey_prefix == pubkey_prefix) {
        if full_pubkey.is_some() {
            existing.full_pubkey = full_pubkey;
        }
        if let Some(n) = name_opt {
            if !n.is_empty() {
                existing.name = n;
            }
        }
        existing.role = role;
        existing.rssi_dbm = rssi_dbm;
        existing.local_snr_x10 = local_snr_x10;
        if remote_snr_db.is_some() {
            existing.remote_snr_db = remote_snr_db;
        }
        existing.seen_at = seen_at;
        return;
    }
    // Match StoredContact::node_id / contact_keys::node_id_from_pubkey.
    let mut id_pk = [0u8; 32];
    id_pk[..8].copy_from_slice(&pubkey_prefix);
    let id = metis_mesh_core::contact_keys::node_id_from_pubkey(&id_pk).max(1);
    let fallback_name = format!(
        "Node-{:02X}{:02X}{:02X}{:02X}",
        pubkey_prefix[0], pubkey_prefix[1], pubkey_prefix[2], pubkey_prefix[3]
    );
    results.push(DiscoverEntry {
        id,
        pubkey_prefix,
        full_pubkey,
        name: name_opt.filter(|s| !s.is_empty()).unwrap_or(fallback_name),
        role,
        rssi_dbm,
        local_snr_x10,
        remote_snr_db,
        seen_at,
    });
}

/// Pushes active scan results (empty until Scan Now) into `DiscoverView`, strongest RSSI first.
#[inline(never)]
pub(crate) fn sync_discover_to_ui(
    ui: &MetisMeshWindow,
    discover_results: &[DiscoverEntry],
    heard_contacts: &[(StoredContact, ContactItem, Option<Instant>)],
    repeaters_only: bool,
    scanning: bool,
    countdown: i32,
) {
    let mut rows: Vec<DiscoveredNode> = discover_results
        .iter()
        .filter(|e| !repeaters_only || e.role == 1)
        .map(|e| {
            let known = heard_contacts
                .iter()
                .find(|(c, _, _)| !c.deleted && c.public_key[..8] == e.pubkey_prefix);
            let role_str = match e.role {
                1 => "Repeater",
                2 => "Room",
                3 => "Sensor",
                _ => "Companion",
            };
            let display_name = known
                .map(|(c, _, _)| c.name.as_str())
                .filter(|s| !s.is_empty() && !is_placeholder_node_name(s))
                .unwrap_or(e.name.as_str());
            let initials: alloc::string::String = display_name
                .chars()
                .filter(|ch| ch.is_alphanumeric())
                .take(2)
                .collect::<alloc::string::String>()
                .to_uppercase();
            let avatar = if initials.is_empty() {
                SharedString::from("??")
            } else {
                SharedString::from(initials.as_str())
            };
            let accent = known
                .map(|(_, item, _)| item.accent)
                .unwrap_or_else(|| {
                    if e.role == 1 {
                        slint::Color::from_rgb_u8(52, 211, 153)
                    } else {
                        slint::Color::from_rgb_u8(56, 189, 248)
                    }
                });
            let route = if let Some(rsnr) = e.remote_snr_db {
                SharedString::from(format!("Direct · SNR {}dB", rsnr).as_str())
            } else {
                SharedString::from("Direct")
            };
            let seen_secs = e.seen_at.elapsed().as_secs().min(i32::MAX as u64) as i32;
            DiscoveredNode {
                id: known.map(|(_, item, _)| item.node_id).unwrap_or(e.id),
                name: SharedString::from(display_name),
                avatar,
                accent,
                rssi_dbm: i32::from(e.rssi_dbm),
                snr_x10: i32::from(e.local_snr_x10),
                remote_snr_x10: e
                    .remote_snr_db
                    .map(|db| db.saturating_mul(10))
                    .unwrap_or(0),
                distance: SharedString::new(),
                route,
                role: SharedString::from(role_str),
                seen_secs,
                saved: known.map(|(c, _, _)| c.saved).unwrap_or(false),
                favorite: known.map(|(c, _, _)| c.favorite).unwrap_or(false),
                claimed: known.map(|(c, _, _)| c.claimed).unwrap_or(false),
                pubkey_short: SharedString::from(bytes_to_hex_upper(&e.pubkey_prefix[..4]).as_str()),
                pubkey_prefix: {
                    let mut pk = [0u8; 32];
                    pk[..8].copy_from_slice(&e.pubkey_prefix);
                    SharedString::from(
                        metis_mesh_core::contact_keys::pubkey_prefix_hex(&pk).as_str(),
                    )
                },
            }
        })
        .collect();

    // Favorites first, then strongest RSSI, then most recently seen.
    metis_mesh_core::small_sort::insertion_sort_by(&mut rows, |a, b| {
        b.favorite
            .cmp(&a.favorite)
            .then_with(|| b.rssi_dbm.cmp(&a.rssi_dbm))
            .then_with(|| a.seen_secs.cmp(&b.seen_secs))
    });
    rows.truncate(24);

    ui.set_discovered_nodes(ModelRc::new(VecModel::from(rows)));
    ui.set_discover_scanning(scanning);
    ui.set_discover_refresh_secs(countdown);
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_discover_add_or_fav(
    ui: &MetisMeshWindow,
    prefix_hex: &str,
    toggle_fav: bool,
    discover_results: &[DiscoverEntry],
    heard_contacts: &mut Vec<(StoredContact, ContactItem, Option<Instant>)>,
    contact_store: &mut ContactStore,
    kv: &mut InternalFlash,
    sd: &mut Option<SdService>,
    sd_contact_archive: &mut SdAppendCursor,
    contacts_filter: i32,
    contacts_sort: i32,
    contacts_search: &str,
    contacts_page: &mut usize,
    discover_repeaters_only: bool,
    discover_scanning: bool,
    discover_countdown: i32,
) {
    let Some(prefix) = metis_mesh_core::contact_keys::parse_pubkey_prefix_hex(prefix_hex) else {
        show_toast(ui, "warn", "Discover", "Invalid node key");
        return;
    };
    let heard_matches: alloc::vec::Vec<usize> = heard_contacts
        .iter()
        .enumerate()
        .filter(|(_, (c, _, _))| !c.deleted && c.public_key[..8] == prefix)
        .map(|(i, _)| i)
        .collect();
    if heard_matches.len() > 1 {
        let full = heard_matches
            .iter()
            .filter(|&&i| pubkey_is_full(&heard_contacts[i].0.public_key))
            .count();
        if full > 1 {
            show_toast(ui, "warn", "Discover", "Ambiguous contact key");
            return;
        }
    }
    let outcome = if let Some(&idx) = heard_matches.first() {
        let slot = &mut heard_contacts[idx];
        if toggle_fav {
            let next_fav = !slot.0.favorite;
            slot.0.favorite = next_fav;
            if next_fav {
                slot.0.saved = true;
                slot.1.saved = true;
            }
            slot.1.favorite = next_fav;
            let _ = contact_store.upsert(kv, &slot.0);
            archive_contact_if_enabled(ui, sd, sd_contact_archive, &slot.0);
            Some((
                if next_fav { "success" } else { "info" },
                if next_fav { "Favorited" } else { "Unfavorited" },
                slot.0.name.clone(),
            ))
        } else {
            slot.0.saved = true;
            slot.1.saved = true;
            let _ = contact_store.upsert(kv, &slot.0);
            archive_contact_if_enabled(ui, sd, sd_contact_archive, &slot.0);
            Some(("success", "Contact Saved", slot.0.name.clone()))
        }
    } else if let Some(entry) = discover_results.iter().find(|e| e.pubkey_prefix == prefix) {
        let mut pk = [0u8; 32];
        if let Some(full) = entry.full_pubkey {
            pk = full;
        } else {
            pk[..8].copy_from_slice(&entry.pubkey_prefix);
        }
        let stored = StoredContact {
            public_key: pk,
            name: entry.name.clone(),
            role: entry.role,
            favorite: toggle_fav,
            saved: true,
            claimed: false,
            deleted: false,
            rssi_dbm: entry.rssi_dbm,
            snr_x10: entry.local_snr_x10,
            hops: 0,
            last_seen_ts: (entry.seen_at.as_secs() & 0xFFFF_FFFF) as u32,
            location_e6: None,
        };
        let item = stored_contact_to_item(&stored);
        let name = stored.name.clone();
        let _ = contact_store.upsert(kv, &stored);
        archive_contact_if_enabled(ui, sd, sd_contact_archive, &stored);
        heard_contacts.push((stored, item, Some(entry.seen_at)));
        Some((
            "success",
            if toggle_fav { "Favorited" } else { "Contact Saved" },
            name,
        ))
    } else {
        None
    };

    if let Some((kind, title, body)) = outcome {
        sync_contacts_to_ui(
            ui,
            heard_contacts,
            contacts_filter,
            contacts_sort,
            contacts_search,
            contacts_page,
        );
        sync_discover_to_ui(
            ui,
            discover_results,
            heard_contacts,
            discover_repeaters_only,
            discover_scanning,
            discover_countdown,
        );
        show_toast(ui, kind, title, &body);
    }
}
