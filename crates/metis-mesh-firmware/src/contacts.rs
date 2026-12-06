//! Contact book helpers (persist, sync to UI, manual add/delete), extracted from `main.rs`.

use alloc::format;

use embassy_time::Instant;
use esp_hal::rng::Rng;
use esp_println::println;
use metis_mesh_core::avatar::{accent_rgb, avatar_glyph};
use metis_mesh_core::identity::NodeIdentity;
use metis_mesh_core::meshcore::NodeRole;
use metis_mesh_core::records::StoredContact;
use metis_mesh_ui::{ContactItem, MetisMeshWindow};
use slint::{ModelRc, SharedString, VecModel};

use crate::admin;
use crate::history::SdAppendCursor;
use crate::sd;
use crate::storage::{ContactStore, InternalFlash};
use crate::admin_ui::set_claim_state;
use crate::chat_ui::{format_snr_x10, node_role_to_u8, rgb_color_u32};
use crate::show_toast;

/// Filters, sorts, paginates (`CONTACTS_PAGE_SIZE` rows/page), and pushes contacts to Slint.
pub(crate) const CONTACTS_PAGE_SIZE: usize = 16;

/// Manual "Add contact" from the Contacts app (name and/or key; persisted to flash + optional SD).
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn add_manual_contact(
    ui: &MetisMeshWindow,
    raw_name: alloc::string::String,
    raw_key: &str,
    heard_contacts: &mut alloc::vec::Vec<(StoredContact, ContactItem, Option<Instant>)>,
    heard_nodes: &mut alloc::vec::Vec<([u8; 32], NodeRole)>,
    contact_store: &mut ContactStore,
    kv: &mut InternalFlash,
    sd: &mut Option<sd::SdService>,
    sd_contact_archive: &mut SdAppendCursor,
    contacts_filter: i32,
    contacts_sort: i32,
    contacts_search: &str,
    contacts_page: &mut usize,
) {
    let pk = parse_or_derive_pubkey(raw_key, &raw_name);
    let display_name = if raw_name.is_empty() {
        format!("Node-{:02X}{:02X}", pk[0], pk[1])
    } else {
        raw_name
    };
    let stored = StoredContact {
        public_key: pk,
        name: display_name.clone(),
        role: 0,
        favorite: false,
        saved: true,
        claimed: false,
        deleted: false,
        rssi_dbm: 0,
        snr_x10: 0,
        hops: 0,
        last_seen_ts: (Instant::now().as_secs() & 0xFFFF_FFFF) as u32,
        location_e6: None,
    };
    let item = stored_contact_to_item(&stored);
    if let Some(slot) = heard_contacts.iter_mut().find(|(c, _, _)| c.public_key == pk) {
        let was_claimed = slot.0.claimed;
        slot.0 = stored.clone();
        slot.0.claimed = was_claimed;
        slot.1 = item;
        slot.1.claimed = was_claimed;
        slot.2 = Some(Instant::now());
    } else if heard_contacts.len() < 128 {
        heard_contacts.push((stored.clone(), item, Some(Instant::now())));
    }
    if !heard_nodes.iter().any(|(k, _)| *k == pk) && heard_nodes.len() < 128 {
        heard_nodes.push((pk, NodeRole::Chat));
    }
    let persisted = heard_contacts
        .iter()
        .find(|(c, _, _)| c.public_key == pk)
        .map(|(c, _, _)| c.clone())
        .unwrap_or(stored);
    let _ = contact_store.upsert(kv, &persisted);
    archive_contact_if_enabled(ui, sd, sd_contact_archive, &persisted);
    ui.set_nodes_heard(heard_nodes.len() as i32);
    sync_contacts_to_ui(
        ui,
        heard_contacts,
        contacts_filter,
        contacts_sort,
        contacts_search,
        contacts_page,
    );
    show_toast(ui, "success", "Contact Saved", &display_name);
}

