//! Device Info overlay + Admin app UI pump (claim/unclaim, callbacks, outcomes).

use alloc::format;
use alloc::rc::Rc;

use core::cell::{Cell, RefCell};

use embassy_time::Instant;
use esp_hal::rng::Rng;
use esp_println::println;
use metis_mesh_core::avatar::{accent_rgb, avatar_glyph};
use metis_mesh_core::identity::{bytes_to_hex_upper, NodeIdentity};
use metis_mesh_core::meshcore::DedupCache;
use metis_mesh_core::records::StoredContact;
use metis_mesh_ui::passphrase::{self as passphrase_ui, EntrySlot, Purpose};
use metis_mesh_ui::{ContactItem, MetisMeshWindow};
use slint::SharedString;

use crate::admin;
use crate::contacts::{persist_learned_contact, pubkey_is_full};
use crate::discover::{self, DiscoverEntry};
use crate::history::SdAppendCursor;
use crate::radio::{self, Sx1262Radio};
use crate::sd;
use crate::show_toast;
use crate::storage::{ContactStore, InternalFlash};
use crate::terminal::{handle_terminal, TerminalEvents, TerminalState};
use crate::chat_ui::{format_snr_x10, rgb_color_u32};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum InfoAction {
    Add,
    Favorite,
    Claim,
    Unclaim,
}

/// Drains Device Info + Admin callbacks outside the async main future (Xtensa L32R hygiene).
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn pump_device_info_and_admin(
    ui: &MetisMeshWindow,
    identity: &NodeIdentity,
    kv: &mut InternalFlash,
    rng: &mut Rng,
    radio: &mut Option<Sx1262Radio>,
    dedup: &mut DedupCache<64>,
    tx_flood_total: &mut i32,
    airtime: &mut radio::AirtimeTracker,
    wall_clock: Option<(u32, Instant, u8)>,
    our_loc: Option<(i32, i32)>,
    admin: &mut admin::AdminState,
    admin_events: &admin::AdminEvents,
    pending_info_open: &RefCell<Option<alloc::string::String>>,
    pending_info_action: &Cell<Option<InfoAction>>,
    claim_target: &Cell<Option<[u8; 32]>>,
    passphrase: &EntrySlot,
    device_info_node: &mut Option<alloc::string::String>,
    heard_contacts: &mut alloc::vec::Vec<(StoredContact, ContactItem, Option<Instant>)>,
    discover_results: &[DiscoverEntry],
    contact_store: &mut ContactStore,
    sd: &mut Option<sd::SdService>,
    sd_contact_archive: &mut SdAppendCursor,
    contacts_filter: i32,
    contacts_sort: i32,
    contacts_search: &str,
    contacts_page: &mut usize,
    discover_repeaters_only: bool,
    discover_scanning: bool,
    discover_countdown: i32,
    admin_was_open: &mut bool,
    pending_claim_prefix: &mut Option<[u8; 8]>,
    terminal_events: &TerminalEvents,
    terminal_state: &mut TerminalState,
) -> bool {
    let mut claims_dirty = false;
    if let Some(prefix) = pending_info_open.borrow_mut().take() {
        let from_discover = ui.get_active_app().as_str() == "market"
            && ui.get_market_active_app_id().as_str() == "discover";
        if fill_device_info(ui, heard_contacts, discover_results, &prefix, from_discover) {
            *device_info_node = Some(prefix);
            ui.set_device_info_open(true);
        } else {
            show_toast(ui, "warn", "Device Info", "Node is no longer available");
        }
    }
    let mut info_add_fav: Option<bool> = None;
    let info_id = device_info_node.clone();
    if let (Some(action), Some(prefix)) = (pending_info_action.take(), info_id.clone()) {
        match action {
            InfoAction::Add => info_add_fav = Some(false),
            InfoAction::Favorite => info_add_fav = Some(true),
            InfoAction::Claim => {
                if let Some((pk, needs_add)) =
                    begin_claim(ui, heard_contacts, discover_results, &prefix, pending_claim_prefix)
                {
                    if needs_add {
                        info_add_fav = Some(false);
                    }
                    claim_target.set(Some(pk));
                    *device_info_node = None;
                    ui.set_device_info_open(false);
                    passphrase_ui::open(ui, passphrase, Purpose::ClaimAdmin);
                }
            }
            InfoAction::Unclaim => {
                let parsed = metis_mesh_core::contact_keys::parse_pubkey_prefix_hex(&prefix);
                let pk = parsed.and_then(|p| {
                    heard_contacts
                        .iter()
                        .find(|(c, _, _)| !c.deleted && c.public_key[..8] == p)
                        .map(|(c, _, _)| c.public_key)
                });
                if let Some(pk) = pk {
                    match set_claim_state(
                        admin, ui, identity, kv, rng, heard_contacts, contact_store, &pk, None,
                    ) {
                        Ok(name) => show_toast(ui, "info", "Unclaimed", &name),
                        Err(e) => show_toast(ui, "error", "Unclaim failed", e),
                    }
                    claims_dirty = true;
                }
            }
        }
    }
    if let (Some(fav), Some(prefix)) = (info_add_fav, info_id) {
        discover::handle_discover_add_or_fav(
            ui,
            &prefix,
            fav,
            discover_results,
            heard_contacts,
            contact_store,
            kv,
            sd,
            sd_contact_archive,
            contacts_filter,
            contacts_sort,
            contacts_search,
            contacts_page,
            discover_repeaters_only,
            discover_scanning,
            discover_countdown,
        );
        claims_dirty = true;
    }

    if admin_events.forget.take() {
        if let Some(pk) = admin.take_selected(ui) {
            match set_claim_state(
                admin, ui, identity, kv, rng, heard_contacts, contact_store, &pk, None,
            ) {
                Ok(_) => show_toast(ui, "info", "Admin", "Password forgotten, node unclaimed"),
                Err(e) => show_toast(ui, "error", "Admin", e),
            }
            ui.set_admin_screen(0);
            claims_dirty = true;
        }
    }
    admin_pump(
        ui,
        identity,
        radio,
        dedup,
        tx_flood_total,
        airtime,
        wall_clock,
        our_loc,
        admin,
        admin_events,
        heard_contacts,
        terminal_events,
        terminal_state,
    );
    claims_dirty |= apply_admin_outcomes(
        ui,
        identity,
        kv,
        rng,
        admin,
        heard_contacts,
        contact_store,
        sd,
        sd_contact_archive,
        contacts_filter,
        contacts_sort,
        contacts_search,
        contacts_page,
    );
    // Timeouts finish here; LoRa replies are finished in the main loop after RX.
    claims_dirty |= complete_claim_verify(
        ui, identity, kv, rng, admin, claim_target, passphrase, heard_contacts, contact_store,
    );
    let admin_open_now = ui.get_active_app().as_str() == "admin";
    if admin_open_now && !*admin_was_open {
        ui.set_admin_screen(0);
        admin::sync_claimed_list(ui, heard_contacts, &admin.claims);
    }
    *admin_was_open = admin_open_now;
    claims_dirty
}

