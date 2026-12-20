//! Metis Market `.mapp` host telemetry formatting and action dispatch.
//!
//! Kept out of `main.rs` (and separate from `apps.rs` storage) so heavy string
//! literals stay outside the embassy main task's Xtensa L32R literal pool.

use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use embassy_time::Instant;
use metis_mesh_core::gps::GpsFix;
use metis_mesh_core::meshcore::{NodeRole, RadioConfig};
use metis_mesh_ui::{AppShortcut, MessageItem, MetisMeshWindow};
use slint::SharedString;

use crate::apps::{self, HostTelemetry, MarketAction, MarketRuntime};
use crate::boot::publish_flash_usage;
use crate::flash_fs::FlashFs;
use crate::radio::{self, Sx1262Radio};
use crate::sd::SdService;
use crate::transfer::{TransferEvents, TransferState};

/// Formats `AirtimeTracker` into host-widget strings for `AIR.MAP`
/// (264×44 polyline, 0–25% Y scale — matches Market `LineGraph`).
#[inline(never)]
pub(crate) fn format_airtime_telemetry(t: &radio::AirtimeTracker) -> (
    bool,
    bool,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
) {
    use core::fmt::Write as _;
    let samples = t.samples();
    let avg = t.avg_pct();
    let tx_s = t.tx_secs();
    let rx_s = t.rx_secs();
    let total_s = (tx_s + rx_s).max(0.1);
    let rx_split = ((((rx_s / total_s) * 100.0) + 0.5) as i32).clamp(0, 100);
    let tx_split = 100 - rx_split;
    let errs = t.err_pkts();
    let high_load = avg >= 10.0;

    let mut path = String::new();
    if samples.is_empty() {
        let _ = write!(path, "M 0 44 L 264 44");
    } else {
        let n = samples.len().max(2);
        for (i, &pct) in samples.iter().enumerate() {
            let x = (i as f32) * (264.0 / (n - 1) as f32);
            let y = 44.0 - (pct.clamp(0.0, 25.0) / 25.0) * 44.0;
            let cmd = if i == 0 { 'M' } else { 'L' };
            let _ = write!(path, "{cmd} {x:.1} {y:.1} ");
        }
    }

    (
        high_load,
        errs > 0,
        format!("{avg:.1}%"),
        format!("{:.1}%", t.peak_pct()),
        format!("{tx_s:.1} s"),
        format!("{rx_s:.0} s"),
        format!("{:.1}%", (100.0 - avg).clamp(0.0, 100.0)),
        format!("{} pkt", t.tx_pkts()),
        format!("{} pkt", t.rx_pkts()),
        format!("{errs}"),
        String::from(if high_load { "Busy" } else { "Healthy" }),
        format!("RX {rx_split}% · TX {tx_split}%"),
        path,
    )
}