/// Deletes a contact (flash tombstone + optional SD) and drops its claim. Returns `true` if claim views need a refresh.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn delete_contact(
    ui: &MetisMeshWindow,
    prefix_hex: &str,
    heard_contacts: &mut alloc::vec::Vec<(StoredContact, ContactItem, Option<Instant>)>,
    heard_nodes: &mut alloc::vec::Vec<([u8; 32], NodeRole)>,
    contact_store: &mut ContactStore,
    kv: &mut InternalFlash,
    sd: &mut Option<sd::SdService>,
    sd_contact_archive: &mut SdAppendCursor,
    admin: &mut admin::AdminState,
    identity: &NodeIdentity,
    rng: &mut Rng,
    contacts_filter: i32,
    contacts_sort: i32,
    contacts_search: &str,
    contacts_page: &mut usize,
) -> bool {
    let Some(prefix) = metis_mesh_core::contact_keys::parse_pubkey_prefix_hex(prefix_hex) else {
        show_toast(ui, "warn", "Contact", "Invalid contact key");
        return false;
    };
    let matches: alloc::vec::Vec<usize> = heard_contacts
        .iter()
        .enumerate()
        .filter(|(_, (c, _, _))| !c.deleted && c.public_key[..8] == prefix)
        .map(|(i, _)| i)
        .collect();
    if matches.len() > 1 {
        let full = matches
            .iter()
            .filter(|&&i| pubkey_is_full(&heard_contacts[i].0.public_key))
            .count();
        if full > 1 || (full == 0 && matches.len() > 1) {
            show_toast(ui, "warn", "Contact", "Ambiguous contact — open Device Info");
            return false;
        }
    }
    let Some(pos) = matches.first().copied() else {
        return false;
    };
    let (removed, _, _) = heard_contacts.remove(pos);
    heard_nodes.retain(|(pk, _)| *pk != removed.public_key);
    let _ = contact_store.delete(kv, removed.public_key);
    let mut claims_changed = false;
    if admin.password(&removed.public_key).is_some() || removed.claimed {
        let _ = set_claim_state(
            admin,
            ui,
            identity,
            kv,
            rng,
            heard_contacts,
            contact_store,
            &removed.public_key,
            None,
        );
        claims_changed = true;
    }
    let mut tomb = removed.clone();
    tomb.deleted = true;
    archive_contact_if_enabled(ui, sd, sd_contact_archive, &tomb);
    let repeaters = heard_nodes
        .iter()
        .filter(|(_, role)| *role == NodeRole::Repeater)
        .count() as i32;
    ui.set_nodes_heard(heard_nodes.len() as i32);
    ui.set_repeaters_heard(repeaters);
    sync_contacts_to_ui(
        ui,
        heard_contacts,
        contacts_filter,
        contacts_sort,
        contacts_search,
        contacts_page,
    );
    show_toast(ui, "info", "Contact Deleted", &removed.name);
    claims_changed
}