#[inline(never)]
pub(crate) fn wire_info_admin_callbacks(
    ui: &MetisMeshWindow,
    info_open: &Rc<RefCell<Option<alloc::string::String>>>,
    info_action: &Rc<Cell<Option<InfoAction>>>,
    ev: &Rc<admin::AdminEvents>,
) {
    let c = info_open.clone();
    ui.on_open_device_info(move |prefix| {
        *c.borrow_mut() = Some(alloc::string::String::from(prefix.as_str()));
    });
    ui.on_device_info_add(crate::intent!(info_action, Some(InfoAction::Add)));
    ui.on_device_info_toggle_favorite(crate::intent!(
        info_action,
        Some(InfoAction::Favorite)
    ));
    let c = info_action.clone();
    ui.on_device_info_claim(move || c.set(Some(InfoAction::Claim)));
    let c = info_action.clone();
    ui.on_device_info_unclaim(move || c.set(Some(InfoAction::Unclaim)));

    let e = ev.clone();
    ui.on_admin_select_claimed(move |id| e.select.set(Some(id)));
    let e = ev.clone();
    ui.on_admin_connect_saved(move || e.connect.set(Some(true)));
    let e = ev.clone();
    ui.on_admin_connect_blank(move || e.connect.set(Some(false)));
    let e = ev.clone();
    ui.on_admin_forget_password(move || e.forget.set(true));
    let e = ev.clone();
    ui.on_admin_open_section(move |s| e.section.set(Some(s)));
    let e = ev.clone();
    ui.on_admin_refresh_section(move || e.refresh.set(true));
    let e = ev.clone();
    ui.on_admin_send_radio_cmd(move |cmd| {
        *e.cli.borrow_mut() = Some((admin::CliKind::Radio, alloc::string::String::from(cmd.as_str())));
    });
    let e = ev.clone();
    ui.on_admin_confirm_reboot(move || {
        *e.cli.borrow_mut() = Some((admin::CliKind::Reboot, alloc::string::String::from("reboot")));
    });
    let e = ev.clone();
    ui.on_admin_setperm(move |cmd| {
        *e.cli.borrow_mut() = Some((admin::CliKind::Perm, alloc::string::String::from(cmd.as_str())));
    });
    let e = ev.clone();
    ui.on_admin_copy_pubkey(move || e.copy_pubkey.set(true));
    let e = ev.clone();
    ui.on_admin_set_position(move || e.set_position.set(true));
    let e = ev.clone();
    ui.on_admin_path_direct(move |on| e.path_direct.set(Some(on)));
    let e = ev.clone();
    ui.on_admin_apply_position(move |lat, lon| {
        *e.apply_position.borrow_mut() =
            Some((alloc::string::String::from(lat.as_str()), alloc::string::String::from(lon.as_str())));
    });
    let e = ev.clone();
    ui.on_admin_apply_radio(move |freq, bw, sf, cr, tx, repeat| {
        *e.apply_radio.borrow_mut() = Some(admin::RadioApply {
            freq: alloc::string::String::from(freq.as_str()),
            bw: alloc::string::String::from(bw.as_str()),
            sf: alloc::string::String::from(sf.as_str()),
            cr: alloc::string::String::from(cr.as_str()),
            tx: alloc::string::String::from(tx.as_str()),
            repeat,
        });
    });
    let e = ev.clone();
    ui.on_admin_apply_preset(move |name| {
        *e.apply_preset.borrow_mut() = Some(alloc::string::String::from(name.as_str()));
    });
    let e = ev.clone();
    ui.on_admin_change_admin_password(move |pw| {
        *e.password_change.borrow_mut() = Some((true, alloc::string::String::from(pw.as_str())));
    });
    let e = ev.clone();
    ui.on_admin_change_guest_password(move |pw| {
        *e.password_change.borrow_mut() = Some((false, alloc::string::String::from(pw.as_str())));
    });
    let e = ev.clone();
    ui.on_admin_confirm_save_password(move || e.confirm_save_password.set(true));
    let e = ev.clone();
    ui.on_admin_neighbor_remove(move |prefix| {
        *e.neighbor_remove.borrow_mut() = Some(alloc::string::String::from(prefix.as_str()));
    });
    let e = ev.clone();
    ui.on_admin_discover_neighbors(move || e.discover_neighbors.set(true));
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn admin_pump(
    ui: &MetisMeshWindow,
    identity: &NodeIdentity,
    radio: &mut Option<Sx1262Radio>,
    dedup: &mut DedupCache<64>,
    tx_flood_total: &mut i32,
    airtime: &mut radio::AirtimeTracker,
    wall_clock: Option<(u32, Instant, u8)>,
    our_loc: Option<(i32, i32)>,
    admin: &mut admin::AdminState,
    events: &admin::AdminEvents,
    heard: &[(StoredContact, ContactItem, Option<Instant>)],
    terminal_events: &TerminalEvents,
    terminal_state: &mut TerminalState,
) {
    let wall_unix = wall_clock.map(|(base, at, _)| base.saturating_add(at.elapsed().as_secs() as u32));
    let mut link = admin::Link {
        ui,
        identity,
        radio,
        dedup,
        tx_flood_total,
        airtime,
        wall_unix,
        our_loc,
    };
    admin.drain(events, &mut link, heard);
    handle_terminal(ui, terminal_events, terminal_state, admin, &mut link, heard, wall_unix);
}

/// Persists or aborts a Claim after AnonReq password verification completes.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn complete_claim_verify(
    ui: &MetisMeshWindow,
    identity: &NodeIdentity,
    kv: &mut InternalFlash,
    rng: &mut Rng,
    admin: &mut admin::AdminState,
    claim_target: &Cell<Option<[u8; 32]>>,
    passphrase: &EntrySlot,
    heard_contacts: &mut [(StoredContact, ContactItem, Option<Instant>)],
    contact_store: &mut ContactStore,
) -> bool {
    let Some(outcome) = admin.take_claim_outcome() else {
        return false;
    };
    let _ = claim_target.take();
    let mut dirty = false;
    match outcome {
        admin::ClaimOutcome::Verified { pubkey, password } => {
            match set_claim_state(
                admin,
                ui,
                identity,
                kv,
                rng,
                heard_contacts,
                contact_store,
                &pubkey,
                Some(&password),
            ) {
                Ok(name) => {
                    show_toast(ui, "success", "Claimed", &name);
                    ui.set_admin_screen(0);
                }
                Err(e) => show_toast(ui, "error", "Claim failed", e),
            }
            dirty = true;
        }
        admin::ClaimOutcome::Failed(msg) => {
            show_toast(ui, "error", "Claim failed", msg);
        }
    }
    passphrase_ui::close(ui, passphrase);
    dirty
}

