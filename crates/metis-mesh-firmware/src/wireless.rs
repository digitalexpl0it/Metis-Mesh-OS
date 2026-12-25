//! 2.4 GHz radio driver: Wi-Fi station (esp-radio 1.0) and Bluetooth LE MeshCore companion
//! (trouble-host 0.7 over esp-radio's BLE controller).
//!
//! Two Embassy tasks own the radios:
//! * [`wifi_task`] creates the Wi-Fi controller only when the user enables Wi-Fi and drops it
//!   again when Wi-Fi is turned off, so the RF domain and its buffers cost nothing while idle.
//! * [`ble_task`] runs a BLE session (controller, host, GATT server, advertising, scanning and
//!   SMP pairing) only while Bluetooth is enabled. The Settings PIN is the pairing passkey and
//!   bonds are persisted by `main.rs` through [`WirelessEvent::BtBondsChanged`].
//!
//! The UI/main loop talks to both tasks through [`send_cmd`] and drains [`WIRELESS_EVENTS`].

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use embassy_futures::select::{select, Either};
use embassy_net::{Config as NetConfig, Stack as NetStack, StackResources};
use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::channel::Channel;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use esp_hal::peripherals::{BT, WIFI};
use esp_hal::rng::Rng;
use esp_println::println;
use esp_radio::ble::controller::BleConnector;
use esp_radio::wifi::scan::ScanConfig as WifiScanConfig;
use esp_radio::wifi::sta::{ScanMethod, StationConfig};
use esp_radio::wifi::{
    AuthenticationMethod, AuthenticationMethodConfig, Config as WifiConfig, ConnectionError,
    ControllerConfig, DisconnectReason, Interface, Password, Ssid, WifiController,
};
use metis_mesh_core::ble::{
    build_adv_payload, build_fxfer_scan_rsp, build_nus_scan_rsp, build_xfer_scan_rsp, format_mac,
    parse_adv_data,
    FXFER_SERVICE_UUID_LE, XFER_SERVICE_UUID_LE,
};
use metis_mesh_core::bonds::{self, BondRecord};
use metis_mesh_core::companion::{
    self, encode_push_msg_waiting, ChannelSlot, CompanionContact, CompanionCtx, CompanionSnapshot,
    OfflineMsgQueue,
};
use metis_mesh_core::identity::NodeIdentity;
use metis_mesh_core::meshcore::{ChannelSecret, RadioConfig};
use metis_mesh_core::transfer::{
    MAX_ENVELOPE_LEN, XFER_STATUS_ACCEPTED, XFER_STATUS_DECLINED, XFER_STATUS_PENDING,
};
use trouble_host::prelude::*;

/// Factory / invalid Bluetooth PIN. Never apply this silently after a random
/// PIN has been assigned — callers must keep the previous good PIN or
/// re-randomize via [`crate::randomize_bt_pin`].
pub const DEFAULT_BT_PIN: u32 = 123_456;

/// Highest TX power the SX1262 front end is rated for, reported to the companion app.
const MAX_TX_DBM: u8 = 22;

/// Parses the Settings Bluetooth PIN (exactly six digits).
/// Returns `None` for empty/invalid input so the host can keep the last good PIN
/// instead of falling back to the well-known factory `123456`.
pub(crate) fn parse_bt_pin(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.len() == 6 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        trimmed.parse().ok().filter(|&p| (0..=999_999).contains(&p))
    } else {
        None
    }
}

/// Builds the channel list the companion app sees: slot 0 is Public, then saved channels.
pub(crate) fn companion_channels(
    public: &ChannelSecret,
    extra: &[(&str, [u8; 16])],
) -> Vec<ChannelSlot> {
    let mut out = Vec::with_capacity(extra.len() + 1);
    out.push(ChannelSlot {
        name: String::from("Public"),
        secret: public.0,
    });
    for (name, secret) in extra {
        out.push(ChannelSlot {
            name: String::from(*name),
            secret: *secret,
        });
    }
    out
}

/// Pushes node state the MeshCore companion app reads (identity, radio, battery, channels).
pub(crate) fn send_companion_snapshot(
    node_name: &str,
    identity: &NodeIdentity,
    radio: &RadioConfig,
    battery_mv: u32,
    channels: Vec<ChannelSlot>,
    contacts: Vec<CompanionContact>,
    unix_time: u32,
    path_hash_bytes: u8,
) {
    let extras = crate::companion_bridge::snapshot_tuning_fields();
    send_cmd(WirelessCmd::SetCompanionInfo(Box::new(CompanionSnapshot {
        node_name: String::from(node_name),
        public_key: identity.public_key_bytes(),
        latitude_e6: extras.lat_e6,
        longitude_e6: extras.lon_e6,
        tx_power_dbm: radio.tx_dbm.clamp(0, 127) as u8,
        max_tx_power_dbm: MAX_TX_DBM,
        radio_frequency_khz: radio.freq_hz / 1000,
        radio_bandwidth_khz: radio.bw_hz,
        radio_spreading_factor: radio.sf,
        radio_coding_rate: radio.cr,
        battery_mv: u16::try_from(battery_mv).unwrap_or(u16::MAX),
        storage_used_kb: 0,
        storage_total_kb: 0,
        max_contacts: 128,
        channels,
        contacts,
        unix_time,
        path_hash_bytes: path_hash_bytes.clamp(1, 3),
        af: extras.af,
        rx_delay: extras.rx_delay,
        tx_delay_factor: extras.tx_delay_factor,
        flood_scope_name: extras.flood_scope_name,
        flood_scope_key: extras.flood_scope_key,
        autoadd_config: extras.autoadd_config,
    })));
}

/// Commands sent from the UI/main loop to the radio tasks.
/// One map tile to fetch (identity only — the URL is built in the Wi-Fi task).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MapTileReq {
    pub topo: bool,
    pub z: u8,
    pub x: u32,
    pub y: i32,
}

pub enum WirelessCmd {
    /// Turns the Wi-Fi station on (and optionally joins the saved network) or off.
    SetWifiEnabled {
        enabled: bool,
        saved_ssid: String,
        saved_passphrase: String,
    },
    /// Scans for 2.4 GHz access points.
    WifiScan,
    /// Joins a network (the radio is started if needed).
    WifiConnect { ssid: String, passphrase: String },
    /// Leaves the current network but keeps the radio on.
    WifiDisconnect,
    /// Fetches the signed `catalog.json` from the first reachable Market origin.
    MarketSync,
    /// Downloads a Market file, falling back to the next origin on failure.
    MarketDownload {
        file: String,
        url: String,
    },
    /// Fetch `ota-manifest.json` from the first reachable [`metis_mesh_core::ota::OTA_SOURCES`].
    OtaCheck,
    /// Fetch `UPDATE.SIG`, then stream `UPDATE.BIN` into [`OTA_CHUNKS`] (sig first so flash can start).
    OtaDownload {
        /// Request id from [`begin_ota_request`]; stale once the main loop cancels it.
        id: u32,
        image_url: String,
        sig_url: String,
        expected_size: u32,
    },
    /// Maps app: fetch a batch of tile PNGs from the public tile servers.
    MapTilesFetch { tiles: Vec<MapTileReq> },
    /// Consent HTTPS JSON POST (Wardrive / NETWORK). Host builds body; allowlisted URL only.
    HttpsPost {
        url: String,
        body: String,
        api_key: String,
    },
    /// Turns Bluetooth LE on or off. `companion_ble` controls advertising for the MeshCore app.
    SetBtEnabled {
        enabled: bool,
        companion_ble: bool,
        device_name: String,
    },
    /// Scans for nearby BLE devices (3 s). Advertising is paused for the scan.
    BtScan,
    /// Sets the 6-digit pairing PIN (Settings > Connections > PIN override).
    SetBtPin { pin: u32 },
    /// Restores persisted bonds (blob produced by [`WirelessEvent::BtBondsChanged`]).
    LoadBonds { blob: Vec<u8> },
    /// Removes every bonded phone. Bonds are dropped from flash via `BtBondsChanged`.
    ForgetBonds,
    /// Replaces the node information the MeshCore app reads (identity, radio, battery, channels).
    SetCompanionInfo(Box<CompanionSnapshot>),
    /// Transfer app: start advertising the contact-transfer service (Receive screen open).
    XferReceiveStart,
    /// Transfer app: stop contact-transfer advertising (Receive screen closed).
    XferReceiveStop,
    /// Transfer app: scan for nearby devices advertising the Xfer service.
    XferScanReceivers,
    /// Transfer app: connect to a receiver and write one contact envelope.
    XferSendContact {
        /// Raw (LSB-first) address bytes, matching `Address::new` input.
        addr: [u8; 6],
        random: bool,
        payload: Vec<u8>,
    },
    /// Transfer app: receiver's decision for a pending incoming contact.
    XferDecision(bool),
    /// File xfer: advertise framework file-xfer service (Receive).
    FxferReceiveStart,
    /// File xfer: stop file-xfer advertising.
    FxferReceiveStop,
    /// File xfer: scan for peers advertising `…6d01`.
    FxferScanReceivers,
    /// File xfer: connect and stream one file (offer + chunks already framed by engine).
    FxferSendFile {
        addr: [u8; 6],
        random: bool,
        /// Full file bytes (≤256 KiB). Engine builds offer/chunks.
        file: Vec<u8>,
        name: String,
    },
    /// File xfer: host Accept/Decline for a pending offer (true = accept).
    FxferDecision(bool),
    /// File xfer: abort active session / notify peer cancel.
    FxferCancel,
    /// File xfer: notify control characteristic on the live GATT link (chunk ACK / DONE).
    FxferNotifyCtrl(Vec<u8>),
    /// MeshCore companion: queue an outbound offline message frame for the phone app.
    CompanionEnqueueMsg(Vec<u8>),
    /// MeshCore companion: push-notify one frame on the active NUS TX link (phone connected).
    CompanionNotify(Vec<u8>),
}

/// One discovered 2.4 GHz Wi-Fi access point.
#[derive(Clone, Debug)]
pub struct WifiAp {
    pub ssid: String,
    pub rssi: i8,
    pub secured: bool,
}

/// One discovered Bluetooth LE device.
#[derive(Clone, Debug)]
pub struct BleDevice {
    pub name: String,
    pub addr: String,
    pub rssi: i8,
    pub companion: bool,
}

/// One nearby device advertising the contact-transfer service (Transfer Send list).
#[derive(Clone, Debug)]
pub struct XferPeer {
    pub name: String,
    /// Raw (LSB-first) Bluetooth address bytes, as used by `Address::new`.
    pub addr: [u8; 6],
    pub random: bool,
    pub rssi: i8,
}

/// One nearby device advertising the framework file-xfer service.
pub type FxferPeer = XferPeer;

