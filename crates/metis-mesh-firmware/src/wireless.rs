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
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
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
use metis_mesh_core::ble::{build_adv_payload, build_nus_scan_rsp, format_mac, parse_adv_data};
use metis_mesh_core::bonds::{self, BondRecord};
use metis_mesh_core::companion::{self, CompanionSnapshot};
use trouble_host::prelude::*;

/// Default Bluetooth PIN when the Settings value is missing or invalid.
pub const DEFAULT_BT_PIN: u32 = 123_456;

/// Commands sent from the UI/main loop to the radio tasks.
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
    /// Fetches `market/catalog.json` over HTTPS from GitHub.
    MarketSync,
    /// Downloads a `.MAP` bundle over HTTPS from GitHub.
    MarketDownload {
        id: String,
        file: String,
        url: String,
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
    /// Bluetooth LE status line for the UI. `connected` is true while a phone holds the link.
    BtState {
        status: String,
        connected: bool,
    },
    BtScanResults(Vec<BleDevice>),
    BtError(String),
    /// Encoded bond table (see `metis_mesh_core::bonds`). Persist it to flash.
    BtBondsChanged(Vec<u8>),
}

/// Wi-Fi commands (routed to [`wifi_task`]).
static WIFI_CMDS: Channel<CriticalSectionRawMutex, WirelessCmd, 8> = Channel::new();
/// Bluetooth commands (routed to [`ble_task`]).
static BLE_CMDS: Channel<CriticalSectionRawMutex, WirelessCmd, 8> = Channel::new();
pub static WIRELESS_EVENTS: Channel<CriticalSectionRawMutex, WirelessEvent, 16> = Channel::new();

/// Advertisement reports collected by [`ScanHandler`] while a BLE scan is running.
static SCAN_REPORTS: Channel<CriticalSectionRawMutex, ScanReport, 16> = Channel::new();

/// Non-blocking enqueue from the main loop. Commands are routed to the owning radio task.
pub fn send_cmd(cmd: WirelessCmd) {
    let result = match cmd {
        WirelessCmd::SetWifiEnabled { .. }
        | WirelessCmd::WifiScan
        | WirelessCmd::WifiConnect { .. }
        | WirelessCmd::WifiDisconnect
        | WirelessCmd::MarketSync
        | WirelessCmd::MarketDownload { .. } => WIFI_CMDS.try_send(cmd).map_err(|_| "Wi-Fi"),
        _ => BLE_CMDS.try_send(cmd).map_err(|_| "BLE"),
    };
    if result.is_err() {
        println!("Metis Mesh OS: radio command queue full, dropping command");
    }
}