/// Persists what Admin learned from the repeater: real name/position become
/// stored contacts (replacing `Node-XXXX`), and a verified new admin password
/// replaces the saved claim credential.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_admin_outcomes(
    ui: &MetisMeshWindow,
    identity: &NodeIdentity,
    kv: &mut InternalFlash,
    rng: &mut Rng,
    admin: &mut admin::AdminState,
    heard_contacts: &mut alloc::vec::Vec<(StoredContact, ContactItem, Option<Instant>)>,
    contact_store: &mut ContactStore,
    sd: &mut Option<sd::SdService>,
    sd_contact_archive: &mut SdAppendCursor,
    contacts_filter: i32,
    contacts_sort: i32,
    contacts_search: &str,
    contacts_page: &mut usize,
) -> bool {
    let mut changed = false;
    for outcome in admin.take_outcomes() {
        match outcome {
            admin::AdminOutcome::ContactNameLearned { pubkey, name } => {
                changed = true;
                persist_learned_contact(
                    ui,
                    kv,
                    admin,
                    heard_contacts,
                    contact_store,
                    sd,
                    sd_contact_archive,
                    contacts_filter,
                    contacts_sort,
                    contacts_search,
                    contacts_page,
                    &pubkey,
                    Some(name),
                    None,
                );
            }
            admin::AdminOutcome::ContactPositionLearned { pubkey, lat_e6, lon_e6 } => {
                changed = true;
                persist_learned_contact(
                    ui,
                    kv,
                    admin,
                    heard_contacts,
                    contact_store,
                    sd,
                    sd_contact_archive,
                    contacts_filter,
                    contacts_sort,
                    contacts_search,
                    contacts_page,
                    &pubkey,
                    None,
                    Some((lat_e6, lon_e6)),
                );
            }
            admin::AdminOutcome::AdminPasswordChanged { pubkey, new_password } => {
                match set_claim_state(
                    admin,
                    ui,
                    identity,
                    kv,
                    rng,
                    heard_contacts,
                    contact_store,
                    &pubkey,
                    Some(&new_password),
                ) {
                    Ok(_) => {
                        changed = true;
                        show_toast(ui, "success", "Admin", "Saved login updated to new password")
                    }
                    Err(e) => show_toast(ui, "error", "Admin", e),
                }
            }
        }
    }
    changed
}

