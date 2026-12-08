//! Terminal app: local CLI + remote repeater commands via admin session.

use alloc::format;

use core::cell::{Cell, RefCell};

use metis_mesh_core::records::StoredContact;
use metis_mesh_ui::{ContactItem, MetisMeshWindow};
use slint::{ModelRc, SharedString, VecModel};

use crate::admin;
use crate::contacts::is_placeholder_node_name;

/// Terminal screen intent flags (Slint callbacks only set these; the main
/// loop's `handle_terminal` does the work).
#[derive(Default)]
pub(crate) struct TerminalEvents {
    pub(crate) select: Cell<Option<i32>>,
    pub(crate) run: RefCell<Option<alloc::string::String>>,
    pub(crate) clear: Cell<bool>,
}

/// Terminal screen state: selected target (`None` = this T-Deck) + lines.
#[derive(Default)]
pub(crate) struct TerminalState {
    pub(crate) target: Option<[u8; 32]>,
    pub(crate) lines: alloc::vec::Vec<SharedString>,
    /// Local `advert` quick command asked for a Flood advert TX.
    pub(crate) advert_request: bool,
    /// Local `reboot` quick command asked for a device restart.
    pub(crate) reboot_request: bool,
}

/// Appends terminal output (splitting multi-line replies) and syncs the model.
/// Slint has no stable in-place `VecModel` append API here, so we rebuild the
/// model from the capped `lines` buffer (at most 80 rows).
pub(crate) fn term_push(state: &mut TerminalState, ui: &MetisMeshWindow, text: &str) {
    for line in text.lines() {
        state.lines.push(SharedString::from(line));
    }
    if state.lines.len() > 80 {
        let drop = state.lines.len() - 80;
        state.lines.drain(0..drop);
    }
    ui.set_terminal_lines(ModelRc::new(VecModel::from(state.lines.clone())));
}

/// Terminal intent handler: drains async output (login results, CLI replies),
/// target switches, Clear, and command runs. Local commands answer from this
/// device's real state; remote commands go through [`admin::AdminState::terminal_command`],
/// which logs in with the saved admin password when needed.
#[inline(never)]
pub(crate) fn handle_terminal(
    ui: &MetisMeshWindow,
    ev: &TerminalEvents,
    state: &mut TerminalState,
    admin: &mut admin::AdminState,
    link: &mut admin::Link<'_, '_, '_, 64>,
    heard: &[(StoredContact, ContactItem, Option<embassy_time::Instant>)],
    wall_unix: Option<u32>,
) {
    for line in admin.take_terminal_lines() {
        term_push(state, ui, &line);
    }
    if ev.clear.take() {
        state.lines.clear();
        ui.set_terminal_lines(ModelRc::new(VecModel::from(
            alloc::vec::Vec::<SharedString>::new(),
        )));
    }
    if let Some(id) = ev.select.take() {
        if id == 0 {
            state.target = None;
            term_push(state, ui, "— This T-Deck (local) —");
        } else {
            let pk = admin.pubkey_for_node_id(id).or_else(|| {
                heard
                    .iter()
                    .find(|(c, item, _)| !c.deleted && c.claimed && item.node_id == id)
                    .map(|(c, _, _)| c.public_key)
            });
            match pk {
                Some(pk) => {
                    state.target = Some(pk);
                    let name = heard
                        .iter()
                        .find(|(c, _, _)| {
                            !c.deleted
                                && metis_mesh_core::contact_keys::keys_match_secure(&c.public_key, &pk).is_some()
                                && !is_placeholder_node_name(&c.name)
                        })
                        .map(|(c, _, _)| c.name.clone())
                        .unwrap_or_else(|| format!("Node-{:02X}{:02X}", pk[0], pk[1]));
                    term_push(
                        state,
                        ui,
                        &format!("— {name} (claimed) — first command logs in with the saved admin password"),
                    );
                }
                None => term_push(state, ui, "That device is no longer claimed."),
            }
        }
    }
    let cmd = ev.run.borrow_mut().take();
    if let Some(cmd) = cmd {
        let cmd = cmd.trim();
        if cmd.is_empty() {
            return;
        }
        term_push(state, ui, &format!("> {cmd}"));
        match state.target {
            None => local_terminal_cmd(ui, state, cmd, heard, wall_unix, *link.tx_flood_total),
            Some(pk) => admin.terminal_command(link, pk, cmd),
        }
    }
}

/// Answers a Terminal command from this device's own state (no radio TX).
#[inline(never)]
pub(crate) fn local_terminal_cmd(
    ui: &MetisMeshWindow,
    state: &mut TerminalState,
    cmd: &str,
    heard: &[(StoredContact, ContactItem, Option<embassy_time::Instant>)],
    wall_unix: Option<u32>,
    tx_flood_total: i32,
) {
    match cmd.to_ascii_lowercase().as_str() {
        "help" => {
            term_push(state, ui, "Local commands: help, ver, status, clock, neighbors, get radio, stats");
            term_push(state, ui, "Claimed target: any repeater CLI (get radio, get name, stats, clock, ver…)");
        }
        "ver" => term_push(
            state,
            ui,
            &format!(
                "{} · Metis Mesh OS v{} · ESP32-S3 · SX1262",
                ui.get_node_name(),
                env!("CARGO_PKG_VERSION")
            ),
        ),
        "status" => term_push(
            state,
            ui,
            &format!(
                "{} · Battery {}% · {} nodes heard · {} repeaters",
                ui.get_node_name(),
                ui.get_battery_pct().clamp(0, 100),
                ui.get_nodes_heard(),
                ui.get_repeaters_heard()
            ),
        ),
        "clock" => match wall_unix {
            Some(ts) => term_push(state, ui, &format!("Unix {ts} (GPS-synced clock)")),
            None => term_push(state, ui, "Clock not synced yet — waiting for a GPS fix"),
        },
        "neighbors" | "neighbours" => {
            let mut shown = 0;
            for (c, _, _) in heard.iter().filter(|(c, _, _)| !c.deleted) {
                if shown >= 8 {
                    break;
                }
                term_push(
                    state,
                    ui,
                    &format!("{} · {} dBm · {} hop(s)", c.name, c.rssi_dbm, c.hops),
                );
                shown += 1;
            }
            if shown == 0 {
                term_push(state, ui, "No nodes heard yet.");
            }
        }
        "get radio" => term_push(
            state,
            ui,
            &format!("LoRa preset: {} (Settings → Radio)", ui.get_lora_preset()),
        ),
        "advert" => {
            state.advert_request = true;
            term_push(state, ui, "Broadcasting node advert (Flood)…");
        }
        "reboot" => {
            state.reboot_request = true;
            term_push(state, ui, "Rebooting this T-Deck…");
        }
        "stats" => term_push(
            state,
            ui,
            &format!("Flood TX packets: {tx_flood_total} · {} nodes heard", ui.get_nodes_heard()),
        ),
        other => term_push(
            state,
            ui,
            &format!("Unknown local command '{other}'. Type 'help' — repeater CLI needs a claimed target."),
        ),
    }
}