/// Events emitted from the radio tasks back to the UI/main loop.
pub enum WirelessEvent {
    WifiState {
        connected: bool,
        ssid: String,
        status: String,
    },
    WifiScanResults(Vec<WifiAp>),
    WifiError(String),
    /// Parsed `market/catalog.json` fetched over Wi-Fi HTTPS.
    MarketCatalog(metis_mesh_core::mapp::Catalog),
    /// Raw `.MAP` bundle downloaded over Wi-Fi HTTPS (verified by `apps.rs`).
    MarketDownloaded {
        file: String,
        bytes: Vec<u8>,
    },
    /// Network/HTTP/TLS error during a Metis Market sync or download.
    MarketNetError(String),
    /// Wi-Fi OTA: parsed Release manifest (or error string via [`WirelessEvent::OtaError`]).
    OtaManifest(metis_mesh_core::ota::OtaManifest),
    /// Wi-Fi OTA check: Release has no `ota-manifest.json` (404) — treat as no update.
    OtaNoPackage,
    /// Wi-Fi OTA: signature fetched; main takes [`take_ota_install_start`] and starts writing.
    OtaDownloadReady,
    /// Wi-Fi OTA: image stream finished (all chunks queued/sent).
    OtaDownloadDone {
        bytes_written: u32,
    },
    /// Wi-Fi OTA network/parse failure.
    OtaError(String),
    /// Maps app: one tile PNG downloaded (decode + SD write happen in the main loop).
    MapTileFetched {
        topo: bool,
        z: u8,
        x: u32,
        y: i32,
        bytes: Vec<u8>,
    },
    /// Maps app: a tile batch finished (`ok` decoded-pending tiles, `failed` fetch errors).
    MapTilesFetchDone { ok: u32, failed: u32 },
    /// HTTPS POST finished (`ok` = 2xx).
    HttpsPostDone { ok: bool, status: u16, detail: String },
    /// Bluetooth LE status line for the UI. `connected` is true while a phone holds the link.
    BtState {
        status: String,
        connected: bool,
    },
    BtScanResults(Vec<BleDevice>),
    BtError(String),
    /// Encoded bond table (see `metis_mesh_core::bonds`). Persist it to flash.
    BtBondsChanged(Vec<u8>),
    /// Transfer app: nearby Xfer receivers from the last receiver scan.
    XferPeers(Vec<XferPeer>),
    /// Transfer app: raw envelope written to our Contact characteristic, plus
    /// the sender's BLE address (LSB-first) and kind — the receiver needs it
    /// to send its own card back and complete the exchange.
    XferIncoming(Vec<u8>, [u8; 6], bool),
    /// Transfer app: a send attempt finished (`true` = receiver saved the contact).
    XferSendResult(bool, String),
    /// Transfer app: human-readable state for the screen status line.
    XferState(String),
    /// File xfer: nearby file receivers.
    FxferPeers(Vec<FxferPeer>),
    /// File xfer: control frame written to us (offer/ack/nack/done/cancel) + peer addr.
    FxferCtrlIncoming(Vec<u8>, [u8; 6], bool),
    /// File xfer: data chunk written to us.
    FxferChunkIncoming(Vec<u8>),
    /// File xfer: outbound send finished.
    FxferSendResult(bool, String),
    /// File xfer: status line.
    FxferState(String),
    /// MeshCore companion: actions for the main loop after an authenticated NUS dispatch.
    CompanionIntents(Vec<companion::CompanionIntent>),
}

/// Wi-Fi commands (routed to [`wifi_task`]).
static WIFI_CMDS: Channel<CriticalSectionRawMutex, WirelessCmd, 8> = Channel::new();
/// Bluetooth commands (routed to [`ble_task`]).
static BLE_CMDS: Channel<CriticalSectionRawMutex, WirelessCmd, 8> = Channel::new();
pub static WIRELESS_EVENTS: Channel<CriticalSectionRawMutex, WirelessEvent, 16> = Channel::new();

/// Back-pressured Wi-Fi OTA image chunks (4 KiB-ish). Main drains while writing flash.
pub static OTA_CHUNKS: Channel<CriticalSectionRawMutex, Vec<u8>, 2> = Channel::new();

/// `(expected_size, UPDATE.SIG bytes)` set just before the image stream starts.
/// Main takes this to call [`crate::installer::Install::start_wifi`] (survives a dropped Ready event).
pub static OTA_INSTALL_START: BlockingMutex<
    CriticalSectionRawMutex,
    RefCell<Option<(u32, Vec<u8>)>>,
> = BlockingMutex::new(RefCell::new(None));

pub fn take_ota_install_start() -> Option<(u32, Vec<u8>)> {
    OTA_INSTALL_START.lock(|cell| cell.borrow_mut().take())
}

pub fn clear_ota_install_start() {
    OTA_INSTALL_START.lock(|cell| {
        *cell.borrow_mut() = None;
    });
}

/// Id of the Wi-Fi OTA download the main loop still wants. Any other id is stale: the Wi-Fi
/// task skips a queued stale request and aborts a running one.
static OTA_ACTIVE_ID: AtomicU32 = AtomicU32::new(0);

/// How long the image stream waits for the installer to take a chunk before giving up.
const OTA_CHUNK_HANDOFF_TIMEOUT: Duration = Duration::from_secs(20);

/// Starts a new OTA request and returns its id (invalidates any earlier request).
pub fn begin_ota_request() -> u32 {
    OTA_ACTIVE_ID.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
}

/// Stops the current OTA download: the Wi-Fi task drops it at its next chunk.
pub fn cancel_ota_request() {
    OTA_ACTIVE_ID.fetch_add(1, Ordering::AcqRel);
    clear_ota_install_start();
    while OTA_CHUNKS.try_receive().is_ok() {}
}

fn ota_request_live(id: u32) -> bool {
    OTA_ACTIVE_ID.load(Ordering::Acquire) == id
}

/// Advertisement reports collected by [`ScanHandler`] while a BLE scan is running.
static SCAN_REPORTS: Channel<CriticalSectionRawMutex, ScanReport, 16> = Channel::new();

/// Non-blocking enqueue from the main loop. Commands are routed to the owning radio task.
pub fn send_cmd(cmd: WirelessCmd) {
    let _ = try_send_cmd(cmd);
}

/// Like [`send_cmd`], but reports whether the command was queued.
pub fn try_send_cmd(cmd: WirelessCmd) -> bool {
    let result = match cmd {
        WirelessCmd::SetWifiEnabled { .. }
        | WirelessCmd::WifiScan
        | WirelessCmd::WifiConnect { .. }
        | WirelessCmd::WifiDisconnect
        | WirelessCmd::MarketSync
        | WirelessCmd::MarketDownload { .. }
        | WirelessCmd::OtaCheck
        | WirelessCmd::OtaDownload { .. }
        | WirelessCmd::MapTilesFetch { .. }
        | WirelessCmd::HttpsPost { .. } => WIFI_CMDS.try_send(cmd).map_err(|_| "Wi-Fi"),
        _ => BLE_CMDS.try_send(cmd).map_err(|_| "BLE"),
    };
    if let Err(queue) = result {
        println!("Metis Mesh OS: {queue} command queue full, dropping command");
        return false;
    }
    true
}

fn dhcp_status_line(stack: embassy_net::Stack<'_>, ssid: &str) -> String {
    if let Some(cfg) = stack.config_v4() {
        let ip = cfg.address.address();
        println!(
            "Metis Mesh OS: DHCP IPv4={} dns={:?}",
            ip, cfg.dns_servers
        );
        format!("Connected: {ssid} ({ip})")
    } else {
        format!("Connected: {ssid}")
    }
}