/// Resolves the full public key for a claim. `Some((pk, needs_add))` when claimable.
/// Prefers a Discover/advert full key over a prefix-only saved contact.
///
/// When only the 8-byte prefix is known (Discover RESP heard, no advert yet), the
/// claim cannot start — ECDH needs the full key. The prefix is then stored in
/// `pending_prefix` and the main loop opens the password prompt automatically
/// when the node's advert (which always carries the full key) arrives.
#[inline(never)]
fn begin_claim(
    ui: &MetisMeshWindow,
    heard: &[(StoredContact, ContactItem, Option<Instant>)],
    discover: &[DiscoverEntry],
    prefix_hex: &str,
    pending_prefix: &mut Option<[u8; 8]>,
) -> Option<([u8; 32], bool)> {
    let prefix = metis_mesh_core::contact_keys::parse_pubkey_prefix_hex(prefix_hex)?;
    let known = heard
        .iter()
        .find(|(c, _, _)| !c.deleted && c.public_key[..8] == prefix)
        .map(|(c, _, _)| c.public_key);
    let disc = discover.iter().find(|e| {
        e.pubkey_prefix == prefix
            || known
                .as_ref()
                .is_some_and(|k| k[..8] == e.pubkey_prefix)
    });
    let full = disc
        .and_then(|e| e.full_pubkey)
        .or_else(|| known.filter(pubkey_is_full));
    match full {
        Some(pk) => Some((pk, known.is_none())),
        None => {
            let prefix = disc.map(|e| e.pubkey_prefix).or_else(|| {
                known.map(|k| {
                    let mut p = [0u8; 8];
                    p.copy_from_slice(&k[..8]);
                    p
                })
            });
            if let Some(p) = prefix {
                *pending_prefix = Some(p);
                println!(
                    "admin: claim deferred for {:02x}{:02x}{:02x}{:02x}… — waiting for advert (full key)",
                    p[0], p[1], p[2], p[3]
                );
            }
            show_toast(
                ui,
                "warn",
                "Claim",
                "Waiting for this node's advert — password prompt opens when heard.",
            );
            None
        }
    }
}