/// Evicts the stalest heard entry that is safe to drop (not claimed/favorite)
/// so a claimed or learned contact always fits the 128-row heard window.
/// Returns false when nothing is disposable.
pub(crate) fn evict_stalest_disposable(
    heard_contacts: &mut alloc::vec::Vec<(StoredContact, ContactItem, Option<Instant>)>,
) -> bool {
    let Some(idx) = heard_contacts
        .iter()
        .enumerate()
        .filter(|(_, (c, _, _))| !c.deleted && !c.claimed && !c.favorite)
        .min_by_key(|(_, (c, _, _))| c.last_seen_ts)
        .map(|(i, _)| i)
    else {
        return false;
    };
    println!(
        "admin: evicting stale contact '{}' from heard window",
        heard_contacts[idx].0.name
    );
    heard_contacts.remove(idx);
    true
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn persist_learned_contact(
    ui: &MetisMeshWindow,
    kv: &mut InternalFlash,
    admin: &admin::AdminState,
    heard_contacts: &mut alloc::vec::Vec<(StoredContact, ContactItem, Option<Instant>)>,
    contact_store: &mut ContactStore,
    sd: &mut Option<sd::SdService>,
    sd_contact_archive: &mut SdAppendCursor,
    contacts_filter: i32,
    contacts_sort: i32,
    contacts_search: &str,
    contacts_page: &mut usize,
    pubkey: &[u8; 32],
    learned_name: Option<alloc::string::String>,
    learned_pos: Option<(i32, i32)>,
) {
    let pubkey = *pubkey;
    {
        let now = Instant::now();
        // Exact key, or prefix-only Discover/Claim placeholder. Never treat a
        // different full key that only shares 8 bytes as the same contact.
        let matches = |c: &StoredContact| {
            !c.deleted
                && (c.public_key == pubkey
                    || (!pubkey_is_full(&c.public_key) && c.public_key[..8] == pubkey[..8]))
        };
        let mut stored = if let Some((c, _, _)) = heard_contacts.iter().find(|(c, _, _)| matches(c))
        {
            let mut s = c.clone();
            s.public_key = pubkey; // upgrade prefix-only key to the full claim key
            s
        } else {
            StoredContact {
                public_key: pubkey,
                name: format!("Node-{:02X}{:02X}", pubkey[0], pubkey[1]),
                role: node_role_to_u8(NodeRole::Repeater),
                favorite: false,
                saved: true,
                claimed: admin.password(&pubkey).is_some(),
                deleted: false,
                rssi_dbm: 0,
                snr_x10: 0,
                hops: 0,
                last_seen_ts: 0,
                location_e6: None,
            }
        };
        if let Some(name) = learned_name {
            if !name.trim().is_empty() {
                stored.name = name;
            }
        }
        if let Some(pos) = learned_pos {
            stored.location_e6 = Some(pos);
        }
        stored.claimed = stored.claimed || admin.password(&pubkey).is_some();
        if let Some(entry) = heard_contacts
            .iter_mut()
            .find(|(c, _, _)| matches(c))
        {
            entry.0 = stored.clone();
            entry.1 = stored_contact_to_item(&stored);
        } else if heard_contacts.len() < 128 || evict_stalest_disposable(heard_contacts) {
            let item = stored_contact_to_item(&stored);
            heard_contacts.push((stored.clone(), item, Some(now)));
        } else {
            println!("admin: learned contact not added — heard window full of claimed/favorite rows");
        }
        match contact_store.upsert(kv, &stored) {
            Ok(()) => println!(
                "admin: learned '{}' for {:02x}{:02x}{:02x}{:02x}… persisted",
                stored.name, pubkey[0], pubkey[1], pubkey[2], pubkey[3]
            ),
            Err(e) => println!("admin: learned contact flash write failed ({e:?})"),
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
        admin::sync_claimed_list(ui, heard_contacts, &admin.claims);
    }
}

pub(crate) fn pubkey_is_full(pk: &[u8; 32]) -> bool {
    metis_mesh_core::contact_keys::pubkey_is_full(pk)
}

pub(crate) fn stored_contact_to_item(c: &StoredContact) -> ContactItem {
    let (kind_label, kind_index) = match c.role {
        1 => ("Repeater", 1),
        2 => ("Room", 2),
        _ => ("Companion", 0),
    };
    let (has_gps, lat, lon) = match c.location_e6 {
        Some((la, lo)) => (true, la as f32 / 1_000_000.0, lo as f32 / 1_000_000.0),
        None => (false, 0.0, 0.0),
    };
    let node_id = c.node_id();
    let snr = if c.rssi_dbm == 0 && c.snr_x10 == 0 {
        SharedString::from("--")
    } else {
        format_snr_x10(c.snr_x10)
    };
    ContactItem {
        node_id,
        pubkey_prefix: SharedString::from(
            metis_mesh_core::contact_keys::pubkey_prefix_hex(&c.public_key).as_str(),
        ),
        name: SharedString::from(c.name.as_str()),
        avatar: SharedString::from(avatar_glyph(&c.name).as_str()),
        accent: rgb_color_u32(accent_rgb(node_id as u32)),
        kind_label: SharedString::from(kind_label),
        kind_index,
        favorite: c.favorite,
        saved: c.saved,
        claimed: c.claimed,
        rssi: i32::from(c.rssi_dbm),
        snr,
        hops: i32::from(c.hops),
        last_heard: SharedString::from(if c.rssi_dbm == 0 { "saved" } else { "heard" }),
        has_gps,
        lat,
        lon,
    }
}

pub(crate) fn sync_contacts_to_ui(
    ui: &MetisMeshWindow,
    heard_contacts: &[(StoredContact, ContactItem, Option<Instant>)],
    filter_idx: i32,
    sort_idx: i32,
    search_query: &str,
    page: &mut usize,
) {
    let q_lower = search_query.trim().to_ascii_lowercase();
    let mut matching: alloc::vec::Vec<usize> = heard_contacts
        .iter()
        .enumerate()
        .filter(|(_, (c, _, _))| {
            let cat_ok = match filter_idx {
                1 => c.role == 1,             // Repeaters
                2 => c.role == 0,             // Companions
                3 => c.role == 2,             // Rooms
                4 => c.favorite,              // Favorites
                5 => c.location_e6.is_some(), // Has Location
                6 => c.hops == 0,             // Direct 0-Hop
                _ => true,                    // All
            };
            if !cat_ok {
                return false;
            }
            if q_lower.is_empty() {
                true
            } else {
                c.name.to_ascii_lowercase().contains(&q_lower)
            }
        })
        .map(|(i, _)| i)
        .collect();

    matching.sort_by(|&a, &b| {
        let ca = &heard_contacts[a].0;
        let cb = &heard_contacts[b].0;
        match sort_idx {
            1 | 2 => cb.last_seen_ts.cmp(&ca.last_seen_ts), // Recently Heard / Recent Msg
            3 => cb
                .rssi_dbm
                .cmp(&ca.rssi_dbm)
                .then_with(|| ca.hops.cmp(&cb.hops)), // Strongest/Nearest
            4 => ca
                .hops
                .cmp(&cb.hops)
                .then_with(|| cb.rssi_dbm.cmp(&ca.rssi_dbm)), // Fewest Hops
            _ => ca
                .name
                .to_ascii_lowercase()
                .cmp(&cb.name.to_ascii_lowercase()), // Name A-Z
        }
    });

    let total = matching.len();
    let page_count = ((total + CONTACTS_PAGE_SIZE - 1) / CONTACTS_PAGE_SIZE).max(1);
    if *page >= page_count {
        *page = page_count - 1;
    }
    let start = *page * CONTACTS_PAGE_SIZE;
    let end = (start + CONTACTS_PAGE_SIZE).min(total);
    let page_items: alloc::vec::Vec<ContactItem> = matching[start..end]
        .iter()
        .map(|&idx| heard_contacts[idx].1.clone())
        .collect();

    ui.set_total_contacts(total as i32);
    ui.set_contacts_page_index(*page as i32);
    ui.set_contacts_page_count(page_count as i32);
    ui.set_contacts(ModelRc::new(VecModel::from(page_items)));
}

/// True for Discover fallback labels like `Node-AD412ECC` (no Advert name yet).
pub(crate) fn is_placeholder_node_name(name: &str) -> bool {
    let rest = match name.strip_prefix("Node-") {
        Some(r) if !r.is_empty() => r,
        _ => return false,
    };
    rest.len() <= 16 && rest.chars().all(|c| c.is_ascii_hexdigit())
}

/// Best known display name for a pubkey prefix / full key from contacts (skip placeholders).
pub(crate) fn resolve_contact_name(
    heard: &[(StoredContact, ContactItem, Option<Instant>)],
    prefix: &[u8; 8],
    full: Option<&[u8; 32]>,
) -> Option<alloc::string::String> {
    heard
        .iter()
        .find(|(c, _, _)| {
            !c.deleted
                && (full.is_some_and(|pk| c.public_key == *pk)
                    || c.public_key[..8] == *prefix)
        })
        .map(|(c, _, _)| c.name.clone())
        .filter(|n| !n.is_empty() && !is_placeholder_node_name(n))
}

/// Parses a 64-hex-character Ed25519 public key, or derives a deterministic 32-byte key from
/// `raw_key` + `raw_name` if the user entered a short label/prefix.
pub(crate) fn parse_or_derive_pubkey(raw_key: &str, raw_name: &str) -> [u8; 32] {
    // Stack-only hex filter: count every hex digit but keep at most 64 (a
    // valid key has exactly 64, so longer inputs fall through to the hash).
    let mut hex_chars = [0u8; 64];
    let mut hex_count = 0usize;
    for b in raw_key.bytes().filter(|b| b.is_ascii_hexdigit()) {
        if hex_count < hex_chars.len() {
            hex_chars[hex_count] = b;
        }
        hex_count += 1;
    }
    if hex_count == 64 {
        let mut out = [0u8; 32];
        let hex_val = |b: u8| -> u8 {
            match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                b'A'..=b'F' => b - b'A' + 10,
                _ => 0,
            }
        };
        for i in 0..32 {
            out[i] = (hex_val(hex_chars[2 * i]) << 4) | hex_val(hex_chars[2 * i + 1]);
        }
        return out;
    }
    let mut out = [0u8; 32];
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in raw_key
        .bytes()
        .chain(core::iter::once(0xFF))
        .chain(raw_name.bytes())
    {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    for chunk in out.chunks_mut(8) {
        chunk.copy_from_slice(&h.to_le_bytes());
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    }
    out
}

/// Appends `contact` to the SD contact archive when `save_to_sd` is on and a
/// card is mounted. Errors are logged (never silent, never fatal).
#[inline(never)]
pub(crate) fn archive_contact_if_enabled(
    ui: &MetisMeshWindow,
    sd: &mut Option<sd::SdService>,
    archive: &mut SdAppendCursor,
    contact: &StoredContact,
) {
    if !ui.get_save_to_sd() {
        return;
    }
    if let Some(service) = sd.as_mut().filter(|s| s.is_mounted()) {
        if let Err(e) = archive.append_contact(service, contact) {
            println!("Metis Mesh OS: SD contact archive append failed ({e:?})");
        }
    }
}