/// Runs one queued Metis Market action: builds the live `HostTelemetry`
/// snapshot, lets `apps::handle_action` drive the runtime, then drains the
/// intents the running `.mapp` raised.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_market_action(
    action: MarketAction,
    ui: &MetisMeshWindow,
    market_rt: &mut MarketRuntime,
    flash_fs: &mut FlashFs,
    kv: &mut crate::storage::InternalFlash,
    emoji_registry: &RefCell<crate::display::EmojiRegistry>,
    sd: &mut Option<SdService>,
    latest_gps_fix: Option<GpsFix>,
    latest_skyplot: &Option<metis_mesh_core::gps::GpsSkyplot>,
    smoothed_rssi_dbm: Option<i16>,
    smoothed_snr_x10: Option<i16>,
    public_messages: &Rc<RefCell<Vec<MessageItem>>>,
    extra_channels: &Rc<RefCell<Vec<crate::ExtraChannel>>>,
    transfer_state: &TransferState,
    transfer_events: &TransferEvents,
    heard_nodes: &[([u8; 32], NodeRole)],
    tx_flood_total: i32,
    tx_direct_total: i32,
    rx_flood_total: i32,
    rx_direct_total: i32,
    pending_signal_probe: &Cell<bool>,
    pending_advert: &Rc<RefCell<Option<String>>>,
    launcher_apps: &Rc<RefCell<Vec<AppShortcut>>>,
    spectrum: &mut radio::SpectrumEngine,
    active_radio_cfg: RadioConfig,
    radio: &mut Option<Sx1262Radio>,
    airtime: &radio::AirtimeTracker,
    heard_contacts: &[(
        metis_mesh_core::records::StoredContact,
        metis_mesh_ui::ContactItem,
        Option<embassy_time::Instant>,
    )],
    pkt_log: &crate::pkt_log::PktLogRing,
    fxfer_state: &crate::fxfer::FxferState,
    fxfer_events: &crate::fxfer::FxferEvents,
    rf_diag: &mut crate::rf_diag::RfDiagEngine,
) {
    // Host-owned file-xfer consent (never bytecode-decided).
    if let MarketAction::AppEvent(9001) = action {
        fxfer_events.consent.set(Some(true));
    } else if let MarketAction::AppEvent(9002) = action {
        fxfer_events.consent.set(Some(false));
    }
    let active_id = ui.get_market_active_app_id();
    let active = active_id.as_str();
    // Launch runs before `market-active-app-id` is written — also key off the Launch id /
    // already-running bundle so GPS.MAP does not paint empty/"Searching..." on open.
    let running_id = market_rt
        .running
        .as_ref()
        .map(|(b, _, _)| b.manifest.id.as_str());
    let launch_id = match &action {
        MarketAction::Launch(id) => Some(id.as_str()),
        _ => None,
    };
    let want_gps = active == "gps" || running_id == Some("gps") || launch_id == Some("gps");
    let want_spec =
        active == "spectrum" || running_id == Some("spectrum") || launch_id == Some("spectrum");
    let want_air =
        active == "airtime" || running_id == Some("airtime") || launch_id == Some("airtime");
    let want_xfer = active == "contact_exchange"
        || running_id == Some("contact_exchange")
        || launch_id == Some("contact_exchange");

    let pk_full = ui.get_public_key();
    let pk_short: String = pk_full.as_str().chars().take(8).collect();
    let fix = latest_gps_fix;
    let empty = || String::new();
    let (
        gps_fix_type,
        gps_hdop_str,
        gps_lat_str,
        gps_lon_str,
        gps_alt_str,
        gps_speed_str,
        gps_heading_str,
    ) = if want_gps {
        if let Some(f) = fix.filter(|f| f.has_fix) {
            let hdop_x10 = (f.hdop * 10.0) as i32;
            let lat_hemi = if f.lat_deg >= 0.0 { "N" } else { "S" };
            let lon_hemi = if f.lon_deg >= 0.0 { "E" } else { "W" };
            let lat_e4 = (f.lat_deg.abs() * 10_000.0) as u32;
            let lon_e4 = (f.lon_deg.abs() * 10_000.0) as u32;
            // Honor Settings → Units distance toggle (default miles). GNSS altitude is
            // always meters MSL from NMEA; converting here avoids showing ~1000 m when
            // the user expects ~3280 ft.
            let imperial = ui.get_distance_miles();
            let alt_str = if imperial {
                format!("{} ft", (f.altitude_m * 3.28084) as i32)
            } else {
                format!("{} m", f.altitude_m as i32)
            };
            let spd_str = if imperial {
                let mph_x10 = (f.speed_kmh * 6.213_711) as i32; // km/h → mph * 10
                format!("{}.{} mph", mph_x10 / 10, (mph_x10 % 10).abs())
            } else {
                let spd_x10 = (f.speed_kmh * 10.0) as i32;
                format!("{}.{} km/h", spd_x10 / 10, (spd_x10 % 10).abs())
            };
            (
                String::from(if f.fix_quality >= 2 { "DGPS Fix" } else { "3D Fix" }),
                format!("{}.{}", hdop_x10 / 10, (hdop_x10 % 10).abs()),
                format!("{}.{:04}° {}", lat_e4 / 10_000, lat_e4 % 10_000, lat_hemi),
                format!("{}.{:04}° {}", lon_e4 / 10_000, lon_e4 % 10_000, lon_hemi),
                alt_str,
                spd_str,
                format!("{:03}°", (f.course_deg as i32).rem_euclid(360)),
            )
        } else {
            // No position yet: count satellites in view too, so a receiver that is
            // tracking but not locked says so instead of "Searching...".
            let in_view = latest_skyplot
                .as_ref()
                .map_or(0, |s| s.satellites().iter().filter(|s| s.prn != 0).count());
            let seen = fix.map_or(0, |f| usize::from(f.satellites)).max(in_view);
            (
                if seen > 0 {
                    format!("Acquiring ({seen} sats)")
                } else {
                    String::from("Searching...")
                },
                String::from("--"),
                String::from("--"),
                String::from("--"),
                String::from("--"),
                String::from("--"),
                String::from("--"),
            )
        }
    } else {
        (empty(), empty(), empty(), empty(), empty(), empty(), empty())
    };
    let gps_sky_summary = if want_gps {
        apps::sync_skyplot_to_ui(ui, latest_skyplot.as_ref())
    } else {
        empty()
    };
    let (lora_spectrum_path, lora_peak_dbm, lora_noise_floor_dbm, lora_busy_pct) = if want_spec {
        let (path, _, _, _) = apps::build_spectrum_svg(spectrum.state.bins());
        (
            path,
            i32::from(spectrum.state.peak().0),
            i32::from(spectrum.state.floor_dbm()),
            spectrum.state.busy_pct(),
        )
    } else {
        (empty(), 0, 0, 0)
    };
    let (spec_status, spec_peak_str, spec_axis_l, spec_axis_c, spec_axis_r) = if want_spec {
        apps::spectrum_telemetry_strings(&spectrum.state, spectrum.open, spectrum.scanning)
    } else {
        (empty(), empty(), empty(), empty(), empty())
    };
    let (
        air_high_load,
        air_has_errors,
        air_avg_str,
        air_peak_str,
        air_tx_str,
        air_rx_str,
        air_budget_str,
        air_budget_tx_str,
        air_budget_rx_str,
        air_budget_err_str,
        air_status_str,
        air_split_str,
        air_graph_path,
    ) = if want_air {
        format_airtime_telemetry(airtime)
    } else {
        (
            false,
            false,
            empty(),
            empty(),
            empty(),
            empty(),
            empty(),
            empty(),
            empty(),
            empty(),
            empty(),
            empty(),
            empty(),
        )
    };
    let (xfer_status, xfer_peers, xfer_incoming_name, xfer_incoming_detail) = if want_xfer {
        (
            transfer_state.status.clone(),
            transfer_state
                .peers
                .iter()
                .take(6)
                .map(|p| {
                    (
                        if p.name.trim().is_empty() {
                            String::from("Metis T-Deck")
                        } else {
                            p.name.clone()
                        },
                        format!("{} dBm", p.rssi),
                    )
                })
                .collect(),
            transfer_state.incoming_name.clone(),
            transfer_state.incoming_detail.clone(),
        )
    } else {
        (empty(), Vec::new(), empty(), empty())
    };
    let mut host = HostTelemetry {
        node_name: String::from(ui.get_node_name().as_str()),
        pubkey_short: pk_short,
        lora_freq: String::from(ui.get_lora_preset().as_str()),
        lora_rssi: i32::from(smoothed_rssi_dbm.unwrap_or(-116)),
        lora_snr_x10: i32::from(smoothed_snr_x10.unwrap_or(0)),
        lora_noise_floor_dbm,
        lora_peak_dbm,
        lora_busy_pct,
        lora_spectrum_path,
        battery_pct: ui.get_battery_pct(),
        battery_mv: ui.get_battery_resting_mv(),
        uptime_secs: Instant::now().as_secs() as i32,
        contacts_count: 0,
        messages_count: 0,
        gps_has_fix: fix.is_some_and(|f| f.has_fix),
        gps_sats: fix.map_or(0, |f| i32::from(f.satellites)),
        gps_lat_e6: fix.map_or(0, |f| (f.lat_deg * 1_000_000.0) as i32),
        gps_lon_e6: fix.map_or(0, |f| (f.lon_deg * 1_000_000.0) as i32),
        gps_fix_type,
        gps_hdop_str,
        gps_lat_str,
        gps_lon_str,
        gps_alt_str,
        gps_speed_str,
        gps_heading_str,
        gps_sky_summary,
        requested_advert: false,
        xfer_status,
        xfer_peers,
        xfer_countdown: if want_xfer { transfer_state.countdown } else { 0 },
        xfer_bt_on: ui.get_bt_on(),
        xfer_has_incoming: want_xfer && transfer_state.pending.is_some(),
        xfer_incoming_name,
        xfer_incoming_detail,
        xfer_scan: false,
        xfer_send_to: None,
        xfer_decide: None,
        xfer_enable_bt: false,
        xfer_mode_send: None,
        sig_bars: ui.get_signal_bars(),
        sig_snr_str: String::from(ui.get_snr_str().as_str()),
        sig_heard: heard_nodes.len() as i32,
        sig_sent_flood: tx_flood_total,
        sig_sent_direct: tx_direct_total,
        sig_recv_flood: rx_flood_total,
        sig_recv_direct: rx_direct_total,
        sig_auto_discover: ui.get_signal_auto_discover(),
        sig_poll_mins: match ui.get_signal_poll_interval().as_str() {
            "1 min" => 1,
            "15 min" => 15,
            "30 min" => 30,
            _ => 5,
        },
        sig_probe: false,
        sig_set_auto: None,
        sig_set_poll: None,
        spec_scanning: spectrum.scanning,
        spec_width: i32::from(spectrum.width),
        spec_view: i32::from(spectrum.view),
        spec_status,
        spec_peak_str,
        spec_axis_l,
        spec_axis_c,
        spec_axis_r,
        spec_waterfall_img: if want_spec && spectrum.open {
            Some(apps::render_spectrum_image(&spectrum.state, spectrum.center_hz))
        } else {
            None
        },
        spec_scan_toggle: false,
        spec_set_width: None,
        spec_set_view: None,
        air_high_load,
        air_has_errors,
        air_avg_str,
        air_peak_str,
        air_tx_str,
        air_rx_str,
        air_budget_str,
        air_budget_tx_str,
        air_budget_rx_str,
        air_budget_err_str,
        air_status_str,
        air_split_str,
        air_graph_path,
        last_error: 0,
        last_error_str: String::new(),
        store_kv: Vec::new(),
        store_put: None,
        store_del: None,
        log_path: String::new(),
        log_lines: 0,
        log_open: None,
        log_append: None,
        log_close: false,
        disc_count: 0,
        disc_scanning: ui.get_discover_scanning(),
        disc_secs_left: ui.get_discover_refresh_secs(),
        disc_rssi: Vec::new(),
        disc_snr_x10: Vec::new(),
        disc_remote_snr_x10: Vec::new(),
        disc_role: Vec::new(),
        disc_favorite: Vec::new(),
        disc_saved: Vec::new(),
        disc_name: Vec::new(),
        disc_route: Vec::new(),
        disc_pubkey8: Vec::new(),
        disc_role_label: Vec::new(),
        disc_scan_now: false,
        disc_set_filter: None,
        advert_mode_zero_hop: None,
        contact_role: Vec::new(),
        contact_favorite: Vec::new(),
        contact_saved: Vec::new(),
        contact_claimed: Vec::new(),
        contact_rssi: Vec::new(),
        contact_snr_x10: Vec::new(),
        contact_hops: Vec::new(),
        contact_last_seen: Vec::new(),
        contact_has_loc: Vec::new(),
        contact_lat_e6: Vec::new(),
        contact_lon_e6: Vec::new(),
        contact_name: Vec::new(),
        contact_pubkey8: Vec::new(),
        contact_role_label: Vec::new(),
        msg_outgoing: Vec::new(),
        msg_tx_ok: Vec::new(),
        msg_hops: Vec::new(),
        msg_rssi: Vec::new(),
        msg_snr_x10: Vec::new(),
        msg_timestamp_s: Vec::new(),
        msg_mention: Vec::new(),
        msg_sender: Vec::new(),
        msg_body: Vec::new(),
        msg_time_label: Vec::new(),
        msg_channel_tag: Vec::new(),
        msg_thread: market_rt.msg_thread,
        msg_set_thread: None,
        chan_ids: Vec::new(),
        chan_names: Vec::new(),
        pkt_count: 0,
        pkt_kind: Vec::new(),
        pkt_rssi: Vec::new(),
        pkt_snr_x10: Vec::new(),
        pkt_hops: Vec::new(),
        pkt_unix: Vec::new(),
        pkt_payload_type: Vec::new(),
        pkt_route: Vec::new(),
        pkt_name: Vec::new(),
        pkt_pubkey8: Vec::new(),
        pkt_detail: Vec::new(),
        gps_alt_m: fix.filter(|f| f.has_fix).map_or(0, |f| f.altitude_m as i32),
        gps_speed_x10: fix
            .filter(|f| f.has_fix)
            .map_or(0, |f| (f.speed_kmh * 10.0) as i32),
        gps_heading_deg: fix
            .filter(|f| f.has_fix)
            .map_or(-1, |f| (f.course_deg as i32).rem_euclid(360)),
        unix_secs: fix
            .and_then(|f| f.utc_unix_secs)
            .map(|u| u as i32)
            .unwrap_or(0),
        sd_mounted: sd.as_ref().is_some_and(|s| s.is_mounted()),
        battery_saver: ui.get_battery_saver(),
        log_append_disc: None,
        log_disc_seen: Vec::new(),
        map_trail_clear: false,
        map_trail_push: None,
        open_maps: false,
        network_upload_request: false,
        network_upload_confirm: false,
        network_upload_cancel: false,
        ward_upload_pending: market_rt.ward_upload_pending,
        ward_last_probe_uptime: -1,
        ward_last_lat_e6: 0,
        ward_last_lon_e6: 0,
        textfield_draft: String::new(),
        fxfer_state: 0,
        fxfer_pct: 0,
        fxfer_bytes: 0,
        fxfer_peer_count: 0,
        fxfer_bt_on: false,
        fxfer_consent_pending: false,
        fxfer_status: String::new(),
        fxfer_file_name: String::new(),
        fxfer_last_error: String::new(),
        fxfer_peer_names: Vec::new(),
        fxfer_enable_bt: false,
        fxfer_scan: false,
        fxfer_recv_start: false,
        fxfer_recv_stop: false,
        fxfer_cancel: false,
        fxfer_send_to: None,
        fxfer_set_path: None,
        rfd: metis_mesh_core::rf_diag::RfdSnapshot::default(),
        rfd_selftest: false,
        rfd_abort: false,
        rfd_apply: None,
    };
    if apps::market_action_needs_disc(&action, market_rt) {
        apps::fill_disc_snapshot(&mut host, ui);
        apps::fill_pkt_snapshot(&mut host, pkt_log);
    }
    if apps::market_action_needs_contacts(&action, market_rt) {
        apps::fill_contact_snapshot(&mut host, heard_contacts);
        apps::fill_chan_snapshot(&mut host, extra_channels.borrow().as_slice());
        let public = public_messages.borrow();
        let chs = extra_channels.borrow();
        let slice: &[MessageItem] = if host.msg_thread == 0 {
            public.as_slice()
        } else if let Some(ch) = chs.iter().find(|c| c.id as u32 == host.msg_thread) {
            ch.messages.as_slice()
        } else {
            public.as_slice()
        };
        apps::fill_msg_snapshot(&mut host, slice);
    } else {
        // Keep counts honest even when lists are not snapshotted.
        host.contacts_count = heard_contacts
            .iter()
            .filter(|(c, _, _)| !c.deleted)
            .count() as i32;
        host.messages_count = if market_rt.msg_thread == 0 {
            public_messages.borrow().len() as i32
        } else {
            extra_channels
                .borrow()
                .iter()
                .find(|c| c.id as u32 == market_rt.msg_thread)
                .map_or(0, |c| c.messages.len() as i32)
        };
    }
    if apps::market_action_needs_fxfer(&action, market_rt) {
        apps::fill_fxfer_snapshot(&mut host, &fxfer_state.snapshot_for_host());
    }
    // Swapped (not copied) so the 1 Hz tick stays allocation-free; the engine
    // drops intents raised before it opened.
    let want_rfd = apps::market_action_needs_disc(&action, market_rt);
    if want_rfd {
        core::mem::swap(&mut host.rfd, &mut rf_diag.snap);
    }
    let (rescanned, want_advert) = apps::handle_action(
        market_rt,
        action,
        ui,
        flash_fs,
        kv,
        emoji_registry,
        sd.as_mut(),
        &mut host,
    );
    if want_rfd {
        core::mem::swap(&mut host.rfd, &mut rf_diag.snap);
        rf_diag.queue_intents(host.rfd_selftest, host.rfd_abort, host.rfd_apply);
    }
    if let Some(conv_id) = host.msg_set_thread {
        if conv_id == 0 {
            market_rt.msg_thread = 0;
            host.last_error = 0;
            host.last_error_str.clear();
        } else if extra_channels.borrow().iter().any(|c| c.id == conv_id) {
            market_rt.msg_thread = conv_id as u32;
            host.last_error = 0;
            host.last_error_str.clear();
        } else {
            host.last_error = 8;
            host.last_error_str = String::from("unknown thread");
        }
        market_rt.app_last_error = host.last_error;
        market_rt.app_last_error_str = host.last_error_str.clone();
    }
    if host.xfer_scan {
        transfer_events.scan.set(true);
    }
    if let Some(idx) = host.xfer_send_to {
        transfer_events.send_to.set(Some(idx));
    }
    if let Some(ok) = host.xfer_decide {
        transfer_events.decide.set(Some(ok));
    }
    if host.xfer_enable_bt {
        transfer_events.enable_bt.set(true);
    }
    if let Some(send) = host.xfer_mode_send {
        transfer_events.mode.set(Some(send));
    }
    if host.fxfer_enable_bt {
        fxfer_events.enable_bt.set(true);
    }
    if host.fxfer_scan {
        fxfer_events.scan.set(true);
    }
    if host.fxfer_recv_start {
        fxfer_events.recv_start.set(true);
    }
    if host.fxfer_recv_stop {
        fxfer_events.recv_stop.set(true);
    }
    if host.fxfer_cancel {
        fxfer_events.cancel.set(true);
    }
    if let Some(idx) = host.fxfer_send_to {
        fxfer_events.send_to.set(Some(idx));
    }
    if let Some(path) = host.fxfer_set_path.take() {
        fxfer_events.set_path.set(Some(path));
    }
    if host.sig_probe {
        pending_signal_probe.set(true);
    }
    if let Some(on) = host.sig_set_auto {
        ui.set_signal_auto_discover(on);
    }
    if let Some(mins) = host.sig_set_poll {
        ui.set_signal_poll_interval(SharedString::from(match mins {
            1 => "1 min",
            15 => "15 min",
            30 => "30 min",
            _ => "5 min",
        }));
    }
    spectrum.drain_intents(&host, active_radio_cfg, radio);
    if rescanned {
        apps::sync_drawer_apps(ui, launcher_apps, &market_rt.installed);
        publish_flash_usage(ui, flash_fs);
    }
    if host.disc_scan_now {
        ui.invoke_discover_scan_now();
    }
    if let Some(ro) = host.disc_set_filter {
        ui.set_discover_repeaters_only(ro);
    }
    if want_advert {
        let mode = if host.advert_mode_zero_hop == Some(true) {
            "zero_hop"
        } else {
            "flood"
        };
        *pending_advert.borrow_mut() = Some(String::from(mode));
    }
    if host.map_trail_clear {
        crate::maps::map_trail_clear();
    }
    if let Some((lat, lon, accent)) = host.map_trail_push {
        crate::maps::map_trail_push(lat, lon, accent);
    }
    if host.open_maps {
        ui.set_active_app(SharedString::from("map"));
    }
    if host.network_upload_cancel {
        market_rt.ward_upload_pending = 0;
    }
    if host.network_upload_request {
        arm_ward_upload_confirm(ui, market_rt);
    }
    if host.network_upload_confirm {
        begin_ward_upload_post(ui, market_rt, sd.as_mut(), &host, active_radio_cfg);
    }
}