/// Finds a live contact by exact key, or upgrades a prefix-only placeholder to `full_pk`.
/// Never matches a different full key that only shares the 8-byte prefix (impersonation).
fn find_contact_mut<'a>(
    heard: &'a mut [(StoredContact, ContactItem, Option<Instant>)],
    full_pk: &[u8; 32],
) -> Option<&'a mut (StoredContact, ContactItem, Option<Instant>)> {
    use metis_mesh_core::contact_keys::{keys_match_secure, KeyMatch};
    if let Some(i) = heard.iter().position(|(c, _, _)| {
        keys_match_secure(&c.public_key, full_pk) == Some(KeyMatch::Exact)
    }) {
        return heard.get_mut(i);
    }
    let i = heard.iter().position(|(c, _, _)| {
        keys_match_secure(&c.public_key, full_pk) == Some(KeyMatch::PrefixUpgrade)
    })?;
    let slot = heard.get_mut(i)?;
    slot.0.public_key = *full_pk;
    Some(slot)
}

/// Claims (`password = Some`) or unclaims (`None`) a node: updates the encrypted claim table,
/// the contact's `claimed` bit and flash. Returns the contact name.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn set_claim_state(
    admin: &mut admin::AdminState,
    ui: &MetisMeshWindow,
    identity: &NodeIdentity,
    kv: &mut InternalFlash,
    rng: &mut Rng,
    heard: &mut [(StoredContact, ContactItem, Option<Instant>)],
    contact_store: &mut ContactStore,
    pk: &[u8; 32],
    password: Option<&str>,
) -> Result<alloc::string::String, &'static str> {
    let mut salt = [0u8; 1];
    rng.read(&mut salt);
    match password {
        Some(p) => {
            if find_contact_mut(heard, pk).is_none() {
                return Err("Contact no longer exists");
            }
            admin.set_claim(kv, identity, *pk, p, salt[0])?;
        }
        None => {
            // Forget/unclaim: match exact or prefix so prefix-only rows clear too.
            let matched_pk = heard
                .iter()
                .find(|(c, _, _)| metis_mesh_core::contact_keys::keys_match_secure(&c.public_key, pk).is_some())
                .map(|(c, _, _)| c.public_key)
                .unwrap_or(*pk);
            admin.remove_claim(kv, identity, &matched_pk, salt[0])?;
            // Also drop any claim blob keyed by the caller pk if different.
            if matched_pk != *pk {
                let _ = admin.remove_claim(kv, identity, pk, salt[0].wrapping_add(1));
            }
            if admin.selected == Some(matched_pk) || admin.selected == Some(*pk) {
                admin.take_selected(ui);
                ui.set_admin_screen(0);
            }
        }
    }
    let contact = mark_claimed(heard, pk, password.is_some());
    if let Some(c) = &contact {
        let _ = contact_store.upsert(kv, c);
        println!(
            "admin: {} '{}' key={:02x}{:02x}{:02x}{:02x}…",
            if password.is_some() { "claimed" } else { "unclaimed" },
            c.name,
            c.public_key[0],
            c.public_key[1],
            c.public_key[2],
            c.public_key[3]
        );
    }
    Ok(contact.map(|c| c.name).unwrap_or_default())
}

#[inline(never)]
pub(crate) fn refresh_claim_views(
    ui: &MetisMeshWindow,
    heard: &[(StoredContact, ContactItem, Option<Instant>)],
    discover: &[DiscoverEntry],
    claims: &[metis_mesh_core::claim_store::ClaimEntry],
    info_node: Option<&str>,
    repeaters_only: bool,
    scanning: bool,
    countdown: i32,
) {
    discover::sync_discover_to_ui(ui, discover, heard, repeaters_only, scanning, countdown);
    admin::sync_claimed_list(ui, heard, claims);
    if ui.get_device_info_open() {
        if let Some(prefix) = info_node {
            let from_discover = ui.get_active_app().as_str() == "market"
                && ui.get_market_active_app_id().as_str() == "discover";
            fill_device_info(ui, heard, discover, prefix, from_discover);
        }
    }
}

