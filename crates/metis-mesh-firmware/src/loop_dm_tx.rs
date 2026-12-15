//! Outgoing companion DM TX (MeshCore direct `TxtMsg` over Flood).

use alloc::string::String;
use core::cell::RefCell;

use esp_println::println;
use metis_mesh_core::identity::NodeIdentity;
use metis_mesh_core::meshcore::{
    CliTextMsg, DedupCache, Packet, PayloadType, PeerDatagram, RouteType,
};
use metis_mesh_ui::MetisMeshWindow;

use crate::clock::WallClock;
use crate::radio::{AirtimeTracker, Sx1262Radio, TxRoute};
use crate::show_toast;

/// One deferred companion DM waiting for the main-loop radio pump.
#[derive(Clone, Debug)]
pub struct PendingDm {
    pub peer_pubkey: [u8; 32],
    pub timestamp: u32,
    pub txt_type: u8,
    pub attempt: u8,
    pub text: String,
}

/// Sends one pending companion DM as an encrypted Flood `TxtMsg`.
///
/// Deferred (not dropped) while the spectrum sweep owns the radio. Uses the same
/// ECDH + `PeerDatagram` seal shape as Admin peer text, keyed off the contact pubkey.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn pump_outgoing(
    ui: &MetisMeshWindow,
    pending_dm_tx: &RefCell<Option<PendingDm>>,
    identity: &NodeIdentity,
    spec_owns_radio: bool,
    radio: &mut Option<Sx1262Radio<'_, '_>>,
    airtime: &mut AirtimeTracker,
    dedup: &mut DedupCache<64>,
    tx_flood_total: &mut i32,
    wall_clock: WallClock,
) {
    if spec_owns_radio {
        return;
    }
    let Some(pending) = pending_dm_tx.borrow_mut().take() else {
        return;
    };

    let secret = match identity.calc_shared_secret(&pending.peer_pubkey) {
        Ok(s) => s,
        Err(_) => {
            show_toast(
                ui,
                "warn",
                "Companion DM",
                "Could not derive shared secret for contact",
            );
            return;
        }
    };

    let mut timestamp = pending.timestamp;
    if timestamp == 0 {
        let now = wall_clock.now_unix();
        if now >= 1_700_000_000 {
            timestamp = now;
        }
    }

    let msg = CliTextMsg {
        timestamp,
        txt_type: pending.txt_type,
        attempt: pending.attempt,
        message: pending.text.clone(),
    };
    let payload = PeerDatagram::seal(
        pending.peer_pubkey[0],
        identity.short_prefix(),
        &secret,
        &msg.encode(),
    )
    .encode();
    let pkt = Packet::new(RouteType::Flood, PayloadType::TxtMsg, payload);

    match crate::radio::tx_packet(
        radio,
        dedup,
        airtime,
        tx_flood_total,
        None,
        TxRoute::Flood,
        &pkt,
    ) {
        Ok(wire_len) => {
            println!(
                "Metis Mesh OS: companion DM TX {} B to {:02X?}…",
                wire_len,
                &pending.peer_pubkey[..6]
            );
        }
        Err("Radio offline") => {
            show_toast(
                ui,
                "warn",
                "Radio Offline",
                "SX1262 did not initialize at boot.",
            );
        }
        Err(e) => {
            println!("Metis Mesh OS: companion DM TX failed ({e})");
            show_toast(ui, "error", "Companion DM Failed", e);
        }
    }
}