fn emit(ev: WirelessEvent) {
    if WIRELESS_EVENTS.try_send(ev).is_err() {
        println!("Metis Mesh OS: wireless event queue full, dropping event");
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

    let _ = select(
        runner.run(),
        session_cmd_loop(&mut ctrl, stack, first_cmd),
    )
    .await;

    println!("Metis Mesh OS: Wi-Fi radio stopped");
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
                        out.sort_by(|a, b| b.rssi.cmp(&a.rssi));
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
                match crate::net_market::fetch_https(
                    stack,
                    metis_mesh_core::mapp::DEFAULT_MARKET_CATALOG_URL,
                    crate::net_market::MAX_MARKET_DOWNLOAD_BYTES,
                )
                .await
                {
                    Ok(bytes) => match core::str::from_utf8(&bytes) {
                        Ok(text) => match metis_mesh_core::mapp::parse_catalog_json(text) {
                            Ok(cat) => {
                                println!(
                                    "Metis Mesh OS: Market catalog synced ({} apps)",
                                    cat.apps.len()
                                );
                                emit(WirelessEvent::MarketCatalog(cat));
                            }
                            Err(e) => {
                                println!("Metis Mesh OS: Market catalog parse error ({:?})", e);
                                emit(WirelessEvent::MarketNetError(String::from(
                                    "Catalog JSON invalid",
                                )));
                            }
                        },
                        Err(_) => {
                            emit(WirelessEvent::MarketNetError(String::from(
                                "Catalog not UTF-8",
                            )));
                        }
                    },
                    Err(err) => {
                        println!("Metis Mesh OS: Market sync failed: {}", err);
                        emit(WirelessEvent::MarketNetError(format!("Sync: {err}")));
                    }
                }
            }

            WirelessCmd::MarketDownload { id: _, file, url } => {
                if !stack.is_config_up() {
                    emit(WirelessEvent::MarketNetError(String::from(
                        "No Wi-Fi IP yet",
                    )));
                    continue;
                }
                match crate::net_market::fetch_https(
                    stack,
                    &url,
                    crate::net_market::MAX_MARKET_DOWNLOAD_BYTES,
                )
                .await
                {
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
                let status = match with_timeout(Duration::from_secs(10), stack.wait_config_up()).await
                {
                    Ok(()) => {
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
                    Err(_) => {
                        println!("Metis Mesh OS: DHCP timed out on '{}'", ssid);
                        format!("Connected: {ssid} (no IP)")
                    }
                };
                emit(WirelessEvent::WifiState {
                    connected: true,
                    ssid: String::from(ssid),
                    status,
                });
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

/// Nordic UART Service exposed to the MeshCore app (RX write, TX notify).
#[gatt_server]
struct CompanionServer {
    nus: NusService,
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
    rssi: i8,
    name: Option<String>,
    has_nus_service: bool,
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
                rssi: report.rssi,
                name: parsed.name,
                has_nus_service: parsed.has_nus_service,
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
}

/// Owns the BLE controller. A session is created when Bluetooth is turned on and torn down when
/// it is turned off or its configuration changes.
#[embassy_executor::task]
pub async fn ble_task(bt: BT<'static>) {
    let mut cfg = BleConfig::new();

    loop {
        if !cfg.enabled {
            let cmd = BLE_CMDS.receive().await;
            if apply_command(cmd, &mut cfg) == Flow::Scan {
                emit(WirelessEvent::BtError(String::from("Turn Bluetooth on to scan")));
                emit(WirelessEvent::BtScanResults(Vec::new()));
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
            Flow::Scan => {}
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
        if !cfg.companion {
            emit(WirelessEvent::BtState {
                status: format!("BLE ready ({}), not advertising", cfg.name),
                connected: false,
            });
            let cmd = BLE_CMDS.receive().await;
            match apply_command(cmd, cfg) {
                Flow::Continue => {}
                Flow::Scan => {
                    let devices = scan_nearby(stack).await;
                    emit(WirelessEvent::BtScanResults(devices));
                }
                other => return other,
            }
            continue;
        }

        let (adv_buf, adv_len) = build_adv_payload(&cfg.name);
        let (rsp_buf, rsp_len) = build_nus_scan_rsp();
        let adv_data = &adv_buf[..usize::from(adv_len)];
        let scan_data = &rsp_buf[..usize::from(rsp_len)];
        let params = AdvertisementParameters {
            interval_min: Duration::from_millis(160),
            interval_max: Duration::from_millis(240),
            ..Default::default()
        };
        emit(WirelessEvent::BtState {
            status: format!("Advertising ({})", cfg.name),
            connected: false,
        });

        let advertising = peripheral.advertise(
            &params,
            Advertisement::ConnectableScannableUndirected { adv_data, scan_data },
        );
        match select(advertising, BLE_CMDS.receive()).await {
            Either::First(Ok(advertiser)) => {
                let conn = match advertiser.accept().await {
                    Ok(conn) => conn,
                    Err(_) => {
                        println!("Metis Mesh OS: BLE accept failed");
                        Timer::after(Duration::from_millis(500)).await;
                        continue;
                    }
                };
                if let Some(flow) = serve_connection(server, conn, cfg).await {
                    return flow;
                }
            }
            Either::First(Err(_)) => {
                println!("Metis Mesh OS: BLE advertising failed");
                emit(WirelessEvent::BtError(String::from("Advertising failed")));
                Timer::after(Duration::from_secs(2)).await;
            }
            Either::Second(cmd) => match apply_command(cmd, cfg) {
                Flow::Continue => {}
                Flow::Scan => {
                    let devices = scan_nearby(stack).await;
                    emit(WirelessEvent::BtScanResults(devices));
                }
                other => return other,
            },
        }
    }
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
            Either::Second(cmd) => match apply_command(cmd, cfg) {
                Flow::Continue => {}
                Flow::Scan => emit(WirelessEvent::BtError(String::from(
                    "Disconnect the phone before scanning",
                ))),
                other => {
                    gatt.raw().disconnect();
                    return Some(other);
                }
            },
        }
    }
}

/// Handles one GATT request from the app. Writes to the RX characteristic are companion frames.
async fn handle_gatt_event<'stack, 'server>(
    server: &CompanionServer<'_>,
    gatt: &GattConnection<'stack, 'server, DefaultPacketPool>,
    event: GattEvent<'stack, 'server, DefaultPacketPool>,
    cfg: &BleConfig,
) {
    match event {
        GattEvent::Write(write) if write.handle() == server.nus.rx.handle => {
            let mut frame: Vec<u8> = Vec::new();
            write.with_data(|_, data| frame.extend_from_slice(data));
            if let Ok(reply) = write.accept() {
                reply.send().await;
            }

            let response = match &cfg.snapshot {
                Some(snapshot) => companion::respond(&frame, snapshot, cfg.pin),
                None => companion::encode_error(companion::err::BAD_STATE),
            };
            if server
                .nus
                .tx
                .notify_raw(gatt, &response, false)
                .await
                .is_err()
            {
                println!("Metis Mesh OS: companion reply not delivered (app not subscribed?)");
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
    found.sort_by(|a, b| {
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
