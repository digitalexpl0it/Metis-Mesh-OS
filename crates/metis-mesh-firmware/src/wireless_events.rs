//! Drain async events from `wireless_task` into Slint UI state.
//!
//! Split into Wi-Fi / Market / BLE / Xfer sub-handlers behind one
//! `#[inline(never)]` facade so string literals stay out of the main task's
//! Xtensa L32R literal pool.

use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;

use embassy_time::{Duration, Instant};
use esp_println::println;
use metis_mesh_core::bonds;
use metis_mesh_core::identity::NodeIdentity;
use metis_mesh_ui::{
    AppShortcut, BleDeviceItem, MetisMeshWindow, WifiNetworkItem,
};
use slint::{ModelRc, SharedString, VecModel};

use crate::apps::{self, MarketRuntime};
use crate::display::EmojiRegistry;
use crate::flash_fs::FlashFs;
use crate::history::SdAppendCursor;
use crate::maps;
use crate::ota_session::{OtaCheckResult, OtaSession};
use crate::packs;
use crate::sd::SdService;
use crate::storage::{ContactStore, InternalFlash};
use crate::transfer::TransferState;
use crate::{show_toast, wireless};

/// Number of bonded phones in an encoded bond table.
pub(crate) fn bond_count(blob: &[u8]) -> i32 {
    match bonds::decode_stored(blob) {
        Ok(records) => i32::try_from(records.len()).unwrap_or(i32::MAX),
        Err(e) => {
            println!("Metis Mesh OS: bond table unreadable ({e:?}), showing 0");
            0
        }
    }
}

fn set_market_banner(
    ui: &MetisMeshWindow,
    msg: &str,
    is_error: bool,
    market_banner_until: &mut Option<Instant>,
    visible_for: Duration,
) {
    ui.set_market_status_banner(SharedString::from(msg));
    ui.set_market_status_is_error(is_error);
    *market_banner_until = Some(Instant::now() + visible_for);
}