fn arm_ward_upload_confirm(ui: &MetisMeshWindow, market_rt: &mut MarketRuntime) {
    if market_rt.ward_upload_busy {
        crate::show_toast(ui, "info", "Wardrive Upload", "Upload already in progress");
        return;
    }
    let url = ui.get_ward_upload_url();
    let url = url.as_str().trim();
    if url.is_empty() {
        crate::show_toast(
            ui,
            "warn",
            "Wardrive Upload",
            "Set Wardrive upload URL in Settings",
        );
        return;
    }
    if !crate::net_market::https_url_allowed(url) {
        crate::show_toast(ui, "error", "Wardrive Upload", "Host not allowlisted");
        return;
    }
    if !ui.get_wifi_status().as_str().starts_with("Connected:") {
        crate::show_toast(ui, "warn", "Wardrive Upload", "Connect Wi-Fi first");
        return;
    }
    // `handle_action` already reclaimed the session into `market_rt`.
    let lines = if !market_rt.app_log_path.is_empty() {
        market_rt.app_log_lines
    } else {
        market_rt.ward_last_log_lines
    };
    let samples = (lines - 1).max(0);
    if samples <= 0 {
        crate::show_toast(ui, "info", "Wardrive Upload", "No samples to upload");
        market_rt.ward_upload_pending = 0;
        return;
    }
    market_rt.ward_upload_pending = samples.min(apps::WARD_UPLOAD_BATCH_MAX as i32);
}