/// Sets/clears the `claimed` bit on a live contact (and its UI row); returns the record to persist.
fn mark_claimed(
    heard: &mut [(StoredContact, ContactItem, Option<Instant>)],
    pk: &[u8; 32],
    claimed: bool,
) -> Option<StoredContact> {
    let slot = find_contact_mut(heard, pk)?;
    slot.0.claimed = claimed;
    slot.1.claimed = claimed;
    if claimed {
        slot.0.saved = true;
        slot.1.saved = true;
    }
    Some(slot.0.clone())
}

fn fmt_deg_e6(v: i32) -> alloc::string::String {
    let a = i64::from(v).abs();
    format!("{}{}.{:04}", if v < 0 { "-" } else { "" }, a / 1_000_000, (a % 1_000_000) / 100)
}

/// Fills the Device Info overlay from a saved contact or a live Discover hit.
#[inline(never)]
fn fill_device_info(
    ui: &MetisMeshWindow,
    heard: &[(StoredContact, ContactItem, Option<Instant>)],
    discover: &[DiscoverEntry],
    prefix_hex: &str,
    from_discover: bool,
) -> bool {
    let Some(prefix) = metis_mesh_core::contact_keys::parse_pubkey_prefix_hex(prefix_hex) else {
        return false;
    };
    let key_hex = |pk: &[u8; 32]| {
        if pk[8..].iter().all(|&b| b == 0) {
            format!("{}...", bytes_to_hex_upper(&pk[..8]))
        } else {
            bytes_to_hex_upper(pk)
        }
    };
    if let Some((c, item, _)) = heard.iter().find(|(c, _, _)| !c.deleted && c.public_key[..8] == prefix) {
        ui.set_device_info_name(item.name.clone());
        ui.set_device_info_role(item.kind_label.clone());
        ui.set_device_info_pubkey_short(SharedString::from(bytes_to_hex_upper(&c.public_key[..4]).as_str()));
        ui.set_device_info_pubkey_full(SharedString::from(key_hex(&c.public_key).as_str()));
        ui.set_device_info_rssi(item.rssi);
        ui.set_device_info_snr(item.snr.clone());
        let route = if c.hops == 0 {
            alloc::string::String::from("Direct")
        } else {
            format!("{} hops", c.hops)
        };
        ui.set_device_info_route(SharedString::from(route.as_str()));
        ui.set_device_info_last_seen(item.last_heard.clone());
        let location = match c.location_e6 {
            Some((la, lo)) => format!("{}, {}", fmt_deg_e6(la), fmt_deg_e6(lo)),
            None => alloc::string::String::from("No location"),
        };
        ui.set_device_info_location(SharedString::from(location.as_str()));
        ui.set_device_info_claimed(c.claimed);
        ui.set_device_info_favorite(c.favorite);
        ui.set_device_info_saved(c.saved);
        ui.set_device_info_avatar(item.avatar.clone());
        ui.set_device_info_accent(item.accent);
    } else if let Some(e) = discover.iter().find(|e| e.pubkey_prefix == prefix) {
        let mut pk = [0u8; 32];
        match e.full_pubkey {
            Some(full) => pk = full,
            None => pk[..8].copy_from_slice(&e.pubkey_prefix),
        }
        let role = match e.role {
            1 => "Repeater",
            2 => "Room",
            3 => "Sensor",
            _ => "Companion",
        };
        ui.set_device_info_name(SharedString::from(e.name.as_str()));
        ui.set_device_info_role(SharedString::from(role));
        ui.set_device_info_pubkey_short(SharedString::from(bytes_to_hex_upper(&pk[..4]).as_str()));
        ui.set_device_info_pubkey_full(SharedString::from(key_hex(&pk).as_str()));
        ui.set_device_info_rssi(i32::from(e.rssi_dbm));
        ui.set_device_info_snr(format_snr_x10(e.local_snr_x10));
        ui.set_device_info_route(SharedString::from("Direct"));
        ui.set_device_info_last_seen(SharedString::from(
            format!("{}s ago", e.seen_at.elapsed().as_secs()).as_str(),
        ));
        ui.set_device_info_location(SharedString::from("No location"));
        ui.set_device_info_claimed(false);
        ui.set_device_info_favorite(false);
        ui.set_device_info_saved(false);
        ui.set_device_info_avatar(SharedString::from(avatar_glyph(&e.name).as_str()));
        ui.set_device_info_accent(rgb_color_u32(accent_rgb(
            metis_mesh_core::contact_keys::node_id_from_pubkey(&pk) as u32,
        )));
    } else {
        return false;
    }
    ui.set_device_info_from_discover(from_discover);
    true
}