fn emit(ev: WirelessEvent) {
    let is_ota = matches!(
        &ev,
        WirelessEvent::OtaManifest(_)
            | WirelessEvent::OtaNoPackage
            | WirelessEvent::OtaDownloadReady
            | WirelessEvent::OtaDownloadDone { .. }
            | WirelessEvent::OtaError(_)
    );
    // OTA results are worth a short busy-retry so a full map/BLE event queue
    // does not silently swallow "up to date" / "update available".
    let mut pending = Some(ev);
    let attempts = if is_ota { 64 } else { 1 };
    for _ in 0..attempts {
        let Some(e) = pending.take() else {
            return;
        };
        match WIRELESS_EVENTS.try_send(e) {
            Ok(()) => return,
            Err(embassy_sync::channel::TrySendError::Full(e)) => {
                pending = Some(e);
                core::hint::spin_loop();
            }
        }
    }
    if pending.is_some() {
        println!(
            "Metis Mesh OS: wireless event queue full, dropping {} event",
            if is_ota { "OTA" } else { "wireless" }
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Wi-Fi
// ---------------------------------------------------------------------------------------------

/// Owns the 2.4 GHz Wi-Fi station and its on-demand `embassy-net` (DHCPv4 + DNS + TCP) stack.
/// Both the radio controller and the PSRAM-backed `StackResources` are created only while Wi-Fi
/// is enabled and dropped as soon as Wi-Fi is turned off.
#[embassy_executor::task]
pub async fn wifi_task(wifi: WIFI<'static>) {
    loop {
        let cmd = WIFI_CMDS.receive().await;
        match cmd {
            WirelessCmd::SetWifiEnabled {
                enabled: false, ..
            } => {
                emit(WirelessEvent::WifiState {
                    connected: false,
                    ssid: String::new(),
                    status: String::new(),
                });
            }
            WirelessCmd::WifiDisconnect => {
                emit(WirelessEvent::WifiState {
                    connected: false,
                    ssid: String::new(),
                    status: String::from("Disconnected"),
                });
            }
            WirelessCmd::MarketSync | WirelessCmd::MarketDownload { .. } => {
                emit(WirelessEvent::MarketNetError(String::from(
                    "Connect Wi-Fi first",
                )));
            }
            WirelessCmd::OtaCheck | WirelessCmd::OtaDownload { .. } => {
                emit(WirelessEvent::OtaError(String::from("Connect Wi-Fi first")));
            }
            WirelessCmd::HttpsPost { .. } => {
                emit(WirelessEvent::HttpsPostDone {
                    ok: false,
                    status: 0,
                    detail: String::from("Connect Wi-Fi first"),
                });
            }
            first_cmd => {
                run_wifi_session(&wifi, first_cmd).await;
            }
        }
    }
}

async fn run_wifi_session(wifi: &WIFI<'static>, first_cmd: WirelessCmd) {
    // SAFETY: only `run_wifi_session` holds the WIFI peripheral, and it is dropped
    // completely before this function returns.
    let periph = unsafe { wifi.clone_unchecked() };
    let mut ctrl = match WifiController::new(periph, ControllerConfig::default()) {
        Ok(c) => c,
        Err(_) => {
            println!("Metis Mesh OS: Wi-Fi start failed (controller init)");
            emit(WirelessEvent::WifiError(String::from(
                "Wi-Fi start failed (controller init)",
            )));
            if matches!(first_cmd, WirelessCmd::WifiScan) {
                emit(WirelessEvent::WifiScanResults(Vec::new()));
            }
            return;
        }
    };
    let Some(iface) = Interface::try_station() else {
        println!("Metis Mesh OS: Wi-Fi start failed (station interface busy)");
        emit(WirelessEvent::WifiError(String::from(
            "Wi-Fi start failed (station busy)",
        )));
        if matches!(first_cmd, WirelessCmd::WifiScan) {
            emit(WirelessEvent::WifiScanResults(Vec::new()));
        }
        return;
    };
    if ctrl
        .set_config(&WifiConfig::Station(StationConfig::default()))
        .is_err()
    {
        println!("Metis Mesh OS: Wi-Fi start failed (radio start)");
        emit(WirelessEvent::WifiError(String::from(
            "Wi-Fi start failed (radio start)",
        )));
        if matches!(first_cmd, WirelessCmd::WifiScan) {
            emit(WirelessEvent::WifiScanResults(Vec::new()));
        }
        return;
    }

    let rng = Rng::new();
    let seed = ((rng.random() as u64) << 32) | (rng.random() as u64);
    let mut resources = Box::new(StackResources::<4>::new());
    let (stack, mut runner) = embassy_net::new(
        iface,
        NetConfig::dhcpv4(Default::default()),
        &mut *resources,
        seed,
    );
    println!("Metis Mesh OS: Wi-Fi radio + net stack started");
    crate::net_market::dns_cache_clear();

    let _ = select(
        runner.run(),
        session_cmd_loop(&mut ctrl, stack, first_cmd),
    )
    .await;

    println!("Metis Mesh OS: Wi-Fi radio stopped");
}

/// Fetches and verifies the Market catalog from the first origin that serves a valid,
/// signed copy. The catalog and its signature always come from the same origin.
async fn sync_market_catalog(stack: NetStack<'_>) -> Result<metis_mesh_core::mapp::Catalog, String> {
    let mut first_err: Option<String> = None;
    for origin in metis_mesh_core::mapp::MARKET_ORIGINS {
        match fetch_catalog_from(stack, origin).await {
            Ok(cat) => {
                println!(
                    "Metis Mesh OS: Market catalog synced from {origin} ({} apps, signed)",
                    cat.apps.len()
                );
                return Ok(cat);
            }
            Err(err) => {
                println!("Metis Mesh OS: Market catalog from {origin} failed: {err}");
                first_err.get_or_insert(err);
            }
        }
    }
    Err(first_err.unwrap_or_else(|| String::from("No Market origin")))
}

async fn fetch_catalog_from(
    stack: NetStack<'_>,
    origin: &str,
) -> Result<metis_mesh_core::mapp::Catalog, String> {
    use metis_mesh_core::mapp;
    let json_bytes = crate::net_market::fetch_https(
        stack,
        &format!("{origin}/catalog.json"),
        crate::net_market::MAX_MARKET_DOWNLOAD_BYTES,
    )
    .await?;
    let sig_bytes = crate::net_market::fetch_https(stack, &format!("{origin}/catalog.json.sig"), 256)
        .await
        .map_err(|e| format!("Catalog signature missing ({e})"))?;
    // With a publisher key, refuse unsigned or tampered indexes: the signature (not TLS)
    // is what stops a network attacker from rewriting file hashes.
    if let Some(pk) = crate::apps::MARKET_PUBLISHER_PUBLIC_KEY {
        mapp::verify_catalog_signature(&pk, &json_bytes, &sig_bytes)
            .map_err(|e| format!("Catalog signature invalid ({e:?})"))?;
    }
    let text = core::str::from_utf8(&json_bytes).map_err(|_| String::from("Catalog not UTF-8"))?;
    let cat = mapp::parse_catalog_json(text).map_err(|e| format!("Catalog JSON invalid ({e:?})"))?;
    if cat.schema < 2 {
        return Err(String::from("Catalog too old (need schema 2 + hashes)"));
    }
    Ok(cat)
}

async fn session_cmd_loop(
    ctrl: &mut WifiController<'static>,
    stack: NetStack<'_>,
    first_cmd: WirelessCmd,
) {
    let mut pending = Some(first_cmd);
    loop {
        let cmd = match pending.take() {
            Some(c) => c,
            None => WIFI_CMDS.receive().await,
        };
        match cmd {
            WirelessCmd::SetWifiEnabled {
                enabled: false, ..
            } => {
                let _ = ctrl.disconnect_async().await;
                emit(WirelessEvent::WifiState {
                    connected: false,
                    ssid: String::new(),
                    status: String::new(),
                });
                return;
            }

            WirelessCmd::SetWifiEnabled {
                enabled: true,
                saved_ssid,
                saved_passphrase,
            } => {
                if saved_ssid.is_empty() {
                    emit(WirelessEvent::WifiState {
                        connected: false,
                        ssid: String::new(),
                        status: String::from("Radio on, tap Scan"),
                    });
                } else {
                    connect_wifi(ctrl, stack, &saved_ssid, &saved_passphrase).await;
                }
            }

            WirelessCmd::WifiScan => {
                println!("Metis Mesh OS: scanning 2.4 GHz Wi-Fi networks...");
                match ctrl.scan_async(&WifiScanConfig::default().with_max(12)).await {
                    Ok(aps) => {
                        let mut out: Vec<WifiAp> = Vec::new();
                        for ap in aps.iter() {
                            let ssid = ap.ssid.as_str().trim();
                            if ssid.is_empty() {
                                continue;
                            }
                            let secured = !matches!(ap.auth_method, Some(AuthenticationMethod::None));
                            println!(
                                "Metis Mesh OS: Wi-Fi AP '{}' ch={} rssi={} auth={:?}",
                                ssid, ap.channel, ap.signal_strength, ap.auth_method
                            );
                            if let Some(existing) = out.iter_mut().find(|e| e.ssid == ssid) {
                                if ap.signal_strength > existing.rssi {
                                    existing.rssi = ap.signal_strength;
                                    existing.secured = secured;
                                }
                            } else {
                                out.push(WifiAp {
                                    ssid: String::from(ssid),
                                    rssi: ap.signal_strength,
                                    secured,
                                });
                            }
                        }
                        metis_mesh_core::small_sort::insertion_sort_by(&mut out, |a, b| b.rssi.cmp(&a.rssi));
                        println!("Metis Mesh OS: Wi-Fi scan found {} unique APs", out.len());
                        emit(WirelessEvent::WifiScanResults(out));
                    }
                    Err(e) => {
                        println!("Metis Mesh OS: Wi-Fi scan failed ({:?})", e);
                        emit(WirelessEvent::WifiError(String::from("Wi-Fi scan failed")));
                        emit(WirelessEvent::WifiScanResults(Vec::new()));
                    }
                }
            }

            WirelessCmd::WifiConnect { ssid, passphrase } => {
                connect_wifi(ctrl, stack, &ssid, &passphrase).await;
            }

            WirelessCmd::WifiDisconnect => {
                let _ = ctrl.disconnect_async().await;
                println!("Metis Mesh OS: Wi-Fi disconnected");
                emit(WirelessEvent::WifiState {
                    connected: false,
                    ssid: String::new(),
                    status: String::from("Disconnected"),
                });
            }

            WirelessCmd::MarketSync => {
                if !stack.is_config_up() {
                    emit(WirelessEvent::MarketNetError(String::from(
                        "No Wi-Fi IP yet (wait for DHCP)",
                    )));
                    continue;
                }
                match sync_market_catalog(stack).await {
                    Ok(cat) => emit(WirelessEvent::MarketCatalog(cat)),
                    Err(err) => emit(WirelessEvent::MarketNetError(format!("Sync: {err}"))),
                }
            }

            WirelessCmd::MarketDownload { file, url } => {
                if !stack.is_config_up() {
                    emit(WirelessEvent::MarketNetError(String::from(
                        "No Wi-Fi IP yet",
                    )));
                    continue;
                }
                let max = crate::net_market::MAX_MARKET_DOWNLOAD_BYTES;
                let mut result = crate::net_market::fetch_https(stack, &url, max).await;
                if let Err(ref err) = result {
                    if let Some(next) = metis_mesh_core::mapp::market_fallback_url(&url) {
                        println!("Metis Mesh OS: download '{file}' failed ({err}), trying {next}");
                        result = crate::net_market::fetch_https(stack, &next, max).await;
                    }
                }
                match result {
                    Ok(bytes) => {
                        println!(
                            "Metis Mesh OS: downloaded '{}' ({} B)",
                            file,
                            bytes.len()
                        );
                        emit(WirelessEvent::MarketDownloaded { file, bytes });
                    }
                    Err(err) => {
                        println!("Metis Mesh OS: download '{}' failed: {}", file, err);
                        emit(WirelessEvent::MarketNetError(format!("Download: {err}")));
                    }
                }
            }

            WirelessCmd::OtaCheck => {
                if !stack.is_config_up() {
                    emit(WirelessEvent::OtaError(String::from(
                        "No Wi-Fi IP yet — wait for DHCP, then Check again",
                    )));
                    continue;
                }
                // First source that serves a valid manifest wins; a 404 everywhere just
                // means no release is published yet.
                let mut first_err: Option<String> = None;
                let mut found = None;
                for (manifest_url, base) in metis_mesh_core::ota::OTA_SOURCES {
                    match crate::net_market::fetch_https(stack, manifest_url, 8 * 1024).await {
                        Ok(bytes) => {
                            match metis_mesh_core::ota::parse_ota_manifest_at(&bytes, base) {
                                Ok(m) => {
                                    found = Some(m);
                                    break;
                                }
                                Err(e) => {
                                    println!("Metis Mesh OS: OTA manifest at {manifest_url} invalid ({e:?})");
                                    first_err.get_or_insert(format!("Manifest: {e:?}"));
                                }
                            }
                        }
                        Err(err) => {
                            println!("Metis Mesh OS: OTA check at {manifest_url} failed: {err}");
                            if !err.contains("HTTP 404") {
                                first_err.get_or_insert(err);
                            }
                        }
                    }
                }
                match (found, first_err) {
                    (Some(m), _) => {
                        println!(
                            "Metis Mesh OS: OTA manifest ok (v{}, {} B image, from {})",
                            m.version, m.size, m.base
                        );
                        emit(WirelessEvent::OtaManifest(m));
                    }
                    (None, None) => emit(WirelessEvent::OtaNoPackage),
                    (None, Some(err)) if err.contains("DNS") => {
                        emit(WirelessEvent::OtaError(String::from(
                            "Couldn't look up the update server (DNS). Check Wi-Fi, then Check again.",
                        )));
                    }
                    (None, Some(err)) => {
                        emit(WirelessEvent::OtaError(format!("Check failed: {err}")))
                    }
                }
            }

            WirelessCmd::OtaDownload {
                id,
                image_url,
                sig_url,
                expected_size,
            } => {
                // Cancelled (or superseded) while it waited behind another Wi-Fi job.
                if !ota_request_live(id) {
                    println!("Metis Mesh OS: OTA request {id} cancelled before start");
                    continue;
                }
                if !stack.is_config_up() {
                    emit(WirelessEvent::OtaError(String::from("No Wi-Fi IP yet")));
                    continue;
                }
                while OTA_CHUNKS.try_receive().is_ok() {}
                let sig = match crate::net_market::fetch_https(stack, &sig_url, 256).await {
                    Ok(s) => s,
                    Err(err) => {
                        if ota_request_live(id) {
                            let msg = if err.contains("HTTP 404") {
                                String::from("Signature file missing from the release")
                            } else {
                                format!("Sig: {err}")
                            };
                            emit(WirelessEvent::OtaError(msg));
                        }
                        continue;
                    }
                };
                if !ota_request_live(id) {
                    continue;
                }
                OTA_INSTALL_START.lock(|cell| {
                    *cell.borrow_mut() = Some((expected_size, sig));
                });
                emit(WirelessEvent::OtaDownloadReady);
                let result = crate::net_market::stream_https_to_channel(
                    stack,
                    &image_url,
                    crate::net_market::MAX_FIRMWARE_DOWNLOAD_BYTES,
                    "MetisMeshOS/0.1",
                    &OTA_CHUNKS,
                    OTA_CHUNK_HANDOFF_TIMEOUT,
                    &|| ota_request_live(id),
                )
                .await;
                if !ota_request_live(id) {
                    // The main loop already reset its state; drop leftovers quietly.
                    println!("Metis Mesh OS: OTA request {id} cancelled during download");
                    clear_ota_install_start();
                    while OTA_CHUNKS.try_receive().is_ok() {}
                    continue;
                }
                match result {
                    Ok(n) => {
                        if expected_size != 0 && n != expected_size {
                            clear_ota_install_start();
                            while OTA_CHUNKS.try_receive().is_ok() {}
                            emit(WirelessEvent::OtaError(format!(
                                "Size mismatch ({n} vs {expected_size})"
                            )));
                        } else {
                            emit(WirelessEvent::OtaDownloadDone { bytes_written: n });
                        }
                    }
                    Err(err) => {
                        clear_ota_install_start();
                        while OTA_CHUNKS.try_receive().is_ok() {}
                        let msg = if err.contains("HTTP 404") {
                            String::from("Firmware file missing from the release")
                        } else {
                            format!("Download: {err}")
                        };
                        emit(WirelessEvent::OtaError(msg));
                    }
                }
            }

            WirelessCmd::HttpsPost { url, body, api_key } => {
                if !stack.is_config_up() {
                    emit(WirelessEvent::HttpsPostDone {
                        ok: false,
                        status: 0,
                        detail: String::from("No Wi-Fi IP yet"),
                    });
                    continue;
                }
                if !crate::net_market::https_url_allowed(&url) {
                    emit(WirelessEvent::HttpsPostDone {
                        ok: false,
                        status: 0,
                        detail: String::from("Host not allowlisted"),
                    });
                    continue;
                }
                match crate::net_market::post_https_json(
                    stack,
                    &url,
                    &body,
                    &api_key,
                    crate::net_market::MAX_HTTPS_POST_RESP,
                )
                .await
                {
                    Ok((status, _)) => {
                        emit(WirelessEvent::HttpsPostDone {
                            ok: true,
                            status,
                            detail: format!("HTTP {status}"),
                        });
                    }
                    Err(err) => {
                        emit(WirelessEvent::HttpsPostDone {
                            ok: false,
                            status: 0,
                            detail: err,
                        });
                    }
                }
            }

            WirelessCmd::MapTilesFetch { tiles } => {
                if !stack.is_config_up() {
                    println!("Metis Mesh OS: map tiles fetch skipped — no Wi-Fi IP yet");
                    emit(WirelessEvent::MapTilesFetchDone {
                        ok: 0,
                        failed: tiles.len() as u32,
                    });
                    continue;
                }
                let total = tiles.len() as u32;
                let (mut ok, mut failed) = (0u32, 0u32);
                // One keep-alive connection for the whole batch (one TLS
                // handshake) — per-tile connections made downloads crawl.
                let urls: Vec<String> = tiles
                    .iter()
                    .map(|t| {
                        metis_mesh_core::map_tiles::tile_url(
                            t.topo,
                            u32::from(t.z),
                            t.x as i32,
                            t.y,
                        )
                    })
                    .collect();
                let fetched = crate::net_market::fetch_https_batch(
                    stack,
                    &urls,
                    96 * 1024,
                    "MetisMeshOS/0.1 (LILYGO T-Deck Plus; mesh node map)",
                )
                .await;
                for (t, res) in tiles.iter().zip(fetched) {
                    match res {
                        Ok(bytes) => {
                            ok += 1;
                            emit(WirelessEvent::MapTileFetched {
                                topo: t.topo,
                                z: t.z,
                                x: t.x,
                                y: t.y,
                                bytes,
                            });
                        }
                        Err(err) => {
                            failed += 1;
                            println!(
                                "Metis Mesh OS: map tile z{} {}/{} failed: {}",
                                t.z, t.x, t.y, err
                            );
                        }
                    }
                }
                println!("Metis Mesh OS: map tiles fetch done ({ok}/{total} ok, {failed} failed)");
                emit(WirelessEvent::MapTilesFetchDone { ok, failed });
            }

            // Bluetooth commands never reach this queue (see `send_cmd`).
            _ => {}
        }
    }
}

async fn connect_wifi(
    ctrl: &mut WifiController<'static>,
    stack: NetStack<'_>,
    ssid: &str,
    passphrase: &str,
) {
    emit(WirelessEvent::WifiState {
        connected: false,
        ssid: String::from(ssid),
        status: format!("Connecting to {ssid}..."),
    });

    let Ok(ssid_v) = Ssid::try_from(ssid) else {
        emit(WirelessEvent::WifiError(String::from("SSID too long (max 32)")));
        return;
    };
    let auth = if passphrase.is_empty() {
        AuthenticationMethodConfig::Open
    } else if passphrase.len() < 8 {
        emit(WirelessEvent::WifiError(String::from(
            "Passphrase too short (min 8)",
        )));
        return;
    } else {
        match Password::try_from(passphrase) {
            // `WpaWpa2Personal` sets the minimum auth threshold to WPA/WPA2 while
            // still allowing WPA2-Personal and WPA2/WPA3-Transition (PMF capable).
            Ok(p) => AuthenticationMethodConfig::WpaWpa2Personal(p),
            Err(_) => {
                emit(WirelessEvent::WifiError(String::from(
                    "Passphrase too long (max 64)",
                )));
                return;
            }
        }
    };

    let sta = StationConfig::default()
        .with_ssid(ssid_v)
        .with_authentication(auth)
        .with_scan_method(ScanMethod::AllChannels)
        .with_failure_retry_cnt(5)
        .with_beacon_timeout(12);

    const MAX_ATTEMPTS: u8 = 2;
    for attempt in 1..=MAX_ATTEMPTS {
        let _ = ctrl.disconnect_async().await;
        if ctrl.set_config(&WifiConfig::Station(sta.clone())).is_err() {
            println!("Metis Mesh OS: Wi-Fi config rejected");
            emit(WirelessEvent::WifiError(String::from("Invalid Wi-Fi config")));
            return;
        }
        println!(
            "Metis Mesh OS: Wi-Fi connecting to '{}' (pass_len={}, attempt={}/{})...",
            ssid,
            passphrase.len(),
            attempt,
            MAX_ATTEMPTS
        );

        match with_timeout(Duration::from_secs(15), ctrl.connect_async()).await {
            Ok(Ok(info)) => {
                println!(
                    "Metis Mesh OS: Wi-Fi associated '{}' (ch={}, auth={:?}), waiting for DHCP...",
                    ssid, info.channel, info.authmode
                );
                emit(WirelessEvent::WifiState {
                    connected: true,
                    ssid: String::from(ssid),
                    status: format!("Connected: {ssid} (DHCP…)"),
                });
                // Give DHCP longer — busy APs often associate quickly but lease slowly.
                // On timeout, keep waiting a bit more before declaring no IP (OTA/DNS need it).
                let status = match with_timeout(Duration::from_secs(20), stack.wait_config_up()).await
                {
                    Ok(()) => dhcp_status_line(stack, ssid),
                    Err(_) => {
                        println!(
                            "Metis Mesh OS: DHCP slow on '{}'; waiting 10s more…",
                            ssid
                        );
                        match with_timeout(Duration::from_secs(10), stack.wait_config_up()).await {
                            Ok(()) => dhcp_status_line(stack, ssid),
                            Err(_) => {
                                println!("Metis Mesh OS: DHCP timed out on '{}'", ssid);
                                format!("Connected: {ssid} (no IP)")
                            }
                        }
                    }
                };
                emit(WirelessEvent::WifiState {
                    connected: true,
                    ssid: String::from(ssid),
                    status,
                });
                // Clock source: any HTTPS response's `Date:` header sets the wall clock
                // (see `net_market::take_net_time`). The OTA manifest is tiny.
                if stack.is_config_up() {
                    let _ = crate::net_market::fetch_https(
                        stack,
                        metis_mesh_core::ota::DEFAULT_OTA_MANIFEST_URL,
                        1024,
                    )
                    .await;
                }
                return;
            }
            Ok(Err(e)) => {
                println!(
                    "Metis Mesh OS: Wi-Fi connect failed (attempt {}/{}: {:?})",
                    attempt, MAX_ATTEMPTS, e
                );
                let transient = matches!(
                    e,
                    ConnectionError::Failed(info)
                        if matches!(
                            info.reason,
                            DisconnectReason::AuthenticationExpired
                                | DisconnectReason::NoAccessPointFound
                                | DisconnectReason::BeaconTimeout
                        )
                );
                if transient && attempt < MAX_ATTEMPTS {
                    Timer::after_millis(450).await;
                    continue;
                }
                let (status, toast) = match e {
                    ConnectionError::Failed(info) => match info.reason {
                        DisconnectReason::FourWayHandshakeTimeout
                        | DisconnectReason::MicFailure
                        | DisconnectReason::HandshakeTimeout
                        | DisconnectReason::AuthenticationFailed => (
                            String::from("Wrong password"),
                            format!("{ssid}: wrong password"),
                        ),
                        DisconnectReason::AuthenticationExpired => (
                            format!("Auth expired ({} dBm)", info.rssi),
                            format!("{ssid}: auth expired (check pw / WPA2)"),
                        ),
                        DisconnectReason::NoAccessPointFound => (
                            String::from("AP not found"),
                            format!("{ssid} not found (2.4 GHz)"),
                        ),
                        DisconnectReason::NoAccessPointFoundWithCompatibleSecurity
                        | DisconnectReason::NoAccessPointFoundInAuthmodeThreshold => (
                            String::from("Unsupported security"),
                            format!("{ssid}: needs WPA2 or Open"),
                        ),
                        _ => (
                            format!("Failed ({:?})", info.reason),
                            format!("Could not connect to {ssid}"),
                        ),
                    },
                    _ => (
                        String::from("Radio error"),
                        format!("Could not connect to {ssid}"),
                    ),
                };
                emit(WirelessEvent::WifiState {
                    connected: false,
                    ssid: String::from(ssid),
                    status,
                });
                emit(WirelessEvent::WifiError(toast));
                return;
            }
            Err(_) => {
                println!(
                    "Metis Mesh OS: Wi-Fi connect timed out (attempt {}/{})",
                    attempt, MAX_ATTEMPTS
                );
                let _ = ctrl.disconnect_async().await;
                if attempt < MAX_ATTEMPTS {
                    Timer::after_millis(450).await;
                    continue;
                }
                emit(WirelessEvent::WifiState {
                    connected: false,
                    ssid: String::from(ssid),
                    status: String::from("Connect timed out"),
                });
                emit(WirelessEvent::WifiError(String::from(
                    "Wi-Fi connection timed out",
                )));
                return;
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Bluetooth LE (MeshCore companion over Nordic UART Service)
// ---------------------------------------------------------------------------------------------

/// Number of HCI packet slots the controller buffers.
const CONTROLLER_SLOTS: usize = 20;
/// Concurrent connections (the MeshCore app uses one).
const BLE_CONNECTIONS: usize = 1;
/// L2CAP channels: signalling, ATT and SMP.
const BLE_CHANNELS: usize = 3;
/// Advertising sets.
const BLE_ADV_SETS: usize = 1;
/// Bond table size (matches `bonds::MAX_BONDS`).
const BLE_BONDS: usize = bonds::MAX_BONDS;
/// Largest companion frame over NUS (ATT MTU 255 minus 3-byte header).
const NUS_FRAME_MAX: usize = companion::MAX_FRAME_LEN;

type BleController = ExternalController<BleConnector<'static>, CONTROLLER_SLOTS>;
type BleResources = HostResources<BleController, DefaultPacketPool, BLE_CONNECTIONS, BLE_CHANNELS, BLE_ADV_SETS, BLE_BONDS>;
type BleStack<'a> = Stack<'a, BleController, DefaultPacketPool>;

/// Set while a `CompanionServer` exists. The vendored GATT macros reuse one static buffer per
/// large characteristic across server builds, so two live servers would alias that storage.
static GATT_SERVER_LIVE: AtomicBool = AtomicBool::new(false);

/// Held for the lifetime of one `CompanionServer`; releases the slot on drop (any exit path).
struct GattServerSlot;

impl GattServerSlot {
    fn acquire() -> Option<Self> {
        GATT_SERVER_LIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| GattServerSlot)
    }
}

impl Drop for GattServerSlot {
    fn drop(&mut self) {
        GATT_SERVER_LIVE.store(false, Ordering::Release);
    }
}

/// GATT server: MeshCore companion NUS + contact-transfer + framework file-xfer.
#[gatt_server]
struct CompanionServer {
    nus: NusService,
    xfer: XferService,
    fxfer: FileXferService,
}

/// Contact-transfer service (UUIDs in `metis_mesh_core::ble`; literals must match).
/// A sender writes one contact envelope to `contact`; the receiver answers on
/// `status` (0 pending, 1 accepted, 2 declined) once the user decides.
#[gatt_service(uuid = "3f6a1c8e-9d4b-4e7a-b2c5-8d1f0a9e6c01")]
struct XferService {
    #[characteristic(uuid = "3f6a1c8e-9d4b-4e7a-b2c5-8d1f0a9e6c02", write, write_without_response, value = heapless::Vec::new())]
    contact: heapless::Vec<u8, MAX_ENVELOPE_LEN>,
    #[characteristic(uuid = "3f6a1c8e-9d4b-4e7a-b2c5-8d1f0a9e6c03", read, notify, value = 0u8)]
    status: u8,
}

/// Framework chunked file transfer (`perm::BLE_XFER`). Control carries MMXF frames;
/// Data carries `[seq u16 | payload]`.
#[gatt_service(uuid = "3f6a1c8e-9d4b-4e7a-b2c5-8d1f0a9e6d01")]
struct FileXferService {
    #[characteristic(uuid = "3f6a1c8e-9d4b-4e7a-b2c5-8d1f0a9e6d02", write, write_without_response, notify, value = heapless::Vec::new())]
    control: heapless::Vec<u8, { metis_mesh_core::fxfer::FXFER_MAX_CTRL }>,
    #[characteristic(uuid = "3f6a1c8e-9d4b-4e7a-b2c5-8d1f0a9e6d03", write, write_without_response, value = heapless::Vec::new())]
    data: heapless::Vec<u8, { metis_mesh_core::fxfer::FXFER_MAX_DATA }>,
}

#[gatt_service(uuid = "6e400001-b5a3-f393-e0a9-e50e24dcca9e")]
struct NusService {
    /// Companion requests from the app (one write = one frame).
    #[characteristic(uuid = "6e400002-b5a3-f393-e0a9-e50e24dcca9e", write, write_without_response, value = heapless::Vec::new())]
    rx: heapless::Vec<u8, NUS_FRAME_MAX>,
    /// Companion responses to the app (notifications, one frame each).
    #[characteristic(uuid = "6e400003-b5a3-f393-e0a9-e50e24dcca9e", read, notify, value = heapless::Vec::new())]
    tx: heapless::Vec<u8, NUS_FRAME_MAX>,
}

/// One advertisement report collected during a scan.
struct ScanReport {
    addr: [u8; 6],
    random: bool,
    rssi: i8,
    name: Option<String>,
    has_nus_service: bool,
    has_xfer_service: bool,
    has_fxfer_service: bool,
}

/// Receives advertisement reports from the BLE runner while a scan is active.
struct ScanHandler;

impl EventHandler for ScanHandler {
    fn on_adv_reports(&self, reports: bt_hci::param::LeAdvReportsIter) {
        for report in reports.flatten() {
            let parsed = parse_adv_data(report.data);
            let addr = bd_bytes(&report.addr);
            let _ = SCAN_REPORTS.try_send(ScanReport {
                addr,
                random: report.addr_kind == AddrKind::RANDOM,
                rssi: report.rssi,
                name: parsed.name,
                has_nus_service: parsed.has_nus_service,
                has_xfer_service: parsed.has_xfer_service,
                has_fxfer_service: parsed.has_fxfer_service,
            });
        }
    }
}

/// Persistent Bluetooth settings the task keeps across sessions.
struct BleConfig {
    enabled: bool,
    companion: bool,
    name: String,
    pin: u32,
    bonds: Vec<BondRecord>,
    snapshot: Option<CompanionSnapshot>,
    /// Outbound companion frames waiting for `SYNC_NEXT_MESSAGE` while the link is down.
    offline: OfflineMsgQueue,
    /// True while [`serve_connection`] holds an active MeshCore app link.
    phone_connected: bool,
    /// Transfer Receive screen is open: advertise the Xfer service UUID.
    xfer_receive: bool,
    /// File-xfer Receive armed: advertise the framework file-xfer UUID.
    fxfer_receive: bool,
    /// Queued Transfer send (addr, random, envelope) awaiting the central flow.
    pending_xfer_send: Option<([u8; 6], bool, Vec<u8>)>,
    /// Queued file send (addr, random, file bytes, name).
    pending_fxfer_send: Option<([u8; 6], bool, Vec<u8>, String)>,
    /// Pending control notify payload for an active file-xfer GATT connection.
    pending_fxfer_ctrl_notify: Option<Vec<u8>>,
}

impl BleConfig {
    fn new() -> Self {
        Self {
            enabled: false,
            companion: true,
            name: String::from("Metis"),
            pin: DEFAULT_BT_PIN,
            bonds: Vec::new(),
            snapshot: None,
            offline: OfflineMsgQueue::new(),
            phone_connected: false,
            xfer_receive: false,
            fxfer_receive: false,
            pending_xfer_send: None,
            pending_fxfer_send: None,
            pending_fxfer_ctrl_notify: None,
        }
    }

    /// Inserts or replaces the bond for the same peer identity, keeping at most `BLE_BONDS`.
    fn upsert_bond(&mut self, rec: BondRecord) {
        if let Some(existing) = self
            .bonds
            .iter_mut()
            .find(|b| b.addr == rec.addr && b.random_addr == rec.random_addr)
        {
            *existing = rec;
            return;
        }
        if self.bonds.len() >= bonds::MAX_BONDS {
            self.bonds.remove(0);
        }
        self.bonds.push(rec);
    }

    fn encoded_bonds(&self) -> Vec<u8> {
        bonds::encode_bonds(&self.bonds)
    }
}

/// What a command means for the running BLE session.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    /// Keep going with the current session.
    Continue,
    /// Rebuild the BLE session (name, advertising mode or bonds changed).
    Restart,
    /// Turn Bluetooth off.
    Stop,
    /// Run a scan now (only when not connected).
    Scan,
    /// Scan for Xfer receivers now (only when not connected).
    XferScan,
    /// Run the queued contact send now (only when not connected).
    XferSend,
    /// Scan for file-xfer receivers.
    FxferScan,
    /// Run the queued file send.
    FxferSend,
}

/// Owns the BLE controller. A session is created when Bluetooth is turned on and torn down when
/// it is turned off or its configuration changes.
#[embassy_executor::task]
pub async fn ble_task(bt: BT<'static>) {
    let mut cfg = BleConfig::new();

    loop {
        if !cfg.enabled {
            let cmd = BLE_CMDS.receive().await;
            match apply_command(cmd, &mut cfg) {
                Flow::Scan => {
                    emit(WirelessEvent::BtError(String::from("Turn Bluetooth on to scan")));
                    emit(WirelessEvent::BtScanResults(Vec::new()));
                }
                Flow::XferScan => emit(WirelessEvent::XferPeers(Vec::new())),
                Flow::XferSend => {
                    cfg.pending_xfer_send = None;
                    emit(WirelessEvent::XferSendResult(
                        false,
                        String::from("Bluetooth is off"),
                    ));
                }
                Flow::FxferScan => emit(WirelessEvent::FxferPeers(Vec::new())),
                Flow::FxferSend => {
                    cfg.pending_fxfer_send = None;
                    emit(WirelessEvent::FxferSendResult(
                        false,
                        String::from("Bluetooth is off"),
                    ));
                }
                _ => {}
            }
            continue;
        }

        match run_session(&bt, &mut cfg).await {
            Flow::Restart | Flow::Continue => {}
            Flow::Stop => {
                cfg.enabled = false;
                println!("Metis Mesh OS: Bluetooth LE stopped");
                emit(WirelessEvent::BtState {
                    status: String::new(),
                    connected: false,
                });
            }
            // Scans and sends run inside the session; they never end it.
            Flow::Scan | Flow::XferScan | Flow::XferSend | Flow::FxferScan | Flow::FxferSend => {}
        }
    }
}

/// Applies a command that does not need the radio itself and reports what the session must do.
fn apply_command(cmd: WirelessCmd, cfg: &mut BleConfig) -> Flow {
    match cmd {
        WirelessCmd::SetBtEnabled {
            enabled,
            companion_ble,
            device_name,
        } => {
            if !enabled {
                cfg.enabled = false;
                cfg.xfer_receive = false;
                cfg.fxfer_receive = false;
                cfg.pending_xfer_send = None;
                cfg.pending_fxfer_send = None;
                cfg.pending_fxfer_ctrl_notify = None;
                return Flow::Stop;
            }
            let name_changed = !device_name.is_empty() && device_name != cfg.name;
            let companion_changed = companion_ble != cfg.companion;
            let was_enabled = cfg.enabled;
            cfg.enabled = true;
            cfg.companion = companion_ble;
            if !device_name.is_empty() {
                cfg.name = device_name;
            }
            if was_enabled && (name_changed || companion_changed) {
                Flow::Restart
            } else {
                Flow::Continue
            }
        }
        WirelessCmd::BtScan => Flow::Scan,
        WirelessCmd::SetBtPin { pin } => {
            if pin != cfg.pin {
                cfg.pin = pin;
                set_fixed_passkey(Some(pin));
                println!("Metis Mesh OS: Bluetooth PIN updated");
            }
            Flow::Continue
        }
        WirelessCmd::LoadBonds { blob } => match bonds::decode_stored(&blob) {
            Ok(records) if records.is_empty() => {
                // Blank bond slot: nothing was ever paired on this device. Not an error.
                cfg.bonds.clear();
                Flow::Continue
            }
            Ok(records) => {
                println!("Metis Mesh OS: restored {} BLE bond(s)", records.len());
                cfg.bonds = records;
                if cfg.enabled { Flow::Restart } else { Flow::Continue }
            }
            Err(e) => {
                println!("Metis Mesh OS: stored BLE bonds unreadable ({e:?}), starting empty");
                cfg.bonds.clear();
                Flow::Continue
            }
        },
        WirelessCmd::ForgetBonds => {
            cfg.bonds.clear();
            emit(WirelessEvent::BtBondsChanged(cfg.encoded_bonds()));
            if cfg.enabled { Flow::Restart } else { Flow::Continue }
        }
        WirelessCmd::SetCompanionInfo(snapshot) => {
            cfg.snapshot = Some(*snapshot);
            Flow::Continue
        }
        WirelessCmd::XferReceiveStart => {
            if cfg.enabled && !cfg.xfer_receive {
                cfg.fxfer_receive = false;
                cfg.xfer_receive = true;
                emit(WirelessEvent::XferState(String::from(
                    "Advertising — waiting for a contact card",
                )));
                println!("Metis Mesh OS: Xfer receive advertising on");
            } else if !cfg.enabled {
                emit(WirelessEvent::XferState(String::from("Turn Bluetooth on first")));
            }
            Flow::Continue
        }
        WirelessCmd::XferReceiveStop => {
            cfg.xfer_receive = false;
            Flow::Continue
        }
        WirelessCmd::XferScanReceivers => Flow::XferScan,
        WirelessCmd::XferSendContact { addr, random, payload } => {
            cfg.pending_xfer_send = Some((addr, random, payload));
            Flow::XferSend
        }
        // The decision is applied by `serve_connection`, which owns the live
        // GATT connection; anywhere else there is no sender waiting on it.
        WirelessCmd::XferDecision(_) => Flow::Continue,
        WirelessCmd::FxferReceiveStart => {
            if cfg.enabled && !cfg.fxfer_receive {
                cfg.xfer_receive = false;
                cfg.fxfer_receive = true;
                emit(WirelessEvent::FxferState(String::from(
                    "Advertising — waiting for a file",
                )));
                println!("Metis Mesh OS: File-xfer receive advertising on");
            } else if !cfg.enabled {
                emit(WirelessEvent::FxferState(String::from("Turn Bluetooth on first")));
            }
            Flow::Continue
        }
        WirelessCmd::FxferReceiveStop => {
            cfg.fxfer_receive = false;
            Flow::Continue
        }
        WirelessCmd::FxferScanReceivers => Flow::FxferScan,
        WirelessCmd::FxferSendFile {
            addr,
            random,
            file,
            name,
        } => {
            cfg.pending_fxfer_send = Some((addr, random, file, name));
            Flow::FxferSend
        }
        WirelessCmd::FxferDecision(accepted) => {
            use metis_mesh_core::fxfer::{
                encode_ctrl, FxferCtrl, FXFER_NACK_DECLINED,
            };
            let frame = if accepted {
                encode_ctrl(&FxferCtrl::Ack { next_seq: 0 })
            } else {
                encode_ctrl(&FxferCtrl::Nack {
                    reason: FXFER_NACK_DECLINED,
                })
            };
            cfg.pending_fxfer_ctrl_notify = Some(frame);
            Flow::Continue
        }
        WirelessCmd::FxferCancel => {
            use metis_mesh_core::fxfer::{encode_ctrl, FxferCtrl};
            cfg.pending_fxfer_ctrl_notify =
                Some(encode_ctrl(&FxferCtrl::Cancel { reason: 0 }));
            cfg.fxfer_receive = false;
            cfg.pending_fxfer_send = None;
            Flow::Continue
        }
        WirelessCmd::FxferNotifyCtrl(frame) => {
            cfg.pending_fxfer_ctrl_notify = Some(frame);
            Flow::Continue
        }
        WirelessCmd::CompanionEnqueueMsg(frame) => {
            cfg.offline.push(frame);
            Flow::Continue
        }
        WirelessCmd::CompanionNotify(_) => Flow::Continue,
        // Wi-Fi commands are routed to `wifi_task`.
        _ => Flow::Continue,
    }
}

/// Converts a persisted record to the stack's bond type.
fn to_bond_information(rec: &BondRecord) -> BondInformation {
    let kind = if rec.random_addr {
        AddrKind::RANDOM
    } else {
        AddrKind::PUBLIC
    };
    BondInformation {
        ltk: LongTermKey::new(rec.ltk),
        identity: Identity {
            addr: Address::new(kind, BdAddr::new(rec.addr)),
            irk: rec.irk.and_then(IdentityResolvingKey::new),
        },
        is_bonded: true,
        security_level: if rec.authenticated {
            SecurityLevel::EncryptedAuthenticated
        } else {
            SecurityLevel::Encrypted
        },
    }
}

/// Converts a finished pairing into the persisted record.
fn from_bond_information(bond: &BondInformation) -> BondRecord {
    BondRecord {
        random_addr: bond.identity.addr.kind == AddrKind::RANDOM,
        addr: bd_bytes(&bond.identity.addr.addr),
        ltk: bond.ltk.0,
        irk: bond.identity.irk.map(|k| k.0.get()),
        authenticated: matches!(bond.security_level, SecurityLevel::EncryptedAuthenticated),
    }
}

/// Copies a stack address into a plain 6-byte array (least significant byte first).
fn bd_bytes(addr: &BdAddr) -> [u8; 6] {
    let mut out = [0u8; 6];
    out.copy_from_slice(addr.raw());
    out
}

/// Static random device address derived from the factory MAC (top two bits set as required).
fn device_random_address() -> [u8; 6] {
    let mut addr = [0u8; 6];
    addr.copy_from_slice(esp_hal::efuse::base_mac_address().as_bytes());
    addr[5] |= 0xC0;
    addr
}

/// Builds one BLE session and runs it until a command or error ends it.
async fn run_session(bt: &BT<'static>, cfg: &mut BleConfig) -> Flow {
    // SAFETY: the previous session (and its BleConnector, which owns the BT peripheral) was
    // dropped before this function returns, so only one connector exists at a time.
    let periph = unsafe { bt.clone_unchecked() };
    let connector = match BleConnector::new(periph, Default::default()) {
        Ok(c) => c,
        Err(e) => {
            println!("Metis Mesh OS: BLE controller init failed ({e:?})");
            emit(WirelessEvent::BtError(String::from("Bluetooth init failed")));
            return Flow::Stop;
        }
    };
    let controller = ExternalController::<_, CONTROLLER_SLOTS>::new(connector);
    let mut resources = BleResources::new();

    let stack = trouble_host::new(controller, &mut resources)
        .set_random_address(Address::random(device_random_address()))
        .set_io_capabilities(IoCapabilities::DisplayOnly)
        .build();
    for rec in &cfg.bonds {
        if stack.add_bond_information(to_bond_information(rec)).is_err() {
            println!("Metis Mesh OS: could not restore one BLE bond");
        }
    }
    set_fixed_passkey(Some(cfg.pin));

    let device_name = cfg.name.clone();
    // Declared before `server` so it is dropped after it.
    let Some(_server_slot) = GattServerSlot::acquire() else {
        println!("Metis Mesh OS: GATT server still active; not starting a second one");
        emit(WirelessEvent::BtError(String::from("Bluetooth busy, try again")));
        return Flow::Stop;
    };
    let server = match CompanionServer::new_with_config(GapConfig::Peripheral(PeripheralConfig {
        name: &device_name,
        appearance: &appearance::UNKNOWN,
    })) {
        Ok(server) => server,
        Err(_) => {
            println!("Metis Mesh OS: GATT server setup failed");
            emit(WirelessEvent::BtError(String::from("GATT server failed")));
            return Flow::Stop;
        }
    };

    let mut peripheral = stack.peripheral();
    let mut runner = stack.runner();
    println!("Metis Mesh OS: Bluetooth LE session started as '{}'", cfg.name);

    let app = run_app(&stack, &mut peripheral, &server, cfg);
    let runner_loop = runner.run_with_handler(&ScanHandler);
    match select(runner_loop, app).await {
        Either::First(Err(_)) => {
            println!("Metis Mesh OS: BLE host stopped unexpectedly");
            emit(WirelessEvent::BtError(String::from("Bluetooth stopped, restarting")));
            Flow::Restart
        }
        Either::First(Ok(())) => Flow::Restart,
        Either::Second(flow) => flow,
    }
}

/// Advertising, connection and scanning loop for one session.
async fn run_app(
    stack: &BleStack<'_>,
    peripheral: &mut Peripheral<'_, BleController, DefaultPacketPool>,
    server: &CompanionServer<'_>,
    cfg: &mut BleConfig,
) -> Flow {
    loop {
        // A send queued while a connection was up (card return leg) runs first.
        if let Some((addr, random, payload)) = cfg.pending_xfer_send.take() {
            xfer_send(stack, addr, random, &payload).await;
            continue;
        }
        if let Some((addr, random, file, name)) = cfg.pending_fxfer_send.take() {
            fxfer_send(stack, addr, random, &file, &name).await;
            continue;
        }
        if !cfg.companion && !cfg.xfer_receive && !cfg.fxfer_receive {
            emit(WirelessEvent::BtState {
                status: format!("BLE ready ({}), not advertising", cfg.name),
                connected: false,
            });
            let cmd = BLE_CMDS.receive().await;
            let flow = apply_command(cmd, cfg);
            if let Some(end) = run_idle_flow(stack, cfg, flow).await {
                return end;
            }
            continue;
        }

        let (adv_buf, adv_len) = build_adv_payload(&cfg.name);
        // While Receive is open, scan response carries Xfer or File-xfer UUID
        // instead of NUS so senders can find receivers.
        let (rsp_buf, rsp_len) = if cfg.fxfer_receive {
            build_fxfer_scan_rsp()
        } else if cfg.xfer_receive {
            build_xfer_scan_rsp()
        } else {
            build_nus_scan_rsp()
        };
        let adv_data = &adv_buf[..usize::from(adv_len)];
        let scan_data = &rsp_buf[..usize::from(rsp_len)];
        let params = AdvertisementParameters {
            interval_min: Duration::from_millis(160),
            interval_max: Duration::from_millis(240),
            ..Default::default()
        };
        emit(WirelessEvent::BtState {
            status: if cfg.fxfer_receive {
                format!("Advertising FileXfer ({})", cfg.name)
            } else if cfg.xfer_receive {
                format!("Advertising Xfer ({})", cfg.name)
            } else {
                format!("Advertising ({})", cfg.name)
            },
            connected: false,
        });

        let advertising = peripheral.advertise(
            &params,
            Advertisement::ConnectableScannableUndirected { adv_data, scan_data },
        );
        match select(advertising, BLE_CMDS.receive()).await {
            Either::First(Ok(advertiser)) => {
                // Keep draining commands while waiting for a phone: otherwise queued messages
                // overflow the channel and Bluetooth off / rename / receive wait for a connection.
                let adv_key = AdvKey::of(cfg);
                let outcome = {
                    let mut accept = core::pin::pin!(advertiser.accept());
                    loop {
                        match select(accept.as_mut(), BLE_CMDS.receive()).await {
                            Either::First(result) => break Ok(result),
                            Either::Second(cmd) => {
                                let flow = apply_command(cmd, cfg);
                                if flow == Flow::Continue && AdvKey::of(cfg) == adv_key {
                                    continue;
                                }
                                // Dropping `accept` stops advertising before the flow runs.
                                break Err(flow);
                            }
                        }
                    }
                };
                match outcome {
                    Ok(Ok(conn)) => {
                        crate::companion_link::set_phone_live(false);
                        let flow = serve_connection(server, conn, cfg).await;
                        crate::companion_link::set_phone_live(false);
                        if let Some(flow) = flow {
                            return flow;
                        }
                    }
                    Ok(Err(_)) => {
                        println!("Metis Mesh OS: BLE accept failed");
                        Timer::after(Duration::from_millis(500)).await;
                    }
                    Err(flow) => {
                        if let Some(end) = run_idle_flow(stack, cfg, flow).await {
                            return end;
                        }
                    }
                }
            }
            Either::First(Err(_)) => {
                println!("Metis Mesh OS: BLE advertising failed");
                emit(WirelessEvent::BtError(String::from("Advertising failed")));
                Timer::after(Duration::from_secs(2)).await;
            }
            Either::Second(cmd) => {
                let flow = apply_command(cmd, cfg);
                if let Some(end) = run_idle_flow(stack, cfg, flow).await {
                    return end;
                }
            }
        }
    }
}

/// The settings that shape the advertisement; a change means advertising must restart.
#[derive(PartialEq, Eq)]
struct AdvKey {
    name: String,
    companion: bool,
    xfer_receive: bool,
    fxfer_receive: bool,
}

impl AdvKey {
    fn of(cfg: &BleConfig) -> Self {
        AdvKey {
            name: cfg.name.clone(),
            companion: cfg.companion,
            xfer_receive: cfg.xfer_receive,
            fxfer_receive: cfg.fxfer_receive,
        }
    }
}

/// Runs a command outcome while no phone is connected. Returns the flow that ends the session
/// (Bluetooth off or restart), or `None` to keep going.
async fn run_idle_flow(stack: &BleStack<'_>, cfg: &mut BleConfig, flow: Flow) -> Option<Flow> {
    match flow {
        Flow::Continue => {}
        Flow::Scan => {
            let devices = scan_nearby(stack).await;
            emit(WirelessEvent::BtScanResults(devices));
        }
        Flow::XferScan => {
            let peers = scan_receivers(stack).await;
            emit(WirelessEvent::XferPeers(peers));
        }
        Flow::XferSend => {
            if let Some((addr, random, payload)) = cfg.pending_xfer_send.take() {
                xfer_send(stack, addr, random, &payload).await;
            }
        }
        Flow::FxferScan => {
            let peers = scan_fxfer_receivers(stack).await;
            emit(WirelessEvent::FxferPeers(peers));
        }
        Flow::FxferSend => {
            if let Some((addr, random, file, name)) = cfg.pending_fxfer_send.take() {
                fxfer_send(stack, addr, random, &file, &name).await;
            }
        }
        other => return Some(other),
    }
    None
}

/// Serves one connected MeshCore app until it disconnects. Returns `Some(flow)` when the
/// session must end (Bluetooth off or configuration change), otherwise `None`.
async fn serve_connection(
    server: &CompanionServer<'_>,
    conn: Connection<'_, DefaultPacketPool>,
    cfg: &mut BleConfig,
) -> Option<Flow> {
    let peer = format_mac(&bd_bytes(&conn.peer_address().addr));
    // Bonding must be allowed per connection before SMP pairing starts (default is off).
    if conn.set_bondable(true).is_err() {
        println!("Metis Mesh OS: could not enable bonding for this connection");
    }
    println!("Metis Mesh OS: BLE app connected ({peer})");
    cfg.phone_connected = true;
    emit(WirelessEvent::BtState {
        status: format!("Connected: {peer}"),
        connected: true,
    });

    let gatt = match conn.with_attribute_server(server) {
        Ok(gatt) => gatt,
        Err(_) => {
            println!("Metis Mesh OS: GATT attach failed");
            return None;
        }
    };

    loop {
        match select(gatt.next(), BLE_CMDS.receive()).await {
            Either::First(event) => match event {
                GattConnectionEvent::Disconnected { .. } => {
                    println!("Metis Mesh OS: BLE app disconnected");
                    cfg.phone_connected = false;
                    return None;
                }
                GattConnectionEvent::PassKeyDisplay(_) => {
                    emit(WirelessEvent::BtState {
                        status: format!("Pairing: enter PIN {:06} on phone", cfg.pin),
                        connected: true,
                    });
                }
                GattConnectionEvent::PairingComplete { bond, .. } => {
                    if let Some(bond) = bond {
                        cfg.upsert_bond(from_bond_information(&bond));
                        println!("Metis Mesh OS: BLE pairing complete, bonds: {}", cfg.bonds.len());
                        emit(WirelessEvent::BtBondsChanged(cfg.encoded_bonds()));
                    }
                    emit(WirelessEvent::BtState {
                        status: format!("Paired: {peer}"),
                        connected: true,
                    });
                }
                GattConnectionEvent::PairingFailed(_) => {
                    println!("Metis Mesh OS: BLE pairing failed");
                    emit(WirelessEvent::BtState {
                        status: format!("Pairing failed: {peer}"),
                        connected: true,
                    });
                }
                GattConnectionEvent::Gatt { event } => {
                    handle_gatt_event(server, &gatt, event, cfg).await;
                }
                _ => {}
            },
            Either::Second(cmd) => match cmd {
                WirelessCmd::CompanionNotify(frame) => {
                    if server
                        .nus
                        .tx
                        .notify_raw(&gatt, &frame, false)
                        .await
                        .is_err()
                    {
                        println!("Metis Mesh OS: companion notify not delivered");
                    }
                }
                WirelessCmd::CompanionEnqueueMsg(frame) => {
                    let _ = apply_command(WirelessCmd::CompanionEnqueueMsg(frame), cfg);
                    if server
                        .nus
                        .tx
                        .notify_raw(&gatt, &encode_push_msg_waiting(), false)
                        .await
                        .is_err()
                    {
                        println!("Metis Mesh OS: companion MSG_WAITING not delivered");
                    }
                }
                // The receiver's decision goes straight to the waiting sender.
                WirelessCmd::XferDecision(accepted) => {
                    let v = if accepted {
                        XFER_STATUS_ACCEPTED
                    } else {
                        XFER_STATUS_DECLINED
                    };
                    if server
                        .xfer
                        .status
                        .notify_raw(&gatt, &[v], false)
                        .await
                        .is_err()
                    {
                        println!("Metis Mesh OS: Xfer status notify failed");
                    }
                }
                WirelessCmd::FxferDecision(accepted) => {
                    let _ = apply_command(WirelessCmd::FxferDecision(accepted), cfg);
                    if let Some(frame) = cfg.pending_fxfer_ctrl_notify.take() {
                        if server
                            .fxfer
                            .control
                            .notify_raw(&gatt, &frame, false)
                            .await
                            .is_err()
                        {
                            println!("Metis Mesh OS: File-xfer control notify failed");
                        }
                    }
                }
                WirelessCmd::FxferCancel => {
                    let _ = apply_command(WirelessCmd::FxferCancel, cfg);
                    if let Some(frame) = cfg.pending_fxfer_ctrl_notify.take() {
                        let _ = server
                            .fxfer
                            .control
                            .notify_raw(&gatt, &frame, false)
                            .await;
                    }
                }
                WirelessCmd::FxferNotifyCtrl(frame) => {
                    if server
                        .fxfer
                        .control
                        .notify_raw(&gatt, &frame, false)
                        .await
                        .is_err()
                    {
                        println!("Metis Mesh OS: File-xfer ctrl notify failed");
                    }
                }
                cmd => {
                    // Drain any pending file-xfer control notify from engine.
                    if let Some(frame) = cfg.pending_fxfer_ctrl_notify.take() {
                        let _ = server
                            .fxfer
                            .control
                            .notify_raw(&gatt, &frame, false)
                            .await;
                    }
                    match apply_command(cmd, cfg) {
                    Flow::Continue => {
                        if let Some(frame) = cfg.pending_fxfer_ctrl_notify.take() {
                            let _ = server
                                .fxfer
                                .control
                                .notify_raw(&gatt, &frame, false)
                                .await;
                        }
                    }
                    Flow::Scan => emit(WirelessEvent::BtError(String::from(
                        "Disconnect the phone before scanning",
                    ))),
                    // A send requested while a sender is still connected (the
                    // receiver returning its card right after accepting) stays
                    // queued; `run_app` runs it once this connection drops.
                    Flow::XferSend => {
                        println!("Metis Mesh OS: Xfer send queued until disconnect");
                    }
                    Flow::XferScan => {
                        emit(WirelessEvent::XferSendResult(
                            false,
                            String::from("Disconnect the phone app first"),
                        ));
                    }
                    Flow::FxferSend => {
                        println!("Metis Mesh OS: File-xfer send queued until disconnect");
                    }
                    Flow::FxferScan => {
                        emit(WirelessEvent::FxferSendResult(
                            false,
                            String::from("Disconnect the phone app first"),
                        ));
                    }
                    other => {
                        gatt.raw().disconnect();
                        return Some(other);
                    }
                }
                },
            },
        }
    }
}

/// True when the GATT link is bonded + MITM (`EncryptedAuthenticated`).
#[inline]
fn link_authenticated(gatt: &GattConnection<'_, '_, DefaultPacketPool>) -> bool {
    gatt.raw()
        .security_level()
        .map(|lvl| lvl.authenticated())
        .unwrap_or(false)
}

/// Handles one GATT request from the app. Writes to the RX characteristic are companion frames.
async fn handle_gatt_event<'stack, 'server>(
    server: &CompanionServer<'_>,
    gatt: &GattConnection<'stack, 'server, DefaultPacketPool>,
    event: GattEvent<'stack, 'server, DefaultPacketPool>,
    cfg: &mut BleConfig,
) {
    match event {
        GattEvent::Write(write) if write.handle() == server.xfer.contact.handle => {
            // Xfer stays ungated: Contact Exchange has no SMP today. Gate after Xfer pairing.
            let mut frame: Vec<u8> = Vec::new();
            write.with_data(|_, data| frame.extend_from_slice(data));
            if let Ok(reply) = write.accept() {
                reply.send().await;
            }
            // A fresh write resets the decision to pending before the UI answers.
            let _ = server
                .xfer
                .status
                .notify_raw(gatt, &[XFER_STATUS_PENDING], false)
                .await;
            let peer = gatt.raw().peer_address();
            println!("Metis Mesh OS: Xfer contact write ({} B)", frame.len());
            emit(WirelessEvent::XferIncoming(
                frame,
                bd_bytes(&peer.addr),
                peer.kind == AddrKind::RANDOM,
            ));
        }
        GattEvent::Write(write) if write.handle() == server.fxfer.control.handle => {
            let mut frame: Vec<u8> = Vec::new();
            write.with_data(|_, data| frame.extend_from_slice(data));
            if let Ok(reply) = write.accept() {
                reply.send().await;
            }
            let peer = gatt.raw().peer_address();
            println!("Metis Mesh OS: File-xfer control write ({} B)", frame.len());
            emit(WirelessEvent::FxferCtrlIncoming(
                frame,
                bd_bytes(&peer.addr),
                peer.kind == AddrKind::RANDOM,
            ));
        }
        GattEvent::Write(write) if write.handle() == server.fxfer.data.handle => {
            let mut frame: Vec<u8> = Vec::new();
            write.with_data(|_, data| frame.extend_from_slice(data));
            if let Ok(reply) = write.accept() {
                reply.send().await;
            }
            println!("Metis Mesh OS: File-xfer data write ({} B)", frame.len());
            emit(WirelessEvent::FxferChunkIncoming(frame));
        }
        GattEvent::Write(write) if write.handle() == server.nus.rx.handle => {
            // Companion NUS: refuse plaintext / unauthenticated writes so the phone
            // stack can start PIN pairing (ATT Insufficient Authentication).
            if !link_authenticated(gatt) {
                println!("Metis Mesh OS: companion write refused: link not authenticated");
                if let Ok(reply) = write.reject(AttErrorCode::INSUFFICIENT_AUTHENTICATION) {
                    reply.send().await;
                }
                return;
            }

            let mut frame: Vec<u8> = Vec::new();
            write.with_data(|_, data| frame.extend_from_slice(data));
            if let Ok(reply) = write.accept() {
                reply.send().await;
            }

            // An authenticated app frame proves the phone is subscribed and listening, so the
            // main loop may now push live mesh events (adverts, ACKs, DMs, responses).
            crate::companion_link::set_phone_live(true);
            let result = match cfg.snapshot.as_ref() {
                Some(snapshot) => {
                    let mut ctx = CompanionCtx {
                        snapshot,
                        ble_pin: cfg.pin,
                        authenticated: true,
                        offline: &mut cfg.offline,
                    };
                    companion::dispatch(&frame, &mut ctx)
                }
                None => companion::CompanionResult::single_error(companion::err::BAD_STATE),
            };
            for reply in result.replies {
                if server
                    .nus
                    .tx
                    .notify_raw(gatt, &reply, false)
                    .await
                    .is_err()
                {
                    println!("Metis Mesh OS: companion reply not delivered (app not subscribed?)");
                }
            }
            if !result.intents.is_empty() {
                emit(WirelessEvent::CompanionIntents(result.intents));
            }
        }
        other => {
            if let Ok(reply) = other.accept() {
                reply.send().await;
            }
        }
    }
}

/// Active 3-second scan. Advertising must be stopped by the caller (only called when the
/// advertiser is idle or the phone is not connected).
async fn scan_nearby(stack: &BleStack<'_>) -> Vec<BleDevice> {
    while SCAN_REPORTS.try_receive().is_ok() {}

    let mut central = Scanner::new(stack.central());
    let config = ScanConfig {
        active: true,
        ..Default::default()
    };
    let session = match central.scan(&config).await {
        Ok(session) => session,
        Err(_) => {
            println!("Metis Mesh OS: BLE scan could not start");
            emit(WirelessEvent::BtError(String::from("Scan failed")));
            return Vec::new();
        }
    };
    println!("Metis Mesh OS: scanning nearby BLE devices (3 s)...");

    let mut found: Vec<ScanReport> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        match with_timeout(remaining, SCAN_REPORTS.receive()).await {
            Ok(rep) => {
                if let Some(slot) = found.iter_mut().find(|f| f.addr == rep.addr) {
                    if rep.rssi != 127 && rep.rssi > slot.rssi {
                        slot.rssi = rep.rssi;
                    }
                    if slot.name.is_none() {
                        slot.name = rep.name;
                    }
                    slot.has_nus_service |= rep.has_nus_service;
                } else if found.len() < 20 {
                    found.push(rep);
                }
            }
            Err(_) => break,
        }
    }
    drop(session);

    // MeshCore/NUS companions first, then named devices, then strongest signal.
    metis_mesh_core::small_sort::insertion_sort_by(&mut found, |a, b| {
        b.has_nus_service
            .cmp(&a.has_nus_service)
            .then_with(|| b.name.is_some().cmp(&a.name.is_some()))
            .then_with(|| b.rssi.cmp(&a.rssi))
    });
    println!("Metis Mesh OS: BLE scan found {} devices", found.len());

    found
        .into_iter()
        .map(|rep| {
            let mac = format_mac(&rep.addr);
            let name = rep
                .name
                .unwrap_or_else(|| format!("BLE {}", &mac[9..]));
            BleDevice {
                name,
                addr: mac,
                rssi: rep.rssi,
                companion: rep.has_nus_service,
            }
        })
        .collect()
}

/// Active 4-second scan collecting only devices advertising the Xfer service
/// (Transfer receivers). Mirrors [`scan_nearby`]; advertising is stopped by the caller.
async fn scan_receivers(stack: &BleStack<'_>) -> Vec<XferPeer> {
    while SCAN_REPORTS.try_receive().is_ok() {}

    let mut central = Scanner::new(stack.central());
    let config = ScanConfig {
        active: true,
        ..Default::default()
    };
    let session = match central.scan(&config).await {
        Ok(session) => session,
        Err(_) => {
            println!("Metis Mesh OS: Xfer receiver scan could not start");
            emit(WirelessEvent::XferState(String::from("Scan failed")));
            return Vec::new();
        }
    };
    println!("Metis Mesh OS: scanning for Xfer receivers (4 s)...");

    let mut found: Vec<XferPeer> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(4);
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        match with_timeout(remaining, SCAN_REPORTS.receive()).await {
            Ok(rep) => {
                if !rep.has_xfer_service {
                    continue;
                }
                if let Some(slot) = found.iter_mut().find(|f| f.addr == rep.addr) {
                    if rep.rssi != 127 && rep.rssi > slot.rssi {
                        slot.rssi = rep.rssi;
                    }
                    if slot.name.is_empty() {
                        if let Some(n) = rep.name {
                            slot.name = n;
                        }
                    }
                } else if found.len() < 8 {
                    found.push(XferPeer {
                        name: rep.name.unwrap_or_default(),
                        addr: rep.addr,
                        random: rep.random,
                        rssi: rep.rssi,
                    });
                }
            }
            Err(_) => break,
        }
    }
    drop(session);
    metis_mesh_core::small_sort::insertion_sort_by(&mut found, |a, b| b.rssi.cmp(&a.rssi));
    println!("Metis Mesh OS: Xfer scan found {} receiver(s)", found.len());
    found
}

/// Xfer UUID with the final byte swapped (service `..01`, contact `..02`, status `..03`).
/// Stored little-endian, matching `Uuid::new_long` wire order.
fn xfer_uuid(last: u8) -> trouble_host::attribute::Uuid {
    let mut bytes = XFER_SERVICE_UUID_LE;
    bytes[0] = last;
    trouble_host::attribute::Uuid::new_long(bytes)
}

/// Connects to one Xfer receiver, writes the envelope, and waits for the
/// receiver's accept/decline decision on the Status characteristic.
/// Emits exactly one `XferSendResult` (plus `XferState` progress lines).
async fn xfer_send(stack: &BleStack<'_>, addr: [u8; 6], random: bool, payload: &[u8]) {
    let kind = if random { AddrKind::RANDOM } else { AddrKind::PUBLIC };
    let target = Address::new(kind, BdAddr::new(addr));
    let targets = [target];
    let config = ConnectConfig {
        scan_config: ScanConfig {
            active: true,
            filter_accept_list: &targets,
            timeout: Duration::from_secs(10),
            ..Default::default()
        },
        connect_params: RequestedConnParams {
            min_connection_interval: Duration::from_millis(24),
            max_connection_interval: Duration::from_millis(40),
            max_latency: 0,
            min_event_length: Duration::from_millis(1),
            max_event_length: Duration::from_millis(3),
            supervision_timeout: Duration::from_secs(5),
        },
    };
    emit(WirelessEvent::XferState(String::from("Connecting…")));
    let mut central = stack.central();
    let conn = match with_timeout(Duration::from_secs(12), central.connect(&config)).await {
        Ok(Ok(conn)) => conn,
        Ok(Err(e)) => {
            println!("Metis Mesh OS: Xfer connect failed ({e:?})");
            emit(WirelessEvent::XferSendResult(
                false,
                String::from("Could not connect to receiver"),
            ));
            return;
        }
        Err(_) => {
            emit(WirelessEvent::XferSendResult(
                false,
                String::from("Receiver did not answer"),
            ));
            return;
        }
    };
    let (ok, message) = xfer_exchange(stack, &conn, payload).await;
    conn.disconnect();
    emit(WirelessEvent::XferSendResult(ok, String::from(message)));
}

/// The GATT exchange on an established Xfer connection. `client.task()` must run
/// concurrently or requests/notifications never complete.
async fn xfer_exchange(
    stack: &BleStack<'_>,
    conn: &Connection<'_, DefaultPacketPool>,
    payload: &[u8],
) -> (bool, &'static str) {
    let client = match GattClient::<BleController, DefaultPacketPool, 4>::new(stack, conn).await {
        Ok(client) => client,
        Err(_) => return (false, "GATT setup failed"),
    };
    let op = async {
        let services = match client.services_by_uuid(&xfer_uuid(0x01)).await {
            Ok(s) => s,
            Err(_) => return (false, "Transfer service not found"),
        };
        let Some(service) = services.first() else {
            return (false, "Transfer service not found");
        };
        let contact = match client
            .characteristic_by_uuid::<[u8]>(service, &xfer_uuid(0x02))
            .await
        {
            Ok(c) => c,
            Err(_) => return (false, "Contact characteristic missing"),
        };
        let status = match client
            .characteristic_by_uuid::<[u8]>(service, &xfer_uuid(0x03))
            .await
        {
            Ok(c) => c,
            Err(_) => return (false, "Status characteristic missing"),
        };
        let mut listener = match client.subscribe(&status, false).await {
            Ok(l) => l,
            Err(_) => return (false, "Could not watch for the answer"),
        };
        if client.write_characteristic(&contact, payload).await.is_err() {
            return (false, "Write failed");
        }
        emit(WirelessEvent::XferState(String::from(
            "Sent — waiting for the receiver…",
        )));
        match with_timeout(Duration::from_secs(20), listener.next()).await {
            Ok(note) => match note.as_ref().first() {
                Some(&XFER_STATUS_ACCEPTED) => (true, "Receiver saved your contact"),
                _ => (false, "Receiver declined"),
            },
            Err(_) => (false, "No answer from receiver"),
        }
    };
    match select(client.task(), op).await {
        Either::First(_) => (false, "Connection lost"),
        Either::Second(result) => result,
    }
}

fn fxfer_uuid(last: u8) -> trouble_host::attribute::Uuid {
    let mut bytes = FXFER_SERVICE_UUID_LE;
    bytes[0] = last;
    trouble_host::attribute::Uuid::new_long(bytes)
}

/// Scan for peers advertising the framework file-xfer service.
async fn scan_fxfer_receivers(stack: &BleStack<'_>) -> Vec<FxferPeer> {
    while SCAN_REPORTS.try_receive().is_ok() {}
    let mut central = Scanner::new(stack.central());
    let config = ScanConfig {
        active: true,
        ..Default::default()
    };
    let session = match central.scan(&config).await {
        Ok(session) => session,
        Err(_) => {
            emit(WirelessEvent::FxferState(String::from("Scan failed")));
            return Vec::new();
        }
    };
    println!("Metis Mesh OS: scanning for File-xfer receivers (4 s)...");
    let mut found: Vec<FxferPeer> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(4);
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        match with_timeout(remaining, SCAN_REPORTS.receive()).await {
            Ok(rep) => {
                if !rep.has_fxfer_service {
                    continue;
                }
                if let Some(slot) = found.iter_mut().find(|f| f.addr == rep.addr) {
                    if rep.rssi != 127 && rep.rssi > slot.rssi {
                        slot.rssi = rep.rssi;
                    }
                    if slot.name.is_empty() {
                        if let Some(n) = rep.name {
                            slot.name = n;
                        }
                    }
                } else if found.len() < 8 {
                    found.push(FxferPeer {
                        name: rep.name.unwrap_or_default(),
                        addr: rep.addr,
                        random: rep.random,
                        rssi: rep.rssi,
                    });
                }
            }
            Err(_) => break,
        }
    }
    drop(session);
    metis_mesh_core::small_sort::insertion_sort_by(&mut found, |a, b| b.rssi.cmp(&a.rssi));
    println!(
        "Metis Mesh OS: File-xfer scan found {} receiver(s)",
        found.len()
    );
    found
}

async fn fxfer_send(
    stack: &BleStack<'_>,
    addr: [u8; 6],
    random: bool,
    file: &[u8],
    name: &str,
) {
    use metis_mesh_core::fxfer::{file_sha256, FxferOffer, FXFER_CHUNK_PAYLOAD, FXFER_MAX_FILE};
    if file.is_empty() || file.len() as u32 > FXFER_MAX_FILE {
        emit(WirelessEvent::FxferSendResult(
            false,
            String::from("File size invalid"),
        ));
        return;
    }
    let kind = if random {
        AddrKind::RANDOM
    } else {
        AddrKind::PUBLIC
    };
    let target = Address::new(kind, BdAddr::new(addr));
    let targets = [target];
    let config = ConnectConfig {
        scan_config: ScanConfig {
            active: true,
            filter_accept_list: &targets,
            timeout: Duration::from_secs(10),
            ..Default::default()
        },
        connect_params: RequestedConnParams {
            min_connection_interval: Duration::from_millis(24),
            max_connection_interval: Duration::from_millis(40),
            max_latency: 0,
            min_event_length: Duration::from_millis(1),
            max_event_length: Duration::from_millis(3),
            supervision_timeout: Duration::from_secs(8),
        },
    };
    emit(WirelessEvent::FxferState(String::from("Connecting…")));
    let mut central = stack.central();
    let conn = match with_timeout(Duration::from_secs(12), central.connect(&config)).await {
        Ok(Ok(conn)) => conn,
        Ok(Err(_)) | Err(_) => {
            emit(WirelessEvent::FxferSendResult(
                false,
                String::from("Could not connect to receiver"),
            ));
            return;
        }
    };
    let offer = FxferOffer {
        name: String::from(name),
        size: file.len() as u32,
        sha256: file_sha256(file),
        chunk_size: FXFER_CHUNK_PAYLOAD as u16,
    };
    let (ok, message) = fxfer_exchange(stack, &conn, &offer, file).await;
    conn.disconnect();
    emit(WirelessEvent::FxferSendResult(ok, String::from(message)));
}

async fn fxfer_exchange(
    stack: &BleStack<'_>,
    conn: &Connection<'_, DefaultPacketPool>,
    offer: &metis_mesh_core::fxfer::FxferOffer,
    file: &[u8],
) -> (bool, &'static str) {
    use metis_mesh_core::fxfer::{
        decode_ctrl, encode_chunk, encode_ctrl, FxferCtrl, FXFER_CHUNK_PAYLOAD,
    };
    let client = match GattClient::<BleController, DefaultPacketPool, 4>::new(stack, conn).await {
        Ok(client) => client,
        Err(_) => return (false, "GATT setup failed"),
    };
    let op = async {
        let services = match client.services_by_uuid(&fxfer_uuid(0x01)).await {
            Ok(s) => s,
            Err(_) => return (false, "File-xfer service not found"),
        };
        let Some(service) = services.first() else {
            return (false, "File-xfer service not found");
        };
        let control = match client
            .characteristic_by_uuid::<[u8]>(service, &fxfer_uuid(0x02))
            .await
        {
            Ok(c) => c,
            Err(_) => return (false, "Control characteristic missing"),
        };
        let data = match client
            .characteristic_by_uuid::<[u8]>(service, &fxfer_uuid(0x03))
            .await
        {
            Ok(c) => c,
            Err(_) => return (false, "Data characteristic missing"),
        };
        let mut listener = match client.subscribe(&control, false).await {
            Ok(l) => l,
            Err(_) => return (false, "Could not watch control"),
        };
        let offer_frame = encode_ctrl(&FxferCtrl::Offer(offer.clone()));
        if client
            .write_characteristic(&control, &offer_frame)
            .await
            .is_err()
        {
            return (false, "Offer write failed");
        }
        emit(WirelessEvent::FxferState(String::from(
            "Offer sent — waiting…",
        )));
        // Wait for ACK (accept) or NACK.
        let note = match with_timeout(Duration::from_secs(35), listener.next()).await {
            Ok(n) => n,
            Err(_) => return (false, "No answer from receiver"),
        };
        match decode_ctrl(note.as_ref()) {
            Some(FxferCtrl::Ack { .. }) => {}
            Some(FxferCtrl::Nack { .. }) => return (false, "Receiver declined"),
            _ => return (false, "Unexpected control reply"),
        }
        let mut seq: u16 = 0;
        let mut offset = 0usize;
        while offset < file.len() {
            let end = (offset + FXFER_CHUNK_PAYLOAD).min(file.len());
            let Some(chunk) = encode_chunk(seq, &file[offset..end]) else {
                return (false, "Chunk encode failed");
            };
            if client.write_characteristic(&data, &chunk).await.is_err() {
                return (false, "Chunk write failed");
            }
            let note = match with_timeout(Duration::from_secs(10), listener.next()).await {
                Ok(n) => n,
                Err(_) => return (false, "Chunk ACK timeout"),
            };
            match decode_ctrl(note.as_ref()) {
                Some(FxferCtrl::Ack { next_seq }) if next_seq == seq.wrapping_add(1) => {}
                Some(FxferCtrl::Nack { .. }) | Some(FxferCtrl::Cancel { .. }) => {
                    return (false, "Receiver aborted");
                }
                _ => return (false, "Bad chunk ACK"),
            }
            offset = end;
            seq = seq.wrapping_add(1);
            let pct = ((offset as u64) * 100 / file.len() as u64) as i32;
            emit(WirelessEvent::FxferState(format!("Sending… {pct}%")));
        }
        let done = encode_ctrl(&FxferCtrl::Done { ok: true });
        if client.write_characteristic(&control, &done).await.is_err() {
            return (false, "Done write failed");
        }
        match with_timeout(Duration::from_secs(10), listener.next()).await {
            Ok(note) => match decode_ctrl(note.as_ref()) {
                Some(FxferCtrl::Done { ok: true }) => (true, "File transferred"),
                _ => (false, "Receiver verify failed"),
            },
            Err(_) => (false, "No Done reply"),
        }
    };
    match select(client.task(), op).await {
        Either::First(_) => (false, "Connection lost"),
        Either::Second(result) => result,
    }
}