fn begin_ward_upload_post(
    ui: &MetisMeshWindow,
    market_rt: &mut MarketRuntime,
    sd: Option<&mut SdService<'_, '_>>,
    host: &HostTelemetry,
    radio_cfg: RadioConfig,
) {
    market_rt.ward_upload_pending = 0;
    if market_rt.ward_upload_busy {
        crate::show_toast(ui, "info", "Wardrive Upload", "Upload already in progress");
        return;
    }
    let url = ui.get_ward_upload_url();
    let url = url.as_str().trim();
    if url.is_empty() {
        crate::show_toast(
            ui,
            "warn",
            "Wardrive Upload",
            "Set Wardrive upload URL in Settings",
        );
        return;
    }
    if !crate::net_market::https_url_allowed(url) {
        crate::show_toast(ui, "error", "Wardrive Upload", "Host not allowlisted");
        return;
    }
    if !ui.get_wifi_status().as_str().starts_with("Connected:") {
        crate::show_toast(ui, "warn", "Wardrive Upload", "Connect Wi-Fi first");
        return;
    }
    let path = if !market_rt.app_log_path.is_empty() {
        market_rt.app_log_path.clone()
    } else {
        market_rt.ward_last_log_path.clone()
    };
    if path.is_empty() {
        crate::show_toast(ui, "info", "Wardrive Upload", "No log file yet");
        market_rt.app_last_error = 2;
        market_rt.app_last_error_str = String::from("no log");
        return;
    }
    let Some(sd) = sd else {
        crate::show_toast(ui, "error", "Wardrive Upload", "No SD card");
        market_rt.app_last_error = 7;
        market_rt.app_last_error_str = String::from("no SD");
        return;
    };
    let rel = path.strip_prefix("/sd/").unwrap_or(path.as_str());
    let bytes = match sd.read_file(rel) {
        Ok(Some(b)) => b,
        Ok(None) => {
            crate::show_toast(ui, "error", "Wardrive Upload", "Log file missing");
            market_rt.app_last_error = 2;
            market_rt.app_last_error_str = String::from("log missing");
            return;
        }
        Err(_) => {
            crate::show_toast(ui, "error", "Wardrive Upload", "Could not read log");
            market_rt.app_last_error = 4;
            market_rt.app_last_error_str = String::from("log io");
            return;
        }
    };
    let Ok(csv) = core::str::from_utf8(&bytes) else {
        crate::show_toast(ui, "error", "Wardrive Upload", "Log is not UTF-8");
        market_rt.app_last_error = 5;
        market_rt.app_last_error_str = String::from("bad log");
        return;
    };
    let contact = host.pubkey_short.as_str();
    let freq_mhz = f64::from(radio_cfg.freq_hz) / 1_000_000.0;
    let Some((body, n)) = apps::build_meshmapper_disc_json(csv, contact, freq_mhz) else {
        crate::show_toast(ui, "info", "Wardrive Upload", "No samples to upload");
        return;
    };
    let api_key = String::from(ui.get_ward_upload_api_key().as_str());
    market_rt.ward_upload_busy = true;
    market_rt.app_last_error = 0;
    market_rt.app_last_error_str.clear();
    crate::wireless::send_cmd(crate::wireless::WirelessCmd::HttpsPost {
        url: String::from(url),
        body,
        api_key,
    });
    crate::show_toast(
        ui,
        "info",
        "Wardrive Upload",
        &format!("Sending {n} points…"),
    );
}