#[inline(never)]
fn handle_wifi_event(
    ui: &MetisMeshWindow,
    ev: wireless::WirelessEvent,
    pending_wifi_pass: &Rc<RefCell<Option<String>>>,
    wifi_connected_toast_sent: &mut bool,
) {
    match ev {
        wireless::WirelessEvent::WifiState {
            connected,
            ssid,
            status,
        } => {
            ui.set_wifi_status(SharedString::from(status.as_str()));
            if connected && !ssid.is_empty() {
                ui.set_wifi_ssid(SharedString::from(ssid.as_str()));
                if let Some(pass) = pending_wifi_pass.borrow_mut().take() {
                    ui.set_wifi_saved_passphrase(SharedString::from(pass.as_str()));
                }
                if !*wifi_connected_toast_sent {
                    *wifi_connected_toast_sent = true;
                    show_toast(ui, "success", "Wi-Fi Connected", &ssid);
                }
            } else if !connected {
                *wifi_connected_toast_sent = false;
            }
        }
        wireless::WirelessEvent::WifiScanResults(aps) => {
            ui.set_wifi_scanning(false);
            let rows: Vec<WifiNetworkItem> = aps
                .into_iter()
                .map(|ap| WifiNetworkItem {
                    ssid: SharedString::from(ap.ssid.as_str()),
                    rssi: SharedString::from(format!("{} dBm", ap.rssi).as_str()),
                    secured: ap.secured,
                })
                .collect();
            ui.set_wifi_networks(ModelRc::new(VecModel::from(rows)));
        }
        wireless::WirelessEvent::WifiError(msg) => {
            ui.set_wifi_scanning(false);
            show_toast(ui, "error", "Wi-Fi", &msg);
        }
        _ => {}
    }
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn handle_market_event(
    ui: &MetisMeshWindow,
    ev: wireless::WirelessEvent,
    market_rt: &mut MarketRuntime,
    market_banner_until: &mut Option<Instant>,
    launcher_apps: &Rc<RefCell<Vec<AppShortcut>>>,
    flash_fs: &mut FlashFs,
    kv: &mut InternalFlash,
    emoji_registry: &RefCell<EmojiRegistry>,
    sd: &mut Option<SdService>,
) {
    const BANNER_OK: Duration = Duration::from_secs(4);
    const BANNER_ERR: Duration = Duration::from_secs(6);
    match ev {
        wireless::WirelessEvent::MarketCatalog(cat) => {
            let total_apps = cat.apps.len();
            let total_packs = cat.packs.len();
            let sd_mounted = sd.as_ref().is_some_and(|s| s.is_mounted());
            market_rt.catalog = Some(cat);
            market_rt.sync_models(ui, sd_mounted);
            market_rt.enqueue_newer_updates(sd_mounted);
            market_rt.publish_updates_available(ui);
            ui.set_market_syncing(false);
            let ready = market_rt.update_queue.len();
            let blocked = market_rt.updates_blocked;
            let skipped = market_rt.updates_failed;
            let avail = slint::Model::row_count(&ui.get_market_online_apps());
            let mut msg = if ready > 0 {
                format!("Market synced: {ready} update(s) ready. Tap Updates to install.")
            } else if avail > 0 {
                format!("Market synced: {avail} item(s) available")
            } else {
                format!("Market synced: all {total_apps} app(s) + {total_packs} pack(s) up to date")
            };
            if skipped > 0 {
                msg.push_str(&format!(" · {skipped} need the microSD card"));
            }
            if blocked > 0 {
                msg.push_str(&format!(" · {blocked} need newer firmware"));
            }
            set_market_banner(ui, &msg, false, market_banner_until, BANNER_OK);
        }
        wireless::WirelessEvent::MarketDownloaded { file, bytes } => {
            let from_queue = market_rt.download_is_inflight(&file);
            if from_queue && !market_rt.updates_running {
                // Arrived after the user cancelled the update run.
                println!("Metis Mesh OS: discarding cancelled update download {file}");
                market_rt.update_inflight = None;
                ui.set_market_syncing(false);
                return;
            }
            // Bind the bytes to the signed catalog hash before any install.
            let hash_fail = if let Some(expected) = market_rt.expected_sha256_for_file(&file) {
                if !metis_mesh_core::mapp::content_sha256_matches(expected, &bytes) {
                    Some(String::from("Download hash mismatch (tampered?)"))
                } else {
                    None
                }
            } else if crate::apps::MARKET_PUBLISHER_PUBLIC_KEY.is_some() {
                // Publisher key configured: refuse installs not listed in the
                // signed catalog (no hash to check).
                Some(String::from("Download not in signed catalog"))
            } else {
                None
            };
            if let Some(msg) = hash_fail {
                println!("Metis Mesh OS: Market {msg} for {file}");
                if from_queue {
                    market_rt.updates_failed = market_rt.updates_failed.saturating_add(1);
                    market_rt.update_inflight = None;
                    if !market_rt.begin_next_update(ui) {
                        let summary = apps::update_queue_summary(market_rt);
                        ui.set_market_syncing(false);
                        set_market_banner(ui, &summary, true, market_banner_until, BANNER_ERR);
                        show_toast(ui, "error", "Metis Market", &summary);
                    }
                } else {
                    ui.set_market_syncing(false);
                    set_market_banner(ui, &msg, true, market_banner_until, BANNER_ERR);
                    show_toast(ui, "error", "Metis Market", &msg);
                }
                return;
            }
            let install_result = if packs::is_pack_download(&file) {
                let resolved = market_rt
                    .catalog_pack_for_file(&file)
                    .and_then(|e| {
                        packs::pack_kind_from_catalog(&e.kind)
                            .map(|k| (k, e.version.clone()))
                    })
                    .or_else(|| {
                        packs::pack_kind_from_file(&file).map(|k| (k, String::from("1.0.0")))
                    });
                match resolved {
                    Some((packs::PackKind::Emoji, version)) => {
                        match packs::install_downloaded_emoji(
                            &bytes,
                            &version,
                            ui.get_save_to_sd(),
                            flash_fs,
                            kv,
                            sd.as_mut(),
                        ) {
                            Ok((msg, pack)) => {
                                emoji_registry.borrow_mut().set_pack(pack);
                                ui.set_emoji_pack_loaded(true);
                                ui.set_emoji_picker_cat(0);
                                let entries = emoji_registry.borrow().picker_entries(0);
                                ui.set_emoji_picker_items(ModelRc::new(VecModel::from(entries)));
                                Ok(msg)
                            }
                            Err(e) => Err(e),
                        }
                    }
                    Some((k, version)) => packs::install_downloaded_pack(
                        &file,
                        &bytes,
                        k,
                        &version,
                        ui.get_save_to_sd(),
                        flash_fs,
                        sd.as_mut(),
                    ),
                    None => Err(String::from("Unknown pack kind")),
                }
            } else {
                apps::install_downloaded_bundle(
                    &file,
                    &bytes,
                    ui.get_save_to_sd(),
                    flash_fs,
                    sd.as_mut(),
                    &market_rt.installed,
                )
            };
            let was_pack = packs::is_pack_download(&file);
            match install_result {
                Ok(msg) => {
                    market_rt.rescan_and_sync(ui, launcher_apps, flash_fs, kv, sd.as_mut());
                    if was_pack {
                        crate::loop_storage_hotplug::refresh_installed_packs(
                            ui,
                            flash_fs,
                            ui.get_language().as_str(),
                        );
                    }
                    if from_queue {
                        market_rt.updates_applied = market_rt.updates_applied.saturating_add(1);
                        market_rt.update_inflight = None;
                        if !market_rt.begin_next_update(ui) {
                            let summary = apps::update_queue_summary(market_rt);
                            ui.set_market_syncing(false);
                            set_market_banner(
                                ui,
                                &summary,
                                market_rt.updates_failed > 0,
                                market_banner_until,
                                BANNER_OK,
                            );
                            show_toast(ui, "success", "Metis Market", &summary);
                        }
                    } else {
                        ui.set_market_syncing(false);
                        set_market_banner(ui, &msg, false, market_banner_until, BANNER_OK);
                        show_toast(ui, "success", "Metis Market", &msg);
                    }
                }
                Err(err) => {
                    if from_queue {
                        market_rt.updates_failed = market_rt.updates_failed.saturating_add(1);
                        market_rt.update_inflight = None;
                        if !market_rt.begin_next_update(ui) {
                            let summary = apps::update_queue_summary(market_rt);
                            ui.set_market_syncing(false);
                            set_market_banner(ui, &summary, true, market_banner_until, BANNER_ERR);
                            show_toast(ui, "error", "Metis Market", &summary);
                        }
                    } else {
                        ui.set_market_syncing(false);
                        set_market_banner(ui, &err, true, market_banner_until, BANNER_ERR);
                        show_toast(ui, "error", "Metis Market", &err);
                    }
                }
            }
        }
        wireless::WirelessEvent::MarketNetError(msg) => {
            ui.set_market_syncing(false);
            // A network failure during the update queue stops the whole queue:
            // the next download would hit the same outage, and leaving the
            // in-flight id set would make the app's Update button a no-op.
            let was_queued = market_rt.update_inflight.take().is_some();
            if was_queued && !market_rt.updates_running {
                // A cancelled run's last download failed; nothing left to report.
                return;
            }
            let msg = if was_queued {
                let skipped = market_rt.update_queue.len() as u32;
                market_rt.update_queue.clear();
                market_rt.updates_failed = market_rt.updates_failed.saturating_add(1 + skipped);
                market_rt.cancel_updates(ui);
                format!(
                    "{} · {msg}. Tap Sync, then Updates, to try again.",
                    apps::update_queue_summary(market_rt)
                )
            } else {
                msg
            };
            set_market_banner(ui, &msg, true, market_banner_until, BANNER_ERR);
            show_toast(ui, "error", "Metis Market", &msg);
        }
        _ => {}
    }
}

#[inline(never)]
fn handle_bt_event(ui: &MetisMeshWindow, ev: wireless::WirelessEvent) {
    match ev {
        wireless::WirelessEvent::BtState { status, connected } => {
            ui.set_bt_status(SharedString::from(status.as_str()));
            ui.set_bt_connected(connected);
        }
        wireless::WirelessEvent::BtScanResults(devs) => {
            ui.set_bt_scanning(false);
            let rows: Vec<BleDeviceItem> = devs
                .into_iter()
                .map(|d| BleDeviceItem {
                    name: SharedString::from(d.name.as_str()),
                    addr: SharedString::from(d.addr.as_str()),
                    rssi: SharedString::from(format!("{} dBm", d.rssi).as_str()),
                    companion: d.companion,
                })
                .collect();
            ui.set_bt_devices(ModelRc::new(VecModel::from(rows)));
        }
        wireless::WirelessEvent::BtError(msg) => {
            ui.set_bt_scanning(false);
            show_toast(ui, "error", "Bluetooth LE", &msg);
        }
        wireless::WirelessEvent::BtBondsChanged(blob) => {
            ui.set_bt_bond_count(bond_count(&blob));
        }
        _ => {}
    }
}

/// Drain pending wireless-task events (Wi-Fi state/scan, Market, BLE, Xfer,
/// map tiles). Out-of-line so string literals stay outside the main task's
/// Xtensa L32R literal range.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
pub(crate) fn drain_wireless_events(
    ui: &MetisMeshWindow,
    identity: &NodeIdentity,
    kv: &mut InternalFlash,
    emoji_registry: &RefCell<EmojiRegistry>,
    pending_wifi_pass: &Rc<RefCell<Option<String>>>,
    wifi_connected_toast_sent: &mut bool,
    market_rt: &mut MarketRuntime,
    market_banner_until: &mut Option<Instant>,
    launcher_apps: &Rc<RefCell<Vec<AppShortcut>>>,
    flash_fs: &mut FlashFs,
    sd: &mut Option<SdService>,
    transfer_state: &mut TransferState,
    fxfer_state: &mut crate::fxfer::FxferState,
    map_state: &mut maps::MapState,
    contact_store: &mut ContactStore,
    sd_contact_archive: &mut SdAppendCursor,
    heard_contacts: &mut Vec<(metis_mesh_core::records::StoredContact, metis_mesh_ui::ContactItem, Option<Instant>)>,
    contacts_filter: i32,
    contacts_sort: i32,
    contacts_search: &str,
    contacts_page: &mut usize,
    companion_intents_out: &mut Vec<metis_mesh_core::companion::CompanionIntent>,
    ota: &mut OtaSession,
    running_firmware_version: &str,
) {
    while let Ok(ev) = wireless::WIRELESS_EVENTS.try_receive() {
        if let wireless::WirelessEvent::BtBondsChanged(blob) = &ev {
            match crate::storage::save_ble_bonds(kv, blob) {
                Ok(()) => println!("Metis Mesh OS: BLE bonds saved ({} bytes)", blob.len()),
                Err(e) => println!("Metis Mesh OS: BLE bond save failed ({e:?})"),
            }
        }
        if let wireless::WirelessEvent::CompanionIntents(intents) = ev {
            companion_intents_out.extend(intents);
            continue;
        }
        match &ev {
            wireless::WirelessEvent::WifiState { .. }
            | wireless::WirelessEvent::WifiScanResults(_)
            | wireless::WirelessEvent::WifiError(_) => {
                handle_wifi_event(
                    ui,
                    ev,
                    pending_wifi_pass,
                    wifi_connected_toast_sent,
                );
            }
            wireless::WirelessEvent::MarketCatalog(_)
            | wireless::WirelessEvent::MarketDownloaded { .. }
            | wireless::WirelessEvent::MarketNetError(_) => {
                handle_market_event(
                    ui,
                    ev,
                    market_rt,
                    market_banner_until,
                    launcher_apps,
                    flash_fs,
                    kv,
                    emoji_registry,
                    sd,
                );
            }
            wireless::WirelessEvent::MapTileFetched { .. } => {
                if let wireless::WirelessEvent::MapTileFetched {
                    topo,
                    z,
                    x,
                    y,
                    bytes,
                } = ev
                {
                    maps::handle_map_tile_fetched(ui, map_state, sd, topo, z, x, y, &bytes);
                }
            }
            wireless::WirelessEvent::MapTilesFetchDone { .. } => {
                if let wireless::WirelessEvent::MapTilesFetchDone { ok, failed } = ev {
                    maps::handle_map_tiles_done(ui, map_state, ok, failed);
                }
            }
            wireless::WirelessEvent::HttpsPostDone { ok, status, detail } => {
                market_rt.ward_upload_busy = false;
                if *ok {
                    market_rt.app_last_error = 0;
                    market_rt.app_last_error_str.clear();
                    show_toast(
                        ui,
                        "success",
                        "Wardrive Upload",
                        &format!("Uploaded ({status})"),
                    );
                } else {
                    market_rt.app_last_error = 4;
                    market_rt.app_last_error_str = detail.clone();
                    show_toast(ui, "error", "Wardrive Upload", detail);
                }
            }
            wireless::WirelessEvent::BtState { .. }
            | wireless::WirelessEvent::BtScanResults(_)
            | wireless::WirelessEvent::BtError(_)
            | wireless::WirelessEvent::BtBondsChanged(_) => handle_bt_event(ui, ev),
            wireless::WirelessEvent::XferPeers(_)
            | wireless::WirelessEvent::XferIncoming(_, _, _)
            | wireless::WirelessEvent::XferSendResult(_, _)
            | wireless::WirelessEvent::XferState(_) => {
                crate::transfer::handle_wireless_xfer_event(
                    ui,
                    identity,
                    kv,
                    ev,
                    transfer_state,
                    contact_store,
                    sd,
                    sd_contact_archive,
                    heard_contacts,
                    contacts_filter,
                    contacts_sort,
                    contacts_search,
                    contacts_page,
                );
            }
            wireless::WirelessEvent::FxferPeers(_)
            | wireless::WirelessEvent::FxferCtrlIncoming(_, _, _)
            | wireless::WirelessEvent::FxferChunkIncoming(_)
            | wireless::WirelessEvent::FxferSendResult(_, _)
            | wireless::WirelessEvent::FxferState(_) => {
                let _ = crate::fxfer::handle_event(fxfer_state, ev, ui, sd);
            }
            // Handled above with `continue` before this match.
            wireless::WirelessEvent::CompanionIntents(_) => {}
            wireless::WirelessEvent::OtaManifest(_)
            | wireless::WirelessEvent::OtaNoPackage
            | wireless::WirelessEvent::OtaDownloadReady
            | wireless::WirelessEvent::OtaDownloadDone { .. }
            | wireless::WirelessEvent::OtaError(_) => {
                handle_ota_event(ui, ev, ota, running_firmware_version);
            }
        }
    }
}

#[inline(never)]
fn handle_ota_event(
    ui: &MetisMeshWindow,
    ev: wireless::WirelessEvent,
    ota: &mut OtaSession,
    running_firmware_version: &str,
) {
    match ev {
        wireless::WirelessEvent::OtaManifest(m) => {
            let remote = m.version.clone();
            match ota.on_manifest(m, running_firmware_version) {
                OtaCheckResult::UpToDate => {
                    println!(
                        "Metis Mesh OS: OTA check up to date (running v{running_firmware_version}, latest v{remote})"
                    );
                    ui.set_ota_update_available(false);
                    ui.set_ota_available_version(SharedString::from(""));
                    ui.set_firmware_status(SharedString::from(format!(
                        "Firmware up to date (v{running_firmware_version})."
                    )));
                    show_toast(
                        ui,
                        "success",
                        "Firmware",
                        &format!("Up to date — v{running_firmware_version}"),
                    );
                }
                OtaCheckResult::UpdateAvailable(ver) => {
                    println!(
                        "Metis Mesh OS: OTA update available v{ver} (running v{running_firmware_version})"
                    );
                    ui.set_ota_update_available(true);
                    ui.set_ota_available_version(SharedString::from(ver.as_str()));
                    ui.set_firmware_status(SharedString::from(format!(
                        "Update available: v{ver}"
                    )));
                    show_toast(
                        ui,
                        "info",
                        "Firmware update",
                        &format!("v{ver} is available over Wi-Fi"),
                    );
                }
            }
        }
        wireless::WirelessEvent::OtaNoPackage => {
            println!("Metis Mesh OS: OTA check — no package published (treating as up to date)");
            ota.pending = None;
            ui.set_ota_update_available(false);
            ui.set_ota_available_version(SharedString::from(""));
            ui.set_firmware_status(SharedString::from(format!(
                "Firmware up to date (v{running_firmware_version})."
            )));
            show_toast(
                ui,
                "success",
                "Firmware",
                &format!("Up to date — v{running_firmware_version}"),
            );
        }
        wireless::WirelessEvent::OtaDownloadReady => {
            if !ota.download_active {
                return;
            }
            ota.stream_started = true;
            ota.last_progress_ms = embassy_time::Instant::now().as_millis();
            ui.set_firmware_status(SharedString::from(
                "Downloading firmware. Keep Wi-Fi connected.",
            ));
        }
        wireless::WirelessEvent::OtaDownloadDone { bytes_written } => {
            ota.download_done_bytes = Some(bytes_written);
        }
        wireless::WirelessEvent::OtaError(msg) => {
            println!("Metis Mesh OS: Wi-Fi OTA error ({msg})");
            ota.clear_download();
            ota.abort_install = true;
            ui.set_firmware_progress(-1.0);
            ui.set_firmware_cancellable(false);
            ui.set_firmware_status(SharedString::from(msg.as_str()));
            show_toast(ui, "error", "Firmware update", &msg);
        }
        _ => {}
    }
}