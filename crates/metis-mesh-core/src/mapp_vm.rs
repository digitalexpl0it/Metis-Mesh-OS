//! Sandboxed `no_std` bytecode virtual machine for `.mapp` installable apps.
//!
//! Design goals:
//! - Tiny flash footprint (~15-25 KB compiled) so it fits comfortably inside the ESP32-S3 OTA slot.
//! - Runs in PSRAM with a hard instruction budget (`MAX_STEPS`) so a buggy app can never hang OS UI.
//! - Permission-gated host queries (`mapp::perm::*`) and declarative native Slint host widgets
//!   (`HostWidget`) that automatically inherit the active `Theme` and `I18n`.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::mapp::perm;

pub const MAX_STEPS: usize = 4_096;
pub const MAX_STACK: usize = 64;
pub const NUM_REGS: usize = 16;
/// Static + runtime string handles per tick (raised from 96 in API v7; RF Doctor
/// maps every finding code to text in bytecode).
pub const MAX_STRINGS: usize = 256;
pub const MAX_WIDGETS: usize = 24;
pub const MAX_LIST_ROWS: usize = 32;
pub const STORE_QUOTA_BYTES: i32 = 8 * 1024;

/// One row in a v2 `List` widget (does not consume a `MAX_WIDGETS` slot by itself).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostListRow {
    pub primary: String,
    pub secondary: String,
    pub meta: String,
    pub accent: bool,
    pub action_id: i32,
}

/// Native Slint host widgets emitted by a `.mapp` program on each render pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostWidget {
    SectionHeader {
        text: String,
    },
    KpiRow {
        label1: String,
        val1: String,
        label2: String,
        val2: String,
    },
    InfoCard {
        title: String,
        body: String,
    },
    ActionButton {
        action_id: i32,
        label: String,
        subtitle: String,
        accent: bool,
    },
    ToggleRow {
        action_id: i32,
        label: String,
        subtitle: String,
        checked: bool,
    },
    StatusBadge {
        label: String,
        value: String,
        good: bool,
    },
    Skyplot {
        fix_label: String,
        summary: String,
        lat: String,
        lon: String,
        has_fix: bool,
    },
    LineGraph {
        title: String,
        svg_path: String,
        max_label: String,
        min_label: String,
    },
    /// Swept-spectrum waterfall raster. The raster image itself is rendered
    /// by the host (it owns the sweep state); the app supplies the title and
    /// frequency axis labels.
    Waterfall {
        title: String,
        left_label: String,
        center_label: String,
        right_label: String,
    },
    /// A compact row of small buttons (segmented-control style):
    /// `(action_id, label, accent)` per button.
    ButtonRow {
        buttons: Vec<(i32, String, bool)>,
    },
    /// Thin status strip: message on the left, a small action button on the right.
    Banner {
        action_id: i32,
        message: String,
        button: String,
        accent: bool,
    },
    /// Scrollable data list (v2). Rows are carried here so they do not burn widget slots.
    List {
        title: String,
        rows: Vec<HostListRow>,
    },
    /// Single-line text input (v2.1). At most one per tick; ↵ submits draft + `app-action`.
    TextField {
        action_id: i32,
        label: String,
        placeholder: String,
        value: String,
    },
    /// Progress bar (v2.1). `pct` is clamped to `0..=100` in the VM.
    Progress {
        label: String,
        pct: i32,
        caption: String,
    },
    /// Choice chips (v2.1). `selected` is the accented option `action_id` (or `-1`).
    ChoiceRow {
        options: Vec<(i32, String)>,
        selected: i32,
    },
}

/// Read-only + permission-gated host environment provided by firmware or simulator.
pub trait HostContext {
    fn node_name(&self) -> &str;
    fn public_key_short(&self) -> &str;
    fn battery_pct(&self) -> i32;
    fn battery_mv(&self) -> i32;
    fn uptime_secs(&self) -> i32;
    fn lora_freq_mhz(&self) -> &str;
    fn lora_rssi(&self) -> i32;
    fn lora_snr_x10(&self) -> i32;
    fn contacts_count(&self) -> i32;
    fn messages_count(&self) -> i32;
    fn gps_has_fix(&self) -> bool;
    fn gps_sats(&self) -> i32;
    fn gps_lat_e6(&self) -> i32;
    fn gps_lon_e6(&self) -> i32;
    fn gps_fix_type(&self) -> &str { "Searching..." }
    fn gps_hdop_str(&self) -> &str { "--" }
    fn gps_lat_str(&self) -> &str { "--" }
    fn gps_lon_str(&self) -> &str { "--" }
    fn gps_alt_str(&self) -> &str { "--" }
    fn gps_speed_str(&self) -> &str { "--" }
    fn gps_heading_str(&self) -> &str { "--" }
    fn gps_sky_summary(&self) -> &str { "0 used • 0 view" }
    fn lora_preset(&self) -> &str { "" }
    fn lora_noise_floor_dbm(&self) -> i32 { -116 }
    fn lora_busy_pct(&self) -> i32 { 0 }
    fn lora_peak_dbm(&self) -> i32 { -116 }
    fn lora_spectrum_path(&self) -> &str { "" }
    // BLE contact exchange (host owns the radio engine; the app is its UI).
    fn xfer_status(&self) -> &str { "" }
    fn xfer_peer_count(&self) -> i32 { 0 }
    fn xfer_peer_name(&self, _idx: i32) -> &str { "" }
    fn xfer_peer_detail(&self, _idx: i32) -> &str { "" }
    fn xfer_countdown(&self) -> i32 { 0 }
    fn xfer_bt_on(&self) -> bool { true }
    fn xfer_has_incoming(&self) -> bool { false }
    fn xfer_incoming_name(&self) -> &str { "" }
    fn xfer_incoming_detail(&self) -> &str { "" }
    // Signal & Traffic (session RF counters + probe controls).
    fn sig_bars(&self) -> i32 { 0 }
    fn sig_snr_str(&self) -> &str { "--" }
    fn sig_heard(&self) -> i32 { 0 }
    fn sig_sent_flood(&self) -> i32 { 0 }
    fn sig_sent_direct(&self) -> i32 { 0 }
    fn sig_recv_flood(&self) -> i32 { 0 }
    fn sig_recv_direct(&self) -> i32 { 0 }
    fn sig_auto_discover(&self) -> bool { false }
    fn sig_poll_mins(&self) -> i32 { 5 }
    // Swept spectrum (host owns the radio sweep engine; the app is its UI).
    fn spec_scanning(&self) -> bool { false }
    fn spec_width(&self) -> i32 { 0 }
    fn spec_view(&self) -> i32 { 0 }
    fn spec_status(&self) -> &str { "" }
    fn spec_peak_str(&self) -> &str { "" }
    fn spec_axis_l(&self) -> &str { "" }
    fn spec_axis_c(&self) -> &str { "" }
    fn spec_axis_r(&self) -> &str { "" }
    // Airtime / duty-cycle (host owns AirtimeTracker; the app is its screen).
    fn air_high_load(&self) -> bool { false }
    fn air_has_errors(&self) -> bool { false }
    fn air_avg_str(&self) -> &str { "0.0%" }
    fn air_peak_str(&self) -> &str { "0.0%" }
    fn air_tx_str(&self) -> &str { "0.0 s" }
    fn air_rx_str(&self) -> &str { "0 s" }
    fn air_budget_str(&self) -> &str { "100.0%" }
    fn air_budget_tx_str(&self) -> &str { "0 pkt" }
    fn air_budget_rx_str(&self) -> &str { "0 pkt" }
    fn air_budget_err_str(&self) -> &str { "0" }
    fn air_status_str(&self) -> &str { "Healthy" }
    fn air_split_str(&self) -> &str { "RX 0% · TX 0%" }
    fn air_graph_path(&self) -> &str { "M 0 44 L 264 44" }
    // API v2 — errors / store / log / discover / GPS numerics / geo.
    fn last_error(&self) -> i32 { 0 }
    fn last_error_str(&self) -> &str { "" }
    fn store_used(&self) -> i32 { 0 }
    fn store_quota(&self) -> i32 { STORE_QUOTA_BYTES }
    fn store_get(&self, _key: &str) -> &str { "" }
    fn log_lines(&self) -> i32 { 0 }
    fn log_path(&self) -> &str { "" }
    fn disc_count(&self) -> i32 { 0 }
    fn disc_scanning(&self) -> bool { false }
    fn disc_secs_left(&self) -> i32 { 0 }
    fn disc_i32_at(&self, _packed: i32) -> i32 { 0 }
    fn disc_str_at(&self, _packed: i32) -> &str { "" }
    /// Contacts list: packed `(field<<16)|index` (API v2.2).
    fn contact_i32_at(&self, _packed: i32) -> i32 { 0 }
    fn contact_str_at(&self, _packed: i32) -> &str { "" }
    /// Messages list for the selected thread: packed `(field<<16)|index` (API v2.2+).
    fn msg_i32_at(&self, _packed: i32) -> i32 { 0 }
    fn msg_str_at(&self, _packed: i32) -> &str { "" }
    /// Joined channels (excludes #Public): count + packed `(field<<16)|index` (API v2.4).
    fn chan_count(&self) -> i32 { 0 }
    fn chan_i32_at(&self, _packed: i32) -> i32 { 0 }
    fn chan_str_at(&self, _packed: i32) -> &str { "" }
    /// Select message thread (`0` = #Public). Sticky for subsequent MSG queries.
    fn on_msg_set_thread(&mut self, _conv_id: i32) {}
    /// Recent RX packet ring: count + packed `(field<<16)|index` (API v2.2).
    fn pkt_count(&self) -> i32 { 0 }
    fn pkt_i32_at(&self, _packed: i32) -> i32 { 0 }
    fn pkt_str_at(&self, _packed: i32) -> &str { "" }
    fn gps_alt_m(&self) -> i32 { 0 }
    fn gps_speed_x10(&self) -> i32 { 0 }
    fn gps_heading_deg(&self) -> i32 { -1 }
    /// Optional side-effect actions (permission-checked by the VM before calling).
    fn on_play_chime(&mut self) {}
    fn on_send_advert(&mut self) {}
    fn on_xfer_scan(&mut self) {}
    fn on_xfer_send_to(&mut self, _idx: i32) {}
    fn on_xfer_decide(&mut self, _accept: bool) {}
    fn on_xfer_enable_bt(&mut self) {}
    fn on_xfer_set_mode(&mut self, _send: bool) {}
    fn on_sig_probe(&mut self) {}
    fn on_sig_set_auto(&mut self, _on: bool) {}
    fn on_sig_set_poll(&mut self, _mins: i32) {}
    fn on_spec_scan_toggle(&mut self) {}
    fn on_spec_set_width(&mut self, _width: i32) {}
    fn on_spec_set_view(&mut self, _view: i32) {}
    fn on_store_put(&mut self, _key: &str, _val: &str) {}
    fn on_store_del(&mut self, _key: &str) {}
    fn unix_secs(&self) -> i32 { 0 }
    fn sd_mounted(&self) -> bool { false }
    fn battery_saver(&self) -> bool { false }
    fn on_log_open(&mut self, _path: &str) {}
    fn on_log_append(&mut self, _line: &str) {}
    fn on_log_close(&mut self) {}
    fn on_log_append_disc(&mut self, _idx: i32) {}
    fn on_disc_scan_now(&mut self) {}
    fn on_disc_set_filter(&mut self, _repeaters_only: bool) {}
    fn on_send_advert_mode(&mut self, _zero_hop: bool) {}
    fn on_map_trail_clear(&mut self) {}
    fn on_map_trail_push(&mut self, _lat_e6: i32, _lon_e6: i32, _accent: i32) {}
    fn on_open_maps(&mut self) {}
    fn on_network_upload(&mut self) {}
    fn on_network_upload_confirm(&mut self) {}
    fn on_network_upload_cancel(&mut self) {}
    fn ward_probe_due(&self) -> bool { false }
    fn on_ward_mark_probe(&mut self) {}
    /// Sample count while Wardrive upload confirm is armed (`0` = idle).
    fn ward_upload_pending(&self) -> i32 { 0 }
    /// Last TextField submit draft (cleared by host after `TEXTFIELD_VALUE` read).
    fn textfield_value(&mut self) -> String { String::new() }
    // API v2.3 — chunked BLE file transfer (`perm::BLE_XFER`).
    fn fxfer_state(&self) -> i32 { 0 }
    fn fxfer_pct(&self) -> i32 { 0 }
    fn fxfer_bytes(&self) -> i32 { 0 }
    fn fxfer_peer_count(&self) -> i32 { 0 }
    fn fxfer_bt_on(&self) -> bool { false }
    fn fxfer_consent_pending(&self) -> bool { false }
    fn fxfer_status(&self) -> &str { "" }
    fn fxfer_peer_name(&self, _idx: i32) -> &str { "" }
    fn fxfer_file_name(&self) -> &str { "" }
    fn fxfer_last_error(&self) -> &str { "" }
    fn on_fxfer_enable_bt(&mut self) {}
    fn on_fxfer_scan(&mut self) {}
    fn on_fxfer_recv_start(&mut self) {}
    fn on_fxfer_recv_stop(&mut self) {}
    fn on_fxfer_cancel(&mut self) {}
    fn on_fxfer_send_to(&mut self, _idx: i32) {}
    fn on_fxfer_set_path(&mut self, _path: &str) {}
    // API v7 — RF Doctor (host owns the sampling engine; the app is its screen).
    /// Packed `(field<<16)|index` lookup into the host's `rf_diag::RfdSnapshot`.
    fn rfd_i32_at(&self, _packed: i32) -> i32 { 0 }
    fn rfd_graph_path(&self) -> &str { "" }
    fn on_rfd_selftest(&mut self) {}
    fn on_rfd_abort(&mut self) {}
    /// The host must only act on fix codes offered by a current finding.
    fn on_rfd_apply(&mut self, _fix: i32) {}
}

/// Host syscall IDs for `SysI32`, `SysStr`, and `SysAct`.
pub mod sys {
    // Integer queries (`SysI32`)
    pub const BATTERY_PCT: u8 = 1;
    pub const BATTERY_MV: u8 = 2;
    pub const UPTIME_SECS: u8 = 3;
    pub const LORA_RSSI: u8 = 4;
    pub const LORA_SNR_X10: u8 = 5;
    pub const CONTACTS_COUNT: u8 = 6;
    pub const MESSAGES_COUNT: u8 = 7;
    pub const GPS_HAS_FIX: u8 = 8;
    pub const GPS_SATS: u8 = 9;
    pub const GPS_LAT_E6: u8 = 10;
    pub const GPS_LON_E6: u8 = 11;
    pub const LORA_NOISE_FLOOR_DBM: u8 = 12;
    pub const LORA_BUSY_PCT: u8 = 13;
    pub const LORA_PEAK_DBM: u8 = 14;
    pub const XFER_PEER_COUNT: u8 = 15;
    pub const XFER_COUNTDOWN: u8 = 16;
    pub const XFER_BT_ON: u8 = 17;
    pub const XFER_HAS_INCOMING: u8 = 18;
    // Signal & Traffic (host keeps the counters/probe engine; app is the screen).
    pub const SIG_BARS: u8 = 19;
    pub const SIG_HEARD: u8 = 20;
    pub const SIG_SENT_FLOOD: u8 = 21;
    pub const SIG_SENT_DIRECT: u8 = 22;
    pub const SIG_RECV_FLOOD: u8 = 23;
    pub const SIG_RECV_DIRECT: u8 = 24;
    pub const SIG_AUTO_DISCOVER: u8 = 25;
    pub const SIG_POLL_MINS: u8 = 26;
    // Swept spectrum state (host sweep engine; see `spectrum` module).
    pub const SPEC_SCANNING: u8 = 27;
    pub const SPEC_WIDTH: u8 = 28;
    pub const SPEC_VIEW: u8 = 29;
    // Airtime / duty-cycle (host AirtimeTracker; read-only screen).
    pub const AIR_HIGH_LOAD: u8 = 30;
    pub const AIR_HAS_ERRORS: u8 = 31;
    // API v2 integer queries.
    pub const API_VERSION: u8 = 40;
    pub const LAST_ERROR: u8 = 41;
    pub const STORE_USED: u8 = 42;
    pub const STORE_QUOTA: u8 = 43;
    pub const LOG_LINES: u8 = 44;
    pub const DISC_COUNT: u8 = 45;
    pub const DISC_SCANNING: u8 = 46;
    pub const DISC_SECS_LEFT: u8 = 47;
    /// Pops packed `(field<<16)|index`, pushes i32 field value.
    pub const DISC_I32_AT: u8 = 48;
    pub const GPS_ALT_M: u8 = 49;
    pub const GPS_SPEED_X10: u8 = 50;
    pub const GPS_HEADING_DEG: u8 = 51;
    /// Reads R0..R3 as lat1,lon1,lat2,lon2 (e6); pushes metres.
    pub const GEO_DISTANCE_M: u8 = 52;
    /// Reads R0..R3; pushes bearing degrees 0..359.
    pub const GEO_BEARING_DEG: u8 = 53;
    /// Wall-clock / GNSS Unix epoch seconds (`0` if unknown).
    pub const UNIX_SECS: u8 = 54;
    /// `1` when microSD is mounted.
    pub const SD_MOUNTED: u8 = 55;
    /// `1` when Settings Battery Saver is on.
    pub const BATTERY_SAVER: u8 = 56;
    /// `1` when Wardrive should fire `DISC_SCAN_NOW` (20s or ≥15 m since last mark).
    pub const WARD_PROBE_DUE: u8 = 57;
    /// Wardrive consent upload: sample count while confirm is armed (`0` = idle).
    pub const WARD_UPLOAD_PENDING: u8 = 58;
    /// Contacts list: pops packed `(field<<16)|index`.
    pub const CONTACT_I32_AT: u8 = 59;
    /// #Public messages: pops packed `(field<<16)|index`.
    pub const MSG_I32_AT: u8 = 60;
    /// Recent RX packet ring length (newest-first).
    pub const PKT_COUNT: u8 = 61;
    /// Packet ring: pops packed `(field<<16)|index`.
    pub const PKT_I32_AT: u8 = 62;
    // API v2.3 file xfer (`perm::BLE_XFER`).
    pub const FXFER_STATE: u8 = 63;
    pub const FXFER_PCT: u8 = 64;
    pub const FXFER_BYTES: u8 = 65;
    pub const FXFER_PEER_COUNT: u8 = 66;
    pub const FXFER_BT_ON: u8 = 67;
    pub const FXFER_CONSENT_PENDING: u8 = 68;
    // API v2.4 — joined channels (excludes #Public).
    pub const CHAN_COUNT: u8 = 69;
    /// Joined channel: pops packed `(field<<16)|index`. Field `0` = id.
    pub const CHAN_I32_AT: u8 = 70;
    /// API v7 RF Doctor: pops packed `(field<<16)|index` (see `rf_diag::key` / `rf_diag::field`).
    pub const RFD_I32_AT: u8 = 71;

    // String queries (`SysStr`)
    pub const NODE_NAME: u8 = 1;
    pub const PUBKEY_SHORT: u8 = 2;
    pub const LORA_FREQ: u8 = 3;
    pub const LORA_PRESET: u8 = 4;
    pub const GPS_FIX_TYPE: u8 = 5;
    pub const GPS_HDOP_STR: u8 = 6;
    pub const GPS_LAT_STR: u8 = 7;
    pub const GPS_LON_STR: u8 = 8;
    pub const GPS_ALT_STR: u8 = 9;
    pub const GPS_SPEED_STR: u8 = 10;
    pub const GPS_HEADING_STR: u8 = 11;
    pub const GPS_SKY_SUMMARY: u8 = 12;
    pub const LORA_SPECTRUM_PATH: u8 = 13;
    pub const XFER_STATUS: u8 = 14;
    pub const XFER_INCOMING_NAME: u8 = 15;
    pub const XFER_INCOMING_DETAIL: u8 = 16;
    // Indexed string queries, used with `SYS_STR_AT` (index popped from the stack).
    pub const XFER_PEER_NAME: u8 = 17;
    pub const XFER_PEER_DETAIL: u8 = 18;
    pub const SIG_SNR_STR: u8 = 19;
    pub const SPEC_STATUS: u8 = 20;
    pub const SPEC_PEAK_STR: u8 = 21;
    pub const SPEC_AXIS_L: u8 = 22;
    pub const SPEC_AXIS_C: u8 = 23;
    pub const SPEC_AXIS_R: u8 = 24;
    // Airtime / duty-cycle strings.
    pub const AIR_AVG_STR: u8 = 25;
    pub const AIR_PEAK_STR: u8 = 26;
    pub const AIR_TX_STR: u8 = 27;
    pub const AIR_RX_STR: u8 = 28;
    pub const AIR_BUDGET_STR: u8 = 29;
    pub const AIR_BUDGET_TX_STR: u8 = 30;
    pub const AIR_BUDGET_RX_STR: u8 = 31;
    pub const AIR_BUDGET_ERR_STR: u8 = 32;
    pub const AIR_STATUS_STR: u8 = 33;
    pub const AIR_SPLIT_STR: u8 = 34;
    pub const AIR_GRAPH_PATH: u8 = 35;
    // API v2 string queries.
    pub const LAST_ERROR_STR: u8 = 40;
    pub const LOG_PATH: u8 = 41;
    // Indexed: STORE_GET / DISC_STR_AT use SYS_STR_AT.
    pub const STORE_GET: u8 = 40;
    pub const DISC_STR_AT: u8 = 42;
    /// Draft from the last TextField submit (cleared after read).
    pub const TEXTFIELD_VALUE: u8 = 43;
    /// Contacts list string field (SYS_STR_AT).
    pub const CONTACT_STR_AT: u8 = 44;
    /// #Public message string field (SYS_STR_AT).
    pub const MSG_STR_AT: u8 = 45;
    /// Packet ring string field (SYS_STR_AT).
    pub const PKT_STR_AT: u8 = 46;
    /// File-xfer status line (SYS_STR).
    pub const FXFER_STATUS: u8 = 47;
    /// File-xfer peer name (SYS_STR_AT; arg = peer index).
    pub const FXFER_PEER_NAME: u8 = 48;
    /// Active / offered file basename (SYS_STR).
    pub const FXFER_FILE_NAME: u8 = 49;
    /// Sticky file-xfer error detail (SYS_STR).
    pub const FXFER_LAST_ERROR: u8 = 50;
    /// Joined channel string field (SYS_STR_AT). Field `0` = name.
    pub const CHAN_STR_AT: u8 = 51;
    /// RF Doctor 60 s noise-floor polyline (264×44, SYS_STR).
    pub const RFD_GRAPH_PATH: u8 = 52;

    // Side-effect actions (`SysAct`)
    pub const PLAY_CHIME: u8 = 1;
    pub const SEND_ADVERT: u8 = 2;
    pub const XFER_SCAN: u8 = 3;
    pub const XFER_ENABLE_BT: u8 = 4;
    // Parameterised actions, used with `SYS_ACT_AT` (argument popped from the stack).
    pub const XFER_SEND_TO: u8 = 5;
    pub const XFER_DECIDE: u8 = 6;
    pub const XFER_SET_MODE: u8 = 7;
    pub const SIG_PROBE: u8 = 8;
    // Parameterised (continued): auto-discover on/off, poll interval minutes.
    pub const SIG_SET_AUTO: u8 = 9;
    pub const SIG_SET_POLL: u8 = 10;
    pub const SPEC_SCAN: u8 = 11;
    // Parameterised (continued): spectrum span width / view anchor indices.
    pub const SPEC_SET_WIDTH: u8 = 12;
    pub const SPEC_SET_VIEW: u8 = 13;
    // API v2 actions.
    pub const STORE_PUT: u8 = 20;
    pub const STORE_DEL: u8 = 21;
    pub const LOG_OPEN: u8 = 22;
    pub const LOG_APPEND: u8 = 23;
    pub const LOG_CLOSE: u8 = 24;
    pub const DISC_SCAN_NOW: u8 = 25;
    pub const DISC_SET_FILTER: u8 = 26;
    pub const SEND_ADVERT_MODE: u8 = 27;
    /// Append one Wardrive CSV row for Discover index (host builds line + dedupes).
    pub const LOG_APPEND_DISC: u8 = 28;
    pub const MAP_TRAIL_CLEAR: u8 = 29;
    /// Reads R0=lat_e6, R1=lon_e6, R2=accent; pushes a Maps trail point.
    pub const MAP_TRAIL_PUSH: u8 = 30;
    pub const OPEN_MAPS: u8 = 31;
    /// Consent HTTPS upload request (NETWORK): arms confirm; never auto-POSTs.
    pub const NETWORK_UPLOAD: u8 = 32;
    /// Record current GPS + uptime as the last Wardrive probe point.
    pub const WARD_MARK_PROBE: u8 = 33;
    /// Confirm pending Wardrive HTTPS upload (host builds JSON + enqueues POST).
    pub const NETWORK_UPLOAD_CONFIRM: u8 = 34;
    /// Cancel pending Wardrive HTTPS upload confirm.
    pub const NETWORK_UPLOAD_CANCEL: u8 = 35;
    // API v2.3 file xfer actions (`perm::BLE_XFER`).
    pub const FXFER_ENABLE_BT: u8 = 36;
    pub const FXFER_SCAN: u8 = 37;
    pub const FXFER_RECV_START: u8 = 38;
    pub const FXFER_RECV_STOP: u8 = 39;
    pub const FXFER_CANCEL: u8 = 40;
    /// Peer index; path from prior `FXFER_SET_PATH`.
    pub const FXFER_SEND_TO: u8 = 41;
    /// Str handle = relative path under app `xfer/`.
    pub const FXFER_SET_PATH: u8 = 42;
    /// Select message thread: arg = `conv_id` (`0` = #Public).
    pub const MSG_SET_THREAD: u8 = 43;
    // API v7 RF Doctor actions.
    /// Start the self-noise A/B test (`perm::RADIO_CFG`).
    pub const RFD_SELFTEST: u8 = 44;
    /// Stop the self-noise test and restore anything it switched off.
    pub const RFD_ABORT: u8 = 45;
    /// Apply a fix code offered by a current finding (`SYS_ACT_AT`, `perm::RADIO_CFG`).
    pub const RFD_APPLY: u8 = 46;
}

/// Bytecode opcodes for `RuntimeKind::MetisBytecodeV1`.
pub mod op {
    pub const HALT: u8 = 0x00;
    pub const PUSH_I32: u8 = 0x01; // i32 LE
    pub const LOAD_REG: u8 = 0x02; // u8 reg
    pub const STORE_REG: u8 = 0x03; // u8 reg
    pub const POP: u8 = 0x04;
    pub const DUP: u8 = 0x05;

    pub const ADD: u8 = 0x10;
    pub const SUB: u8 = 0x11;
    pub const MUL: u8 = 0x12;
    pub const DIV: u8 = 0x13;
    pub const MOD: u8 = 0x14;
    pub const EQ: u8 = 0x15;
    pub const LT: u8 = 0x16;
    pub const GT: u8 = 0x17;
    pub const NOT: u8 = 0x18;

    pub const JUMP: u8 = 0x20; // u16 LE byte offset in code
    pub const JUMP_IF_ZERO: u8 = 0x21; // u16 LE byte offset in code
    pub const LOAD_EVENT: u8 = 0x22; // pushes active event action_id (0 on render)

    pub const SYS_I32: u8 = 0x30; // u8 sys id -> pushes i32
    pub const SYS_STR: u8 = 0x31; // u8 sys id -> pushes string handle (i32)
    pub const SYS_ACT: u8 = 0x32; // u8 sys id -> executes action if permitted
    pub const FMT_INT: u8 = 0x33; // u16 prefix_str, u16 suffix_str; pops i32 -> pushes str handle
    pub const SYS_STR_AT: u8 = 0x34; // u8 sys id; pops i32 index -> pushes str handle
    pub const SYS_ACT_AT: u8 = 0x35; // u8 sys id; pops i32 argument -> executes action
    pub const STR_CAT: u8 = 0x36; // pops rhs, lhs string handles → pushes concat handle

    pub const EMIT_SECTION: u8 = 0x40; // u16 str
    pub const EMIT_KPI: u8 = 0x41; // pops v2, l2, v1, l1 (str handles)
    pub const EMIT_CARD: u8 = 0x42; // pops body, title (str handles)
    pub const EMIT_BUTTON: u8 = 0x43; // i32 action_id, u16 label, u16 sub, u8 accent
    pub const EMIT_TOGGLE: u8 = 0x44; // i32 action_id, u16 label, u16 sub; pops checked i32
    pub const EMIT_BADGE: u8 = 0x45; // pops good i32, val str, label str
    pub const EMIT_SKYPLOT: u8 = 0x46; // pops has_fix i32, lon str, lat str, summary str, fix_label str
    pub const EMIT_LINE_GRAPH: u8 = 0x47; // pops min_label str, max_label str, svg_path str, title str
    pub const EMIT_BUTTON_DYN: u8 = 0x48; // u8 accent; pops action_id i32, subtitle str, label str
    pub const EMIT_WATERFALL: u8 = 0x49; // pops right str, center str, left str, title str
    pub const EMIT_BUTTON_ROW: u8 = 0x4A; // u8 count; per button i32 action_id, u16 label; accents popped (reverse order)
    pub const EMIT_BANNER: u8 = 0x4B; // i32 action_id, u16 message, u16 button, u8 accent
    pub const EMIT_LIST: u8 = 0x4C; // u16 title; consumes pending list rows
    pub const EMIT_LIST_ROW: u8 = 0x4D; // i32 action_id, u8 accent; pops meta, secondary, primary str
    pub const EMIT_TEXTFIELD: u8 = 0x4E; // i32 action_id, u16 label, u16 placeholder, u16 value
    pub const EMIT_PROGRESS: u8 = 0x4F; // u16 label, u16 caption; pops pct i32 (clamped 0..=100)
    pub const EMIT_CHOICE_ROW: u8 = 0x50; // i32 selected, u8 count; per option i32 action_id, u16 label
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmError {
    BadProgram,
    UnknownOpcode(u8),
    StackOverflow,
    StackUnderflow,
    BadRegister(u8),
    BadString(i32),
    BadJump(u16),
    StepLimitExceeded,
    WidgetLimitExceeded,
    StringLimitExceeded,
    PermissionDenied,
}

/// Persistent app instance state (16 `i32` registers preserved across button taps).
#[derive(Clone, Debug)]
pub struct VmState {
    pub regs: [i32; NUM_REGS],
    pub permissions: u32,
}

impl VmState {
    pub fn new(permissions: u32) -> Self {
        Self {
            regs: [0; NUM_REGS],
            permissions,
        }
    }
}

/// Executes a `MetisBytecodeV1` payload for one event/render cycle and returns the widgets to draw.
pub fn run_tick(
    payload: &[u8],
    state: &mut VmState,
    event_action_id: i32,
    host: &mut impl HostContext,
) -> Result<Vec<HostWidget>, VmError> {
    if payload.len() < 2 {
        return Err(VmError::BadProgram);
    }
    let str_count = usize::from(u16::from_le_bytes([payload[0], payload[1]]));
    if str_count > MAX_STRINGS {
        return Err(VmError::StringLimitExceeded);
    }
    let mut pos = 2usize;
    let mut strings: Vec<String> = Vec::with_capacity(str_count + 8);
    for _ in 0..str_count {
        if pos + 2 > payload.len() {
            return Err(VmError::BadProgram);
        }
        let len = usize::from(u16::from_le_bytes([payload[pos], payload[pos + 1]]));
        pos += 2;
        if pos + len > payload.len() {
            return Err(VmError::BadProgram);
        }
        let s = core::str::from_utf8(&payload[pos..pos + len]).map_err(|_| VmError::BadProgram)?;
        strings.push(String::from(s));
        pos += len;
    }

    let code = &payload[pos..];
    let mut pc = 0usize;
    let mut steps = 0usize;
    let mut stack: Vec<i32> = Vec::with_capacity(16);
    let mut widgets: Vec<HostWidget> = Vec::with_capacity(8);
    let mut pending_list_rows: Vec<HostListRow> = Vec::new();
    let mut textfield_emits: usize = 0;

    while pc < code.len() {
        steps += 1;
        if steps > MAX_STEPS {
            return Err(VmError::StepLimitExceeded);
        }
        let opcode = code[pc];
        pc += 1;

        match opcode {
            op::HALT => break,
            op::PUSH_I32 => {
                let v = read_i32(code, &mut pc)?;
                push(&mut stack, v)?;
            }
            op::LOAD_REG => {
                let r = read_u8(code, &mut pc)?;
                let v = *state.regs.get(usize::from(r)).ok_or(VmError::BadRegister(r))?;
                push(&mut stack, v)?;
            }
            op::STORE_REG => {
                let r = read_u8(code, &mut pc)?;
                let v = pop(&mut stack)?;
                let slot = state.regs.get_mut(usize::from(r)).ok_or(VmError::BadRegister(r))?;
                *slot = v;
            }
            op::POP => {
                let _ = pop(&mut stack)?;
            }
            op::DUP => {
                let v = *stack.last().ok_or(VmError::StackUnderflow)?;
                push(&mut stack, v)?;
            }
            op::ADD => binop(&mut stack, |a, b| a.wrapping_add(b))?,
            op::SUB => binop(&mut stack, |a, b| a.wrapping_sub(b))?,
            op::MUL => binop(&mut stack, |a, b| a.wrapping_mul(b))?,
            op::DIV => binop(&mut stack, |a, b| if b == 0 { 0 } else { a.wrapping_div(b) })?,
            op::MOD => binop(&mut stack, |a, b| if b == 0 { 0 } else { a.wrapping_rem(b) })?,
            op::EQ => binop(&mut stack, |a, b| i32::from(a == b))?,
            op::LT => binop(&mut stack, |a, b| i32::from(a < b))?,
            op::GT => binop(&mut stack, |a, b| i32::from(a > b))?,
            op::NOT => {
                let a = pop(&mut stack)?;
                push(&mut stack, i32::from(a == 0))?;
            }
            op::JUMP => {
                let target = read_u16(code, &mut pc)?;
                if usize::from(target) > code.len() {
                    return Err(VmError::BadJump(target));
                }
                pc = usize::from(target);
            }
            op::JUMP_IF_ZERO => {
                let target = read_u16(code, &mut pc)?;
                let cond = pop(&mut stack)?;
                if cond == 0 {
                    if usize::from(target) > code.len() {
                        return Err(VmError::BadJump(target));
                    }
                    pc = usize::from(target);
                }
            }
            op::LOAD_EVENT => push(&mut stack, event_action_id)?,
            op::SYS_I32 => {
                let id = read_u8(code, &mut pc)?;
                let v = match id {
                    sys::BATTERY_PCT => host.battery_pct(),
                    sys::BATTERY_MV => host.battery_mv(),
                    sys::UPTIME_SECS => host.uptime_secs(),
                    sys::LORA_RSSI => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.lora_rssi()
                    }
                    sys::LORA_SNR_X10 => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.lora_snr_x10()
                    }
                    sys::CONTACTS_COUNT => {
                        require_perm(state.permissions, perm::CONTACTS)?;
                        host.contacts_count()
                    }
                    sys::MESSAGES_COUNT => {
                        require_perm(state.permissions, perm::CONTACTS)?;
                        host.messages_count()
                    }
                    sys::GPS_HAS_FIX => {
                        require_perm(state.permissions, perm::GPS)?;
                        i32::from(host.gps_has_fix())
                    }
                    sys::GPS_SATS => {
                        require_perm(state.permissions, perm::GPS)?;
                        host.gps_sats()
                    }
                    sys::GPS_LAT_E6 => {
                        require_perm(state.permissions, perm::GPS)?;
                        host.gps_lat_e6()
                    }
                    sys::GPS_LON_E6 => {
                        require_perm(state.permissions, perm::GPS)?;
                        host.gps_lon_e6()
                    }
                    sys::LORA_NOISE_FLOOR_DBM => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.lora_noise_floor_dbm()
                    }
                    sys::LORA_BUSY_PCT => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.lora_busy_pct()
                    }
                    sys::LORA_PEAK_DBM => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.lora_peak_dbm()
                    }
                    sys::XFER_PEER_COUNT => {
                        require_perm(state.permissions, perm::BLE)?;
                        host.xfer_peer_count()
                    }
                    sys::XFER_COUNTDOWN => {
                        require_perm(state.permissions, perm::BLE)?;
                        host.xfer_countdown()
                    }
                    sys::XFER_BT_ON => {
                        require_perm(state.permissions, perm::BLE)?;
                        i32::from(host.xfer_bt_on())
                    }
                    sys::XFER_HAS_INCOMING => {
                        require_perm(state.permissions, perm::BLE)?;
                        i32::from(host.xfer_has_incoming())
                    }
                    sys::SIG_BARS => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.sig_bars()
                    }
                    sys::SIG_HEARD => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.sig_heard()
                    }
                    sys::SIG_SENT_FLOOD => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.sig_sent_flood()
                    }
                    sys::SIG_SENT_DIRECT => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.sig_sent_direct()
                    }
                    sys::SIG_RECV_FLOOD => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.sig_recv_flood()
                    }
                    sys::SIG_RECV_DIRECT => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.sig_recv_direct()
                    }
                    sys::SIG_AUTO_DISCOVER => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        i32::from(host.sig_auto_discover())
                    }
                    sys::SIG_POLL_MINS => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.sig_poll_mins()
                    }
                    sys::SPEC_SCANNING => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        i32::from(host.spec_scanning())
                    }
                    sys::SPEC_WIDTH => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.spec_width()
                    }
                    sys::SPEC_VIEW => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.spec_view()
                    }
                    sys::AIR_HIGH_LOAD => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        i32::from(host.air_high_load())
                    }
                    sys::AIR_HAS_ERRORS => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        i32::from(host.air_has_errors())
                    }
                    sys::API_VERSION => i32::from(crate::mapp::CURRENT_OS_API),
                    sys::LAST_ERROR => host.last_error(),
                    sys::STORE_USED => {
                        require_perm(state.permissions, perm::STORAGE)?;
                        host.store_used()
                    }
                    sys::STORE_QUOTA => {
                        require_perm(state.permissions, perm::STORAGE)?;
                        host.store_quota()
                    }
                    sys::LOG_LINES => {
                        require_perm(state.permissions, perm::STORAGE)?;
                        host.log_lines()
                    }
                    sys::DISC_COUNT => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.disc_count()
                    }
                    sys::DISC_SCANNING => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        i32::from(host.disc_scanning())
                    }
                    sys::DISC_SECS_LEFT => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.disc_secs_left()
                    }
                    sys::DISC_I32_AT => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        let packed = pop(&mut stack)?;
                        host.disc_i32_at(packed)
                    }
                    sys::CONTACT_I32_AT => {
                        require_perm(state.permissions, perm::CONTACTS)?;
                        let packed = pop(&mut stack)?;
                        host.contact_i32_at(packed)
                    }
                    sys::MSG_I32_AT => {
                        require_perm(state.permissions, perm::CONTACTS)?;
                        let packed = pop(&mut stack)?;
                        host.msg_i32_at(packed)
                    }
                    sys::PKT_COUNT => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.pkt_count()
                    }
                    sys::PKT_I32_AT => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        let packed = pop(&mut stack)?;
                        host.pkt_i32_at(packed)
                    }
                    sys::CHAN_COUNT => {
                        require_perm(state.permissions, perm::CONTACTS)?;
                        host.chan_count()
                    }
                    sys::CHAN_I32_AT => {
                        require_perm(state.permissions, perm::CONTACTS)?;
                        let packed = pop(&mut stack)?;
                        host.chan_i32_at(packed)
                    }
                    sys::GPS_ALT_M => {
                        require_perm(state.permissions, perm::GPS)?;
                        host.gps_alt_m()
                    }
                    sys::GPS_SPEED_X10 => {
                        require_perm(state.permissions, perm::GPS)?;
                        host.gps_speed_x10()
                    }
                    sys::GPS_HEADING_DEG => {
                        require_perm(state.permissions, perm::GPS)?;
                        host.gps_heading_deg()
                    }
                    sys::GEO_DISTANCE_M => {
                        require_perm(state.permissions, perm::GPS)?;
                        geo_distance_m(
                            state.regs[0],
                            state.regs[1],
                            state.regs[2],
                            state.regs[3],
                        )
                    }
                    sys::GEO_BEARING_DEG => {
                        require_perm(state.permissions, perm::GPS)?;
                        geo_bearing_deg(
                            state.regs[0],
                            state.regs[1],
                            state.regs[2],
                            state.regs[3],
                        )
                    }
                    sys::UNIX_SECS => host.unix_secs(),
                    sys::SD_MOUNTED => i32::from(host.sd_mounted()),
                    sys::BATTERY_SAVER => i32::from(host.battery_saver()),
                    sys::WARD_PROBE_DUE => {
                        require_perm(state.permissions, perm::GPS | perm::RADIO_TX)?;
                        i32::from(host.ward_probe_due())
                    }
                    sys::WARD_UPLOAD_PENDING => {
                        require_perm(state.permissions, perm::NETWORK)?;
                        host.ward_upload_pending()
                    }
                    sys::FXFER_STATE => {
                        require_perm(state.permissions, perm::BLE_XFER)?;
                        host.fxfer_state()
                    }
                    sys::FXFER_PCT => {
                        require_perm(state.permissions, perm::BLE_XFER)?;
                        host.fxfer_pct()
                    }
                    sys::FXFER_BYTES => {
                        require_perm(state.permissions, perm::BLE_XFER)?;
                        host.fxfer_bytes()
                    }
                    sys::FXFER_PEER_COUNT => {
                        require_perm(state.permissions, perm::BLE_XFER)?;
                        host.fxfer_peer_count()
                    }
                    sys::FXFER_BT_ON => {
                        require_perm(state.permissions, perm::BLE_XFER)?;
                        i32::from(host.fxfer_bt_on())
                    }
                    sys::FXFER_CONSENT_PENDING => {
                        require_perm(state.permissions, perm::BLE_XFER)?;
                        i32::from(host.fxfer_consent_pending())
                    }
                    sys::RFD_I32_AT => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        let packed = pop(&mut stack)?;
                        host.rfd_i32_at(packed)
                    }
                    _ => 0,
                };
                push(&mut stack, v)?;
            }
            op::SYS_STR => {
                let id = read_u8(code, &mut pc)?;
                let s = match id {
                    sys::NODE_NAME => String::from(host.node_name()),
                    sys::PUBKEY_SHORT => String::from(host.public_key_short()),
                    sys::LORA_FREQ => String::from(host.lora_freq_mhz()),
                    sys::LORA_PRESET => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.lora_preset())
                    }
                    sys::GPS_FIX_TYPE => {
                        require_perm(state.permissions, perm::GPS)?;
                        String::from(host.gps_fix_type())
                    }
                    sys::GPS_HDOP_STR => {
                        require_perm(state.permissions, perm::GPS)?;
                        String::from(host.gps_hdop_str())
                    }
                    sys::GPS_LAT_STR => {
                        require_perm(state.permissions, perm::GPS)?;
                        String::from(host.gps_lat_str())
                    }
                    sys::GPS_LON_STR => {
                        require_perm(state.permissions, perm::GPS)?;
                        String::from(host.gps_lon_str())
                    }
                    sys::GPS_ALT_STR => {
                        require_perm(state.permissions, perm::GPS)?;
                        String::from(host.gps_alt_str())
                    }
                    sys::GPS_SPEED_STR => {
                        require_perm(state.permissions, perm::GPS)?;
                        String::from(host.gps_speed_str())
                    }
                    sys::GPS_HEADING_STR => {
                        require_perm(state.permissions, perm::GPS)?;
                        String::from(host.gps_heading_str())
                    }
                    sys::GPS_SKY_SUMMARY => {
                        require_perm(state.permissions, perm::GPS)?;
                        String::from(host.gps_sky_summary())
                    }
                    sys::LORA_SPECTRUM_PATH => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.lora_spectrum_path())
                    }
                    sys::XFER_STATUS => {
                        require_perm(state.permissions, perm::BLE)?;
                        String::from(host.xfer_status())
                    }
                    sys::XFER_INCOMING_NAME => {
                        require_perm(state.permissions, perm::BLE)?;
                        String::from(host.xfer_incoming_name())
                    }
                    sys::XFER_INCOMING_DETAIL => {
                        require_perm(state.permissions, perm::BLE)?;
                        String::from(host.xfer_incoming_detail())
                    }
                    sys::SIG_SNR_STR => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.sig_snr_str())
                    }
                    sys::SPEC_STATUS => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.spec_status())
                    }
                    sys::SPEC_PEAK_STR => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.spec_peak_str())
                    }
                    sys::SPEC_AXIS_L => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.spec_axis_l())
                    }
                    sys::SPEC_AXIS_C => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.spec_axis_c())
                    }
                    sys::SPEC_AXIS_R => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.spec_axis_r())
                    }
                    sys::AIR_AVG_STR => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.air_avg_str())
                    }
                    sys::AIR_PEAK_STR => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.air_peak_str())
                    }
                    sys::AIR_TX_STR => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.air_tx_str())
                    }
                    sys::AIR_RX_STR => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.air_rx_str())
                    }
                    sys::AIR_BUDGET_STR => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.air_budget_str())
                    }
                    sys::AIR_BUDGET_TX_STR => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.air_budget_tx_str())
                    }
                    sys::AIR_BUDGET_RX_STR => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.air_budget_rx_str())
                    }
                    sys::AIR_BUDGET_ERR_STR => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.air_budget_err_str())
                    }
                    sys::AIR_STATUS_STR => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.air_status_str())
                    }
                    sys::AIR_SPLIT_STR => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.air_split_str())
                    }
                    sys::AIR_GRAPH_PATH => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.air_graph_path())
                    }
                    sys::LAST_ERROR_STR => String::from(host.last_error_str()),
                    sys::LOG_PATH => {
                        require_perm(state.permissions, perm::STORAGE)?;
                        String::from(host.log_path())
                    }
                    sys::TEXTFIELD_VALUE => host.textfield_value(),
                    sys::FXFER_STATUS => {
                        require_perm(state.permissions, perm::BLE_XFER)?;
                        String::from(host.fxfer_status())
                    }
                    sys::FXFER_FILE_NAME => {
                        require_perm(state.permissions, perm::BLE_XFER)?;
                        String::from(host.fxfer_file_name())
                    }
                    sys::FXFER_LAST_ERROR => {
                        require_perm(state.permissions, perm::BLE_XFER)?;
                        String::from(host.fxfer_last_error())
                    }
                    sys::RFD_GRAPH_PATH => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.rfd_graph_path())
                    }
                    _ => String::new(),
                };
                let idx = push_string(&mut strings, s)?;
                push(&mut stack, idx)?;
            }
            op::SYS_ACT => {
                let id = read_u8(code, &mut pc)?;
                match id {
                    sys::PLAY_CHIME => {
                        require_perm(state.permissions, perm::AUDIO)?;
                        host.on_play_chime();
                    }
                    sys::SEND_ADVERT => {
                        require_perm(state.permissions, perm::RADIO_TX)?;
                        host.on_send_advert();
                    }
                    sys::XFER_SCAN => {
                        require_perm(state.permissions, perm::BLE)?;
                        host.on_xfer_scan();
                    }
                    sys::XFER_ENABLE_BT => {
                        require_perm(state.permissions, perm::BLE)?;
                        host.on_xfer_enable_bt();
                    }
                    sys::SIG_PROBE => {
                        require_perm(state.permissions, perm::RADIO_TX)?;
                        host.on_sig_probe();
                    }
                    sys::SPEC_SCAN => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.on_spec_scan_toggle();
                    }
                    sys::LOG_CLOSE => {
                        require_perm(state.permissions, perm::STORAGE)?;
                        host.on_log_close();
                    }
                    sys::DISC_SCAN_NOW => {
                        require_perm(state.permissions, perm::RADIO_TX)?;
                        host.on_disc_scan_now();
                    }
                    sys::MAP_TRAIL_CLEAR => {
                        require_perm(state.permissions, perm::GPS)?;
                        host.on_map_trail_clear();
                    }
                    sys::MAP_TRAIL_PUSH => {
                        require_perm(state.permissions, perm::GPS)?;
                        host.on_map_trail_push(state.regs[0], state.regs[1], state.regs[2]);
                    }
                    sys::OPEN_MAPS => {
                        host.on_open_maps();
                    }
                    sys::NETWORK_UPLOAD => {
                        require_perm(state.permissions, perm::NETWORK)?;
                        host.on_network_upload();
                    }
                    sys::WARD_MARK_PROBE => {
                        require_perm(state.permissions, perm::GPS | perm::RADIO_TX)?;
                        host.on_ward_mark_probe();
                    }
                    sys::NETWORK_UPLOAD_CONFIRM => {
                        require_perm(state.permissions, perm::NETWORK)?;
                        host.on_network_upload_confirm();
                    }
                    sys::NETWORK_UPLOAD_CANCEL => {
                        require_perm(state.permissions, perm::NETWORK)?;
                        host.on_network_upload_cancel();
                    }
                    sys::FXFER_ENABLE_BT => {
                        require_perm(state.permissions, perm::BLE_XFER)?;
                        host.on_fxfer_enable_bt();
                    }
                    sys::FXFER_SCAN => {
                        require_perm(state.permissions, perm::BLE_XFER)?;
                        host.on_fxfer_scan();
                    }
                    sys::FXFER_RECV_START => {
                        require_perm(state.permissions, perm::BLE_XFER)?;
                        host.on_fxfer_recv_start();
                    }
                    sys::FXFER_RECV_STOP => {
                        require_perm(state.permissions, perm::BLE_XFER)?;
                        host.on_fxfer_recv_stop();
                    }
                    sys::FXFER_CANCEL => {
                        require_perm(state.permissions, perm::BLE_XFER)?;
                        host.on_fxfer_cancel();
                    }
                    sys::RFD_SELFTEST => {
                        require_perm(state.permissions, perm::RADIO_CFG)?;
                        host.on_rfd_selftest();
                    }
                    sys::RFD_ABORT => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.on_rfd_abort();
                    }
                    _ => {}
                }
            }
            op::SYS_STR_AT => {
                let id = read_u8(code, &mut pc)?;
                let idx = pop(&mut stack)?;
                let s = match id {
                    sys::XFER_PEER_NAME => {
                        require_perm(state.permissions, perm::BLE)?;
                        String::from(host.xfer_peer_name(idx))
                    }
                    sys::XFER_PEER_DETAIL => {
                        require_perm(state.permissions, perm::BLE)?;
                        String::from(host.xfer_peer_detail(idx))
                    }
                    sys::STORE_GET => {
                        require_perm(state.permissions, perm::STORAGE)?;
                        let key = get_string(&strings, idx)?;
                        String::from(host.store_get(&key))
                    }
                    sys::DISC_STR_AT => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.disc_str_at(idx))
                    }
                    sys::CONTACT_STR_AT => {
                        require_perm(state.permissions, perm::CONTACTS)?;
                        String::from(host.contact_str_at(idx))
                    }
                    sys::MSG_STR_AT => {
                        require_perm(state.permissions, perm::CONTACTS)?;
                        String::from(host.msg_str_at(idx))
                    }
                    sys::PKT_STR_AT => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        String::from(host.pkt_str_at(idx))
                    }
                    sys::FXFER_PEER_NAME => {
                        require_perm(state.permissions, perm::BLE_XFER)?;
                        String::from(host.fxfer_peer_name(idx))
                    }
                    sys::CHAN_STR_AT => {
                        require_perm(state.permissions, perm::CONTACTS)?;
                        String::from(host.chan_str_at(idx))
                    }
                    _ => String::new(),
                };
                let handle = push_string(&mut strings, s)?;
                push(&mut stack, handle)?;
            }
            op::SYS_ACT_AT => {
                let id = read_u8(code, &mut pc)?;
                let arg = pop(&mut stack)?;
                match id {
                    sys::XFER_SEND_TO => {
                        require_perm(state.permissions, perm::BLE)?;
                        host.on_xfer_send_to(arg);
                    }
                    sys::XFER_DECIDE => {
                        require_perm(state.permissions, perm::BLE)?;
                        host.on_xfer_decide(arg != 0);
                    }
                    sys::XFER_SET_MODE => {
                        require_perm(state.permissions, perm::BLE)?;
                        host.on_xfer_set_mode(arg != 0);
                    }
                    sys::SIG_SET_AUTO => {
                        require_perm(state.permissions, perm::RADIO_TX)?;
                        host.on_sig_set_auto(arg != 0);
                    }
                    sys::SIG_SET_POLL => {
                        require_perm(state.permissions, perm::RADIO_TX)?;
                        host.on_sig_set_poll(arg);
                    }
                    sys::SPEC_SET_WIDTH => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.on_spec_set_width(arg);
                    }
                    sys::SPEC_SET_VIEW => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.on_spec_set_view(arg);
                    }
                    sys::STORE_PUT => {
                        require_perm(state.permissions, perm::STORAGE)?;
                        let val = get_string(&strings, pop(&mut stack)?)?;
                        let key = get_string(&strings, arg)?;
                        host.on_store_put(&key, &val);
                    }
                    sys::STORE_DEL => {
                        require_perm(state.permissions, perm::STORAGE)?;
                        let key = get_string(&strings, arg)?;
                        host.on_store_del(&key);
                    }
                    sys::LOG_OPEN => {
                        require_perm(state.permissions, perm::STORAGE)?;
                        let path = get_string(&strings, arg)?;
                        host.on_log_open(&path);
                    }
                    sys::LOG_APPEND => {
                        require_perm(state.permissions, perm::STORAGE)?;
                        let line = get_string(&strings, arg)?;
                        host.on_log_append(&line);
                    }
                    sys::DISC_SET_FILTER => {
                        require_perm(state.permissions, perm::RADIO_RX)?;
                        host.on_disc_set_filter(arg != 0);
                    }
                    sys::SEND_ADVERT_MODE => {
                        require_perm(state.permissions, perm::RADIO_TX)?;
                        host.on_send_advert_mode(arg != 0);
                    }
                    sys::LOG_APPEND_DISC => {
                        require_perm(state.permissions, perm::STORAGE | perm::RADIO_RX)?;
                        host.on_log_append_disc(arg);
                    }
                    sys::FXFER_SEND_TO => {
                        require_perm(state.permissions, perm::BLE_XFER)?;
                        host.on_fxfer_send_to(arg);
                    }
                    sys::FXFER_SET_PATH => {
                        require_perm(state.permissions, perm::BLE_XFER)?;
                        let path = get_string(&strings, arg)?;
                        host.on_fxfer_set_path(&path);
                    }
                    sys::MSG_SET_THREAD => {
                        require_perm(state.permissions, perm::CONTACTS)?;
                        host.on_msg_set_thread(arg);
                    }
                    sys::RFD_APPLY => {
                        require_perm(state.permissions, perm::RADIO_CFG)?;
                        host.on_rfd_apply(arg);
                    }
                    _ => {}
                }
            }
            op::FMT_INT => {
                let prefix_id = i32::from(read_u16(code, &mut pc)?);
                let suffix_id = i32::from(read_u16(code, &mut pc)?);
                let val = pop(&mut stack)?;
                let prefix = get_string(&strings, prefix_id)?;
                let suffix = get_string(&strings, suffix_id)?;
                let formatted = format!("{prefix}{val}{suffix}");
                let idx = push_string(&mut strings, formatted)?;
                push(&mut stack, idx)?;
            }
            op::STR_CAT => {
                let rhs = get_string(&strings, pop(&mut stack)?)?;
                let lhs = get_string(&strings, pop(&mut stack)?)?;
                let idx = push_string(&mut strings, format!("{lhs}{rhs}"))?;
                push(&mut stack, idx)?;
            }
            op::EMIT_SECTION => {
                let s_id = i32::from(read_u16(code, &mut pc)?);
                let text = get_string(&strings, s_id)?;
                push_widget(&mut widgets, HostWidget::SectionHeader { text })?;
            }
            op::EMIT_KPI => {
                let v2 = get_string(&strings, pop(&mut stack)?)?;
                let l2 = get_string(&strings, pop(&mut stack)?)?;
                let v1 = get_string(&strings, pop(&mut stack)?)?;
                let l1 = get_string(&strings, pop(&mut stack)?)?;
                push_widget(&mut widgets, HostWidget::KpiRow { label1: l1, val1: v1, label2: l2, val2: v2 })?;
            }
            op::EMIT_CARD => {
                let body = get_string(&strings, pop(&mut stack)?)?;
                let title = get_string(&strings, pop(&mut stack)?)?;
                push_widget(&mut widgets, HostWidget::InfoCard { title, body })?;
            }
            op::EMIT_BUTTON => {
                let action_id = read_i32(code, &mut pc)?;
                let label = get_string(&strings, i32::from(read_u16(code, &mut pc)?))?;
                let subtitle = get_string(&strings, i32::from(read_u16(code, &mut pc)?))?;
                let accent = read_u8(code, &mut pc)? != 0;
                push_widget(&mut widgets, HostWidget::ActionButton { action_id, label, subtitle, accent })?;
            }
            op::EMIT_TOGGLE => {
                let action_id = read_i32(code, &mut pc)?;
                let label = get_string(&strings, i32::from(read_u16(code, &mut pc)?))?;
                let subtitle = get_string(&strings, i32::from(read_u16(code, &mut pc)?))?;
                let checked = pop(&mut stack)? != 0;
                push_widget(&mut widgets, HostWidget::ToggleRow { action_id, label, subtitle, checked })?;
            }
            op::EMIT_BADGE => {
                let good = pop(&mut stack)? != 0;
                let value = get_string(&strings, pop(&mut stack)?)?;
                let label = get_string(&strings, pop(&mut stack)?)?;
                push_widget(&mut widgets, HostWidget::StatusBadge { label, value, good })?;
            }
            op::EMIT_SKYPLOT => {
                require_perm(state.permissions, perm::GPS)?;
                let has_fix = pop(&mut stack)? != 0;
                let lon = get_string(&strings, pop(&mut stack)?)?;
                let lat = get_string(&strings, pop(&mut stack)?)?;
                let summary = get_string(&strings, pop(&mut stack)?)?;
                let fix_label = get_string(&strings, pop(&mut stack)?)?;
                push_widget(
                    &mut widgets,
                    HostWidget::Skyplot { fix_label, summary, lat, lon, has_fix },
                )?;
            }
            op::EMIT_LINE_GRAPH => {
                let min_label = get_string(&strings, pop(&mut stack)?)?;
                let max_label = get_string(&strings, pop(&mut stack)?)?;
                let svg_path = get_string(&strings, pop(&mut stack)?)?;
                let title = get_string(&strings, pop(&mut stack)?)?;
                push_widget(
                    &mut widgets,
                    HostWidget::LineGraph { title, svg_path, max_label, min_label },
                )?;
            }
            op::EMIT_BUTTON_DYN => {
                let accent = read_u8(code, &mut pc)? != 0;
                let action_id = pop(&mut stack)?;
                let subtitle = get_string(&strings, pop(&mut stack)?)?;
                let label = get_string(&strings, pop(&mut stack)?)?;
                push_widget(
                    &mut widgets,
                    HostWidget::ActionButton { action_id, label, subtitle, accent },
                )?;
            }
            op::EMIT_WATERFALL => {
                require_perm(state.permissions, perm::RADIO_RX)?;
                let right_label = get_string(&strings, pop(&mut stack)?)?;
                let center_label = get_string(&strings, pop(&mut stack)?)?;
                let left_label = get_string(&strings, pop(&mut stack)?)?;
                let title = get_string(&strings, pop(&mut stack)?)?;
                push_widget(
                    &mut widgets,
                    HostWidget::Waterfall { title, left_label, center_label, right_label },
                )?;
            }
            op::EMIT_BUTTON_ROW => {
                let count = usize::from(read_u8(code, &mut pc)?);
                if count == 0 || count > 6 {
                    return Err(VmError::BadProgram);
                }
                let mut specs: Vec<(i32, String)> = Vec::with_capacity(count);
                for _ in 0..count {
                    let action_id = read_i32(code, &mut pc)?;
                    let label = get_string(&strings, i32::from(read_u16(code, &mut pc)?))?;
                    specs.push((action_id, label));
                }
                // Accents were pushed in button order; pop them back off.
                let mut buttons: Vec<(i32, String, bool)> =
                    specs.into_iter().map(|(id, label)| (id, label, false)).collect();
                for i in (0..count).rev() {
                    buttons[i].2 = pop(&mut stack)? != 0;
                }
                push_widget(&mut widgets, HostWidget::ButtonRow { buttons })?;
            }
            op::EMIT_BANNER => {
                let action_id = read_i32(code, &mut pc)?;
                let message = get_string(&strings, i32::from(read_u16(code, &mut pc)?))?;
                let button = get_string(&strings, i32::from(read_u16(code, &mut pc)?))?;
                let accent = read_u8(code, &mut pc)? != 0;
                push_widget(
                    &mut widgets,
                    HostWidget::Banner { action_id, message, button, accent },
                )?;
            }
            op::EMIT_LIST_ROW => {
                let action_id = read_i32(code, &mut pc)?;
                let accent = read_u8(code, &mut pc)? != 0;
                let meta = get_string(&strings, pop(&mut stack)?)?;
                let secondary = get_string(&strings, pop(&mut stack)?)?;
                let primary = get_string(&strings, pop(&mut stack)?)?;
                if pending_list_rows.len() < MAX_LIST_ROWS {
                    pending_list_rows.push(HostListRow {
                        primary,
                        secondary,
                        meta,
                        accent,
                        action_id,
                    });
                }
            }
            op::EMIT_LIST => {
                let title = get_string(&strings, i32::from(read_u16(code, &mut pc)?))?;
                let rows = core::mem::take(&mut pending_list_rows);
                push_widget(&mut widgets, HostWidget::List { title, rows })?;
            }
            op::EMIT_TEXTFIELD => {
                if textfield_emits >= 1 {
                    return Err(VmError::BadProgram);
                }
                let action_id = read_i32(code, &mut pc)?;
                let label = get_string(&strings, i32::from(read_u16(code, &mut pc)?))?;
                let placeholder = get_string(&strings, i32::from(read_u16(code, &mut pc)?))?;
                let value = get_string(&strings, i32::from(read_u16(code, &mut pc)?))?;
                push_widget(
                    &mut widgets,
                    HostWidget::TextField {
                        action_id,
                        label,
                        placeholder,
                        value,
                    },
                )?;
                textfield_emits += 1;
            }
            op::EMIT_PROGRESS => {
                let label = get_string(&strings, i32::from(read_u16(code, &mut pc)?))?;
                let caption = get_string(&strings, i32::from(read_u16(code, &mut pc)?))?;
                let pct = pop(&mut stack)?.clamp(0, 100);
                push_widget(
                    &mut widgets,
                    HostWidget::Progress {
                        label,
                        pct,
                        caption,
                    },
                )?;
            }
            op::EMIT_CHOICE_ROW => {
                let selected = read_i32(code, &mut pc)?;
                let count = usize::from(read_u8(code, &mut pc)?);
                if count == 0 || count > 6 {
                    return Err(VmError::BadProgram);
                }
                let mut options: Vec<(i32, String)> = Vec::with_capacity(count);
                for _ in 0..count {
                    let action_id = read_i32(code, &mut pc)?;
                    let label = get_string(&strings, i32::from(read_u16(code, &mut pc)?))?;
                    options.push((action_id, label));
                }
                push_widget(
                    &mut widgets,
                    HostWidget::ChoiceRow { options, selected },
                )?;
            }
            other => return Err(VmError::UnknownOpcode(other)),
        }
    }

    Ok(widgets)
}

/// Great-circle distance in metres between two WGS84 points (lat/lon × 1e6).
pub fn geo_distance_m(lat1_e6: i32, lon1_e6: i32, lat2_e6: i32, lon2_e6: i32) -> i32 {
    let lat1 = (lat1_e6 as f64) * 1e-6 * core::f64::consts::PI / 180.0;
    let lon1 = (lon1_e6 as f64) * 1e-6 * core::f64::consts::PI / 180.0;
    let lat2 = (lat2_e6 as f64) * 1e-6 * core::f64::consts::PI / 180.0;
    let lon2 = (lon2_e6 as f64) * 1e-6 * core::f64::consts::PI / 180.0;
    let dlat = lat2 - lat1;
    let dlon = lon2 - lon1;
    let a = libm::sin(dlat / 2.0) * libm::sin(dlat / 2.0)
        + libm::cos(lat1) * libm::cos(lat2) * libm::sin(dlon / 2.0) * libm::sin(dlon / 2.0);
    let c = 2.0 * libm::atan2(libm::sqrt(a), libm::sqrt(1.0 - a));
    (6_371_000.0 * c) as i32
}

/// Initial bearing in degrees `[0, 359]` from point 1 to point 2.
pub fn geo_bearing_deg(lat1_e6: i32, lon1_e6: i32, lat2_e6: i32, lon2_e6: i32) -> i32 {
    let lat1 = (lat1_e6 as f64) * 1e-6 * core::f64::consts::PI / 180.0;
    let lon1 = (lon1_e6 as f64) * 1e-6 * core::f64::consts::PI / 180.0;
    let lat2 = (lat2_e6 as f64) * 1e-6 * core::f64::consts::PI / 180.0;
    let lon2 = (lon2_e6 as f64) * 1e-6 * core::f64::consts::PI / 180.0;
    let dlon = lon2 - lon1;
    let y = libm::sin(dlon) * libm::cos(lat2);
    let x = libm::cos(lat1) * libm::sin(lat2)
        - libm::sin(lat1) * libm::cos(lat2) * libm::cos(dlon);
    let mut deg = libm::atan2(y, x) * 180.0 / core::f64::consts::PI;
    if deg < 0.0 {
        deg += 360.0;
    }
    deg as i32
}

fn require_perm(granted: u32, needed: u32) -> Result<(), VmError> {
    if (granted & needed) == needed {
        Ok(())
    } else {
        Err(VmError::PermissionDenied)
    }
}

fn push(stack: &mut Vec<i32>, v: i32) -> Result<(), VmError> {
    if stack.len() >= MAX_STACK {
        return Err(VmError::StackOverflow);
    }
    stack.push(v);
    Ok(())
}

fn pop(stack: &mut Vec<i32>) -> Result<i32, VmError> {
    stack.pop().ok_or(VmError::StackUnderflow)
}

fn binop(stack: &mut Vec<i32>, f: impl FnOnce(i32, i32) -> i32) -> Result<(), VmError> {
    let b = pop(stack)?;
    let a = pop(stack)?;
    push(stack, f(a, b))
}

fn push_string(strings: &mut Vec<String>, s: String) -> Result<i32, VmError> {
    if strings.len() >= MAX_STRINGS {
        return Err(VmError::StringLimitExceeded);
    }
    let idx = strings.len() as i32;
    strings.push(s);
    Ok(idx)
}

fn get_string(strings: &[String], idx: i32) -> Result<String, VmError> {
    let u = usize::try_from(idx).map_err(|_| VmError::BadString(idx))?;
    strings.get(u).cloned().ok_or(VmError::BadString(idx))
}

fn push_widget(widgets: &mut Vec<HostWidget>, w: HostWidget) -> Result<(), VmError> {
    if widgets.len() >= MAX_WIDGETS {
        return Err(VmError::WidgetLimitExceeded);
    }
    widgets.push(w);
    Ok(())
}

fn read_u8(code: &[u8], pc: &mut usize) -> Result<u8, VmError> {
    let v = *code.get(*pc).ok_or(VmError::BadProgram)?;
    *pc += 1;
    Ok(v)
}

fn read_u16(code: &[u8], pc: &mut usize) -> Result<u16, VmError> {
    if *pc + 2 > code.len() {
        return Err(VmError::BadProgram);
    }
    let v = u16::from_le_bytes([code[*pc], code[*pc + 1]]);
    *pc += 2;
    Ok(v)
}

fn read_i32(code: &[u8], pc: &mut usize) -> Result<i32, VmError> {
    if *pc + 4 > code.len() {
        return Err(VmError::BadProgram);
    }
    let v = i32::from_le_bytes([code[*pc], code[*pc + 1], code[*pc + 2], code[*pc + 3]]);
    *pc += 4;
    Ok(v)
}

/// Ergonomic assembler for building `MetisBytecodeV1` payloads in tools and tests.
#[derive(Default)]
pub struct ProgramBuilder {
    strings: Vec<String>,
    code: Vec<u8>,
}

impl ProgramBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn intern(&mut self, s: &str) -> u16 {
        if let Some(pos) = self.strings.iter().position(|x| x == s) {
            return pos as u16;
        }
        let idx = self.strings.len() as u16;
        self.strings.push(String::from(s));
        idx
    }

    pub fn pc(&self) -> u16 {
        self.code.len() as u16
    }

    pub fn push_i32(&mut self, v: i32) {
        self.code.push(op::PUSH_I32);
        self.code.extend_from_slice(&v.to_le_bytes());
    }

    pub fn push_str(&mut self, s: &str) {
        let id = self.intern(s);
        self.push_i32(i32::from(id));
    }

    pub fn load_reg(&mut self, reg: u8) {
        self.code.extend_from_slice(&[op::LOAD_REG, reg]);
    }

    pub fn store_reg(&mut self, reg: u8) {
        self.code.extend_from_slice(&[op::STORE_REG, reg]);
    }

    pub fn add(&mut self) { self.code.push(op::ADD); }
    pub fn sub(&mut self) { self.code.push(op::SUB); }
    pub fn mul(&mut self) { self.code.push(op::MUL); }
    pub fn div(&mut self) { self.code.push(op::DIV); }
    pub fn eq(&mut self) { self.code.push(op::EQ); }
    pub fn lt(&mut self) { self.code.push(op::LT); }
    pub fn gt(&mut self) { self.code.push(op::GT); }
    pub fn not(&mut self) { self.code.push(op::NOT); }
    pub fn pop(&mut self) { self.code.push(op::POP); }
    pub fn dup(&mut self) { self.code.push(op::DUP); }
    pub fn load_event(&mut self) { self.code.push(op::LOAD_EVENT); }
    pub fn sys_i32(&mut self, id: u8) { self.code.extend_from_slice(&[op::SYS_I32, id]); }
    pub fn sys_str(&mut self, id: u8) { self.code.extend_from_slice(&[op::SYS_STR, id]); }
    pub fn sys_act(&mut self, id: u8) { self.code.extend_from_slice(&[op::SYS_ACT, id]); }
    pub fn sys_str_at(&mut self, id: u8) { self.code.extend_from_slice(&[op::SYS_STR_AT, id]); }
    pub fn sys_act_at(&mut self, id: u8) { self.code.extend_from_slice(&[op::SYS_ACT_AT, id]); }

    pub fn jump_placeholder(&mut self) -> usize {
        self.code.push(op::JUMP);
        let patch_at = self.code.len();
        self.code.extend_from_slice(&0u16.to_le_bytes());
        patch_at
    }

    /// Unconditional jump to an absolute code offset (e.g. a loop head from `pc()`).
    pub fn jump_to(&mut self, target: u16) {
        self.code.push(op::JUMP);
        self.code.extend_from_slice(&target.to_le_bytes());
    }

    pub fn fmt_int(&mut self, prefix: &str, suffix: &str) {
        let p = self.intern(prefix);
        let s = self.intern(suffix);
        self.code.push(op::FMT_INT);
        self.code.extend_from_slice(&p.to_le_bytes());
        self.code.extend_from_slice(&s.to_le_bytes());
    }

    /// Pops rhs then lhs string handles and pushes `lhs + rhs`.
    pub fn str_cat(&mut self) {
        self.code.push(op::STR_CAT);
    }

    /// Emits `EMIT_LIST_ROW` expecting primary/secondary/meta already on the stack.
    pub fn emit_list_row_dyn(&mut self, action_id: i32, accent: bool) {
        self.code.push(op::EMIT_LIST_ROW);
        self.code.extend_from_slice(&action_id.to_le_bytes());
        self.code.push(u8::from(accent));
    }

    pub fn jump_if_zero_placeholder(&mut self) -> usize {
        self.code.push(op::JUMP_IF_ZERO);
        let patch_at = self.code.len();
        self.code.extend_from_slice(&0u16.to_le_bytes());
        patch_at
    }

    pub fn patch_jump(&mut self, patch_at: usize) {
        let target = (self.code.len() as u16).to_le_bytes();
        self.code[patch_at] = target[0];
        self.code[patch_at + 1] = target[1];
    }

    pub fn emit_section(&mut self, title: &str) {
        let id = self.intern(title);
        self.code.push(op::EMIT_SECTION);
        self.code.extend_from_slice(&id.to_le_bytes());
    }

    pub fn emit_kpi(&mut self) { self.code.push(op::EMIT_KPI); }
    pub fn emit_card(&mut self) { self.code.push(op::EMIT_CARD); }

    pub fn emit_button(&mut self, action_id: i32, label: &str, subtitle: &str, accent: bool) {
        let l = self.intern(label);
        let s = self.intern(subtitle);
        self.code.push(op::EMIT_BUTTON);
        self.code.extend_from_slice(&action_id.to_le_bytes());
        self.code.extend_from_slice(&l.to_le_bytes());
        self.code.extend_from_slice(&s.to_le_bytes());
        self.code.push(u8::from(accent));
    }

    pub fn emit_toggle(&mut self, action_id: i32, label: &str, subtitle: &str) {
        let l = self.intern(label);
        let s = self.intern(subtitle);
        self.code.push(op::EMIT_TOGGLE);
        self.code.extend_from_slice(&action_id.to_le_bytes());
        self.code.extend_from_slice(&l.to_le_bytes());
        self.code.extend_from_slice(&s.to_le_bytes());
    }

    /// Emits an ActionButton whose label/subtitle/action_id are computed at
    /// runtime: push label handle, subtitle handle, then action_id first.
    pub fn emit_button_dyn(&mut self, accent: bool) {
        self.code.push(op::EMIT_BUTTON_DYN);
        self.code.push(u8::from(accent));
    }

    pub fn emit_badge(&mut self) { self.code.push(op::EMIT_BADGE); }
    pub fn emit_skyplot(&mut self) { self.code.push(op::EMIT_SKYPLOT); }
    pub fn emit_line_graph(&mut self) { self.code.push(op::EMIT_LINE_GRAPH); }
    pub fn emit_waterfall(&mut self) { self.code.push(op::EMIT_WATERFALL); }
    /// Emits a compact button row. Push one accent `i32` per button (in
    /// button order) before calling this.
    pub fn emit_button_row(&mut self, buttons: &[(i32, &str)]) {
        self.code.push(op::EMIT_BUTTON_ROW);
        self.code.push(buttons.len() as u8);
        for (action_id, label) in buttons {
            let l = self.intern(label);
            self.code.extend_from_slice(&action_id.to_le_bytes());
            self.code.extend_from_slice(&l.to_le_bytes());
        }
    }

    /// Thin status strip: `message` on the left, a small `button` on the right.
    pub fn emit_banner(&mut self, action_id: i32, message: &str, button: &str, accent: bool) {
        let m = self.intern(message);
        let b = self.intern(button);
        self.code.push(op::EMIT_BANNER);
        self.code.extend_from_slice(&action_id.to_le_bytes());
        self.code.extend_from_slice(&m.to_le_bytes());
        self.code.extend_from_slice(&b.to_le_bytes());
        self.code.push(u8::from(accent));
    }

    pub fn emit_list_row(
        &mut self,
        action_id: i32,
        primary: &str,
        secondary: &str,
        meta: &str,
        accent: bool,
    ) {
        self.push_str(primary);
        self.push_str(secondary);
        self.push_str(meta);
        self.code.push(op::EMIT_LIST_ROW);
        self.code.extend_from_slice(&action_id.to_le_bytes());
        self.code.push(u8::from(accent));
    }

    pub fn emit_list(&mut self, title: &str) {
        let t = self.intern(title);
        self.code.push(op::EMIT_LIST);
        self.code.extend_from_slice(&t.to_le_bytes());
    }

    /// Emits a TextField (≤1 per tick). `value` is the initial draft shown in the field.
    pub fn emit_textfield(
        &mut self,
        action_id: i32,
        label: &str,
        placeholder: &str,
        value: &str,
    ) {
        let l = self.intern(label);
        let p = self.intern(placeholder);
        let v = self.intern(value);
        self.code.push(op::EMIT_TEXTFIELD);
        self.code.extend_from_slice(&action_id.to_le_bytes());
        self.code.extend_from_slice(&l.to_le_bytes());
        self.code.extend_from_slice(&p.to_le_bytes());
        self.code.extend_from_slice(&v.to_le_bytes());
    }

    /// Emits Progress; pops `pct` from the stack (clamped 0..=100 in the VM).
    pub fn emit_progress(&mut self, label: &str, caption: &str) {
        let l = self.intern(label);
        let c = self.intern(caption);
        self.code.push(op::EMIT_PROGRESS);
        self.code.extend_from_slice(&l.to_le_bytes());
        self.code.extend_from_slice(&c.to_le_bytes());
    }

    /// Emits ChoiceRow. `selected` is the accented option `action_id` (`-1` = none).
    pub fn emit_choice_row(&mut self, selected: i32, options: &[(i32, &str)]) {
        self.code.push(op::EMIT_CHOICE_ROW);
        self.code.extend_from_slice(&selected.to_le_bytes());
        self.code.push(options.len() as u8);
        for (id, label) in options {
            let s = self.intern(label);
            self.code.extend_from_slice(&id.to_le_bytes());
            self.code.extend_from_slice(&s.to_le_bytes());
        }
    }

    pub fn halt(&mut self) { self.code.push(op::HALT); }

    pub fn finish(self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(self.strings.len() as u16).to_le_bytes());
        for s in &self.strings {
            out.extend_from_slice(&(s.len() as u16).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        out.extend_from_slice(&self.code);
        out
    }
}

/// Non-seeded `FXFER.MAP` bytecode (API v2.3 smoke: BLE file pipe UI).
pub fn fxfer_demo_bytecode() -> Vec<u8> {
    let mut x = ProgramBuilder::new();
    // Events: 1 Enable BT, 2 Recv, 3 Stop, 4 Scan, 5 Send peer0, 6 Cancel
    x.load_event();
    x.push_i32(1);
    x.eq();
    let n1 = x.jump_if_zero_placeholder();
    x.sys_act(sys::FXFER_ENABLE_BT);
    let a1 = x.jump_placeholder();
    x.patch_jump(n1);

    x.load_event();
    x.push_i32(2);
    x.eq();
    let n2 = x.jump_if_zero_placeholder();
    x.sys_act(sys::FXFER_RECV_START);
    let a2 = x.jump_placeholder();
    x.patch_jump(n2);

    x.load_event();
    x.push_i32(3);
    x.eq();
    let n3 = x.jump_if_zero_placeholder();
    x.sys_act(sys::FXFER_RECV_STOP);
    let a3 = x.jump_placeholder();
    x.patch_jump(n3);

    x.load_event();
    x.push_i32(4);
    x.eq();
    let n4 = x.jump_if_zero_placeholder();
    x.sys_act(sys::FXFER_SCAN);
    let a4 = x.jump_placeholder();
    x.patch_jump(n4);

    x.load_event();
    x.push_i32(5);
    x.eq();
    let n5 = x.jump_if_zero_placeholder();
    x.push_str("demo.txt");
    x.sys_act_at(sys::FXFER_SET_PATH);
    x.push_i32(0);
    x.sys_act_at(sys::FXFER_SEND_TO);
    let a5 = x.jump_placeholder();
    x.patch_jump(n5);

    x.load_event();
    x.push_i32(6);
    x.eq();
    let n6 = x.jump_if_zero_placeholder();
    x.sys_act(sys::FXFER_CANCEL);
    let a6 = x.jump_placeholder();
    x.patch_jump(n6);

    x.patch_jump(a1);
    x.patch_jump(a2);
    x.patch_jump(a3);
    x.patch_jump(a4);
    x.patch_jump(a5);
    x.patch_jump(a6);

    x.emit_section("FILE XFER");
    x.push_str("State");
    x.sys_i32(sys::FXFER_STATE);
    x.fmt_int("", "");
    x.push_str("Peers");
    x.sys_i32(sys::FXFER_PEER_COUNT);
    x.fmt_int("", "");
    x.emit_kpi();
    x.sys_i32(sys::FXFER_PCT);
    x.emit_progress("Transfer", "host consent for incoming");
    x.push_i32(1);
    x.push_i32(0);
    x.push_i32(0);
    x.emit_button_row(&[
        (1, "BT On"),
        (2, "Recv"),
        (4, "Scan"),
    ]);
    x.push_i32(0);
    x.push_i32(0);
    x.push_i32(0);
    x.emit_button_row(&[(5, "Send #0"), (3, "Stop"), (6, "Cancel")]);
    x.halt();
    x.finish()
}

/// Non-seeded `LISTDEMO.MAP` bytecode (API v2.4 smoke: store, Discover, contacts/msg/pkt/chan).
pub fn list_demo_bytecode() -> Vec<u8> {
    let mut x = ProgramBuilder::new();
    x.emit_section("API V2");
    x.push_str("OS API");
    x.sys_i32(sys::API_VERSION);
    x.fmt_int("", "");
    x.push_str("Chans");
    x.sys_i32(sys::CHAN_COUNT);
    x.fmt_int("", "");
    x.emit_kpi();
    x.push_str("ok");
    x.push_str("demo");
    x.sys_act_at(sys::STORE_PUT);
    x.sys_act(sys::DISC_SCAN_NOW);
    // Default message thread = #Public (API v2.4).
    x.push_i32(0);
    x.sys_act_at(sys::MSG_SET_THREAD);

    // Prefer contacts when host has any; else packet ring; else static hint rows.
    x.sys_i32(sys::CONTACTS_COUNT);
    let no_contacts = x.jump_if_zero_placeholder();
    x.push_i32(0);
    x.store_reg(8);
    let c_loop = x.pc();
    x.load_reg(8);
    x.sys_i32(sys::CONTACTS_COUNT);
    x.lt();
    let c_done = x.jump_if_zero_placeholder();
    x.load_reg(8);
    x.push_i32(8);
    x.lt();
    let c_cap = x.jump_if_zero_placeholder();
    x.push_i32(0);
    x.push_i32(65536);
    x.mul();
    x.load_reg(8);
    x.add();
    x.sys_str_at(sys::CONTACT_STR_AT);
    x.push_i32(2);
    x.push_i32(65536);
    x.mul();
    x.load_reg(8);
    x.add();
    x.sys_str_at(sys::CONTACT_STR_AT);
    x.push_i32(4);
    x.push_i32(65536);
    x.mul();
    x.load_reg(8);
    x.add();
    x.sys_i32(sys::CONTACT_I32_AT);
    x.fmt_int("", " dBm");
    x.emit_list_row_dyn(0, true);
    x.load_reg(8);
    x.push_i32(1);
    x.add();
    x.store_reg(8);
    x.jump_to(c_loop);
    x.patch_jump(c_done);
    x.patch_jump(c_cap);
    let after_lists = x.jump_placeholder();
    x.patch_jump(no_contacts);

    x.sys_i32(sys::PKT_COUNT);
    let no_pkt = x.jump_if_zero_placeholder();
    x.push_i32(0);
    x.store_reg(8);
    let p_loop = x.pc();
    x.load_reg(8);
    x.sys_i32(sys::PKT_COUNT);
    x.lt();
    let p_done = x.jump_if_zero_placeholder();
    x.load_reg(8);
    x.push_i32(8);
    x.lt();
    let p_cap = x.jump_if_zero_placeholder();
    x.push_i32(0);
    x.push_i32(65536);
    x.mul();
    x.load_reg(8);
    x.add();
    x.sys_str_at(sys::PKT_STR_AT);
    x.push_i32(2);
    x.push_i32(65536);
    x.mul();
    x.load_reg(8);
    x.add();
    x.sys_str_at(sys::PKT_STR_AT);
    x.push_i32(1);
    x.push_i32(65536);
    x.mul();
    x.load_reg(8);
    x.add();
    x.sys_i32(sys::PKT_I32_AT);
    x.fmt_int("", " dBm");
    x.emit_list_row_dyn(0, true);
    x.load_reg(8);
    x.push_i32(1);
    x.add();
    x.store_reg(8);
    x.jump_to(p_loop);
    x.patch_jump(p_done);
    x.patch_jump(p_cap);
    let after_pkt = x.jump_placeholder();
    x.patch_jump(no_pkt);

    x.emit_list_row(1, "Tap Scan", "host fills", "DISC_*", true);
    x.emit_list_row(2, "Store", "demo=ok", "STORAGE", false);
    x.patch_jump(after_lists);
    x.patch_jump(after_pkt);

    x.emit_list("List Demo");
    x.halt();
    x.finish()
}

/// Wardrive Market app: Start/Stop Discover+GPS CSV logging on SD.
///
/// Runtime state: R15 = running (0/1), R14 = repeaters-only filter (0/1).
pub fn wardrive_bytecode() -> Vec<u8> {
    let mut x = ProgramBuilder::new();

    // --- Event dispatch ---
    x.load_event();
    x.push_i32(1);
    x.eq();
    let not_start = x.jump_if_zero_placeholder();
    x.push_i32(1);
    x.store_reg(15);
    x.sys_i32(sys::SD_MOUNTED);
    let no_sd_start = x.jump_if_zero_placeholder();
    x.push_str("LOGS/WARD");
    x.sys_i32(sys::UNIX_SECS);
    x.fmt_int("", ".CSV");
    x.str_cat();
    x.sys_act_at(sys::LOG_OPEN);
    x.push_str(
        "unix,lat_e6,lon_e6,alt_m,name,pubkey8,role,rssi_dbm,snr_x10,remote_snr_x10,route",
    );
    x.sys_act_at(sys::LOG_APPEND);
    x.sys_act(sys::MAP_TRAIL_CLEAR);
    x.patch_jump(no_sd_start);
    let after_ev = x.jump_placeholder();
    x.patch_jump(not_start);

    x.load_event();
    x.push_i32(2);
    x.eq();
    let not_stop = x.jump_if_zero_placeholder();
    x.push_i32(0);
    x.store_reg(15);
    x.sys_act(sys::LOG_CLOSE);
    let after_stop = x.jump_placeholder();
    x.patch_jump(not_stop);

    x.load_event();
    x.push_i32(3);
    x.eq();
    let not_filter = x.jump_if_zero_placeholder();
    x.load_reg(14);
    let to_rpt = x.jump_if_zero_placeholder();
    // currently 1 → all
    x.push_i32(0);
    x.store_reg(14);
    x.push_i32(0);
    x.sys_act_at(sys::DISC_SET_FILTER);
    let after_filt = x.jump_placeholder();
    x.patch_jump(to_rpt);
    x.push_i32(1);
    x.store_reg(14);
    x.push_i32(1);
    x.sys_act_at(sys::DISC_SET_FILTER);
    x.patch_jump(after_filt);
    let after_filter = x.jump_placeholder();
    x.patch_jump(not_filter);

    x.load_event();
    x.push_i32(4);
    x.eq();
    let not_map = x.jump_if_zero_placeholder();
    x.sys_act(sys::OPEN_MAPS);
    let after_map = x.jump_placeholder();
    x.patch_jump(not_map);

    x.load_event();
    x.push_i32(5);
    x.eq();
    let not_up = x.jump_if_zero_placeholder();
    x.sys_act(sys::NETWORK_UPLOAD);
    let after_up = x.jump_placeholder();
    x.patch_jump(not_up);

    x.load_event();
    x.push_i32(6);
    x.eq();
    let not_confirm = x.jump_if_zero_placeholder();
    x.sys_act(sys::NETWORK_UPLOAD_CONFIRM);
    let after_confirm = x.jump_placeholder();
    x.patch_jump(not_confirm);

    x.load_event();
    x.push_i32(7);
    x.eq();
    let not_cancel = x.jump_if_zero_placeholder();
    x.sys_act(sys::NETWORK_UPLOAD_CANCEL);
    x.patch_jump(not_cancel);

    x.patch_jump(after_ev);
    x.patch_jump(after_stop);
    x.patch_jump(after_filter);
    x.patch_jump(after_map);
    x.patch_jump(after_up);
    x.patch_jump(after_confirm);

    // --- Probe / log while running ---
    x.load_reg(15);
    let not_running = x.jump_if_zero_placeholder();

    x.sys_i32(sys::WARD_PROBE_DUE);
    let not_due = x.jump_if_zero_placeholder();
    x.sys_i32(sys::DISC_SCANNING);
    let already = x.jump_if_zero_placeholder();
    let after_probe = x.jump_placeholder();
    x.patch_jump(already);
    x.sys_act(sys::DISC_SCAN_NOW);
    x.sys_act(sys::WARD_MARK_PROBE);
    x.sys_i32(sys::GPS_LAT_E6);
    x.store_reg(0);
    x.sys_i32(sys::GPS_LON_E6);
    x.store_reg(1);
    x.push_i32(0x00_38_BD_F8);
    x.store_reg(2);
    x.sys_act(sys::MAP_TRAIL_PUSH);
    x.patch_jump(after_probe);
    x.patch_jump(not_due);

    x.push_i32(0);
    x.store_reg(8);
    let loop_head = x.pc();
    x.load_reg(8);
    x.sys_i32(sys::DISC_COUNT);
    x.lt();
    let loop_done = x.jump_if_zero_placeholder();
    x.load_reg(8);
    x.push_i32(12);
    x.lt();
    let loop_cap = x.jump_if_zero_placeholder();

    x.load_reg(8);
    x.sys_act_at(sys::LOG_APPEND_DISC);

    x.push_i32(0);
    x.push_i32(65536);
    x.mul();
    x.load_reg(8);
    x.add();
    x.sys_str_at(sys::DISC_STR_AT);

    x.push_i32(0);
    x.push_i32(65536);
    x.mul();
    x.load_reg(8);
    x.add();
    x.sys_i32(sys::DISC_I32_AT);
    x.fmt_int("", " dBm");

    x.push_i32(1);
    x.push_i32(65536);
    x.mul();
    x.load_reg(8);
    x.add();
    x.sys_i32(sys::DISC_I32_AT);
    x.fmt_int("SNR ", "");
    x.emit_list_row_dyn(0, true);

    x.load_reg(8);
    x.push_i32(1);
    x.add();
    x.store_reg(8);
    x.jump_to(loop_head);
    x.patch_jump(loop_done);
    x.patch_jump(loop_cap);
    x.patch_jump(not_running);

    // --- UI ---
    x.emit_section("WARDRIVE");

    // Consent confirm strip (armed by Upload → NETWORK_UPLOAD).
    x.sys_i32(sys::WARD_UPLOAD_PENDING);
    let no_pending = x.jump_if_zero_placeholder();
    x.push_str("Upload?");
    x.sys_i32(sys::WARD_UPLOAD_PENDING);
    x.fmt_int("Send ", " points over Wi-Fi");
    x.emit_card();
    x.emit_banner(6, "Confirm upload", "Send", true);
    x.push_i32(0);
    x.emit_button_row(&[(7, "Cancel")]);
    let after_pending_ui = x.jump_placeholder();
    x.patch_jump(no_pending);

    x.load_reg(15);
    let show_stop = x.jump_if_zero_placeholder();
    x.push_i32(1);
    x.push_i32(0);
    x.push_i32(0);
    x.emit_button_row(&[(2, "Stop"), (3, "Filter"), (4, "Map")]);
    let after_btns = x.jump_placeholder();
    x.patch_jump(show_stop);
    x.push_i32(1);
    x.push_i32(0);
    x.push_i32(0);
    x.emit_button_row(&[(1, "Start"), (3, "Filter"), (5, "Upload")]);
    x.patch_jump(after_btns);
    x.patch_jump(after_pending_ui);

    x.push_str("Fix");
    x.sys_i32(sys::GPS_HAS_FIX);
    x.fmt_int("", "");
    x.push_str("Samples");
    x.sys_i32(sys::LOG_LINES);
    x.fmt_int("", "");
    x.emit_kpi();

    x.push_str("Scan");
    x.sys_i32(sys::DISC_SECS_LEFT);
    x.fmt_int("", "s");
    x.push_str("RSSI");
    x.sys_i32(sys::LORA_RSSI);
    x.fmt_int("", "");
    x.emit_kpi();

    x.sys_i32(sys::SD_MOUNTED);
    let sd_ok = x.jump_if_zero_placeholder();
    x.sys_i32(sys::GPS_HAS_FIX);
    let fix_ok = x.jump_if_zero_placeholder();
    x.sys_i32(sys::BATTERY_SAVER);
    let saver_off = x.jump_if_zero_placeholder();
    x.emit_banner(0, "Paused: Battery Saver", "OK", false);
    let after_st = x.jump_placeholder();
    x.patch_jump(saver_off);
    x.emit_banner(0, "Logging to SD", "OK", true);
    let after_st2 = x.jump_placeholder();
    x.patch_jump(fix_ok);
    x.emit_banner(0, "Need GPS fix", "OK", false);
    let after_st3 = x.jump_placeholder();
    x.patch_jump(sd_ok);
    x.emit_banner(0, "Insert SD card", "OK", false);
    x.patch_jump(after_st);
    x.patch_jump(after_st2);
    x.patch_jump(after_st3);

    x.emit_list("Sightings");
    x.halt();
    x.finish()
}


#[cfg(test)]
mod tests {
    use super::*;

    struct MockHost {
        chimes: u32,
        adverts: u32,
        sent_to: Option<i32>,
        decided: Option<bool>,
        mode_send: Option<bool>,
        scanned: bool,
        probed: bool,
        auto: bool,
        set_auto: Option<bool>,
        set_poll: Option<i32>,
        scanning: bool,
        width: i32,
        view: i32,
        scan_toggles: u32,
        set_width: Option<i32>,
        set_view: Option<i32>,
        store_kv: Vec<(String, String)>,
        last_get: String,
        disc_scan: bool,
        advert_zero: Option<bool>,
        fxfer_scanned: bool,
        msg_thread: i32,
        msg_set_thread: Option<i32>,
        rfd_selftests: u32,
        rfd_aborts: u32,
        rfd_applied: Option<i32>,
    }

    fn mock_host() -> MockHost {
        MockHost {
            chimes: 0,
            adverts: 0,
            sent_to: None,
            decided: None,
            mode_send: None,
            scanned: false,
            probed: false,
            auto: false,
            set_auto: None,
            set_poll: None,
            scanning: true,
            width: 0,
            view: 0,
            scan_toggles: 0,
            set_width: None,
            set_view: None,
            store_kv: Vec::new(),
            last_get: String::new(),
            disc_scan: false,
            advert_zero: None,
            fxfer_scanned: false,
            msg_thread: 0,
            msg_set_thread: None,
            rfd_selftests: 0,
            rfd_aborts: 0,
            rfd_applied: None,
        }
    }

    impl HostContext for MockHost {
        fn node_name(&self) -> &str { "Metis-01" }
        fn public_key_short(&self) -> &str { "8F9188D1" }
        fn battery_pct(&self) -> i32 { 87 }
        fn battery_mv(&self) -> i32 { 4080 }
        fn uptime_secs(&self) -> i32 { 320 }
        fn lora_freq_mhz(&self) -> &str { "927.875 MHz" }
        fn lora_rssi(&self) -> i32 { -62 }
        fn lora_snr_x10(&self) -> i32 { 85 }
        fn contacts_count(&self) -> i32 { 14 }
        fn messages_count(&self) -> i32 { 42 }
        fn gps_has_fix(&self) -> bool { true }
        fn gps_sats(&self) -> i32 { 9 }
        fn gps_lat_e6(&self) -> i32 { 34_052_200 }
        fn gps_lon_e6(&self) -> i32 { -118_243_700 }
        fn rfd_i32_at(&self, packed: i32) -> i32 {
            match (packed >> 16, packed & 0xFFFF) {
                (0, 1) => -117,
                (3, 0) => 6,
                _ => 0,
            }
        }
        fn rfd_graph_path(&self) -> &str { "M 0 30 L 264 22" }
        fn on_rfd_selftest(&mut self) { self.rfd_selftests += 1; }
        fn on_rfd_abort(&mut self) { self.rfd_aborts += 1; }
        fn on_rfd_apply(&mut self, fix: i32) { self.rfd_applied = Some(fix); }
        fn on_play_chime(&mut self) { self.chimes += 1; }
        fn on_send_advert(&mut self) { self.adverts += 1; }
        fn xfer_status(&self) -> &str { "Advertising — waiting for a contact card" }
        fn xfer_peer_count(&self) -> i32 { 2 }
        fn xfer_peer_name(&self, idx: i32) -> &str {
            match idx { 0 => "Alpha", 1 => "Bravo", _ => "" }
        }
        fn xfer_peer_detail(&self, idx: i32) -> &str {
            match idx { 0 => "-55 dBm", 1 => "-70 dBm", _ => "" }
        }
        fn xfer_countdown(&self) -> i32 { 42 }
        fn on_xfer_scan(&mut self) { self.scanned = true; }
        fn on_xfer_send_to(&mut self, idx: i32) { self.sent_to = Some(idx); }
        fn on_xfer_decide(&mut self, accept: bool) { self.decided = Some(accept); }
        fn on_xfer_set_mode(&mut self, send: bool) { self.mode_send = Some(send); }
        fn sig_bars(&self) -> i32 { 4 }
        fn sig_snr_str(&self) -> &str { "+7.5 dB" }
        fn sig_heard(&self) -> i32 { 23 }
        fn sig_sent_flood(&self) -> i32 { 11 }
        fn sig_sent_direct(&self) -> i32 { 3 }
        fn sig_recv_flood(&self) -> i32 { 17 }
        fn sig_recv_direct(&self) -> i32 { 5 }
        fn sig_auto_discover(&self) -> bool { self.auto }
        fn sig_poll_mins(&self) -> i32 { 15 }
        fn on_sig_probe(&mut self) { self.probed = true; }
        fn on_sig_set_auto(&mut self, on: bool) { self.set_auto = Some(on); self.auto = on; }
        fn on_sig_set_poll(&mut self, mins: i32) { self.set_poll = Some(mins); }
        fn spec_scanning(&self) -> bool { self.scanning }
        fn spec_width(&self) -> i32 { self.width }
        fn spec_view(&self) -> i32 { self.view }
        fn spec_status(&self) -> &str { "Mesh paused while scanning" }
        fn spec_peak_str(&self) -> &str { "-87 dBm @ 910.525 MHz" }
        fn spec_axis_l(&self) -> &str { "903" }
        fn spec_axis_c(&self) -> &str { "915" }
        fn spec_axis_r(&self) -> &str { "927 MHz" }
        fn on_spec_scan_toggle(&mut self) { self.scan_toggles += 1; self.scanning = !self.scanning; }
        fn on_spec_set_width(&mut self, w: i32) { self.set_width = Some(w); self.width = w; }
        fn on_spec_set_view(&mut self, v: i32) { self.set_view = Some(v); self.view = v; }
        fn air_high_load(&self) -> bool { false }
        fn air_has_errors(&self) -> bool { true }
        fn air_avg_str(&self) -> &str { "3.2%" }
        fn air_peak_str(&self) -> &str { "12.0%" }
        fn air_tx_str(&self) -> &str { "1.5 s" }
        fn air_rx_str(&self) -> &str { "8 s" }
        fn air_budget_str(&self) -> &str { "96.8%" }
        fn air_budget_tx_str(&self) -> &str { "4 pkt" }
        fn air_budget_rx_str(&self) -> &str { "19 pkt" }
        fn air_budget_err_str(&self) -> &str { "2" }
        fn air_status_str(&self) -> &str { "Healthy" }
        fn air_split_str(&self) -> &str { "RX 84% · TX 16%" }
        fn air_graph_path(&self) -> &str { "M 0 44 L 132 22 L 264 30" }
        fn store_get(&self, key: &str) -> &str {
            self.store_kv
                .iter()
                .find(|(k, _)| k == key)
                .map_or("", |(_, v)| v.as_str())
        }
        fn store_used(&self) -> i32 {
            self.store_kv.iter().map(|(k, v)| (k.len() + v.len()) as i32).sum()
        }
        fn on_store_put(&mut self, key: &str, val: &str) {
            if let Some((_, slot)) = self.store_kv.iter_mut().find(|(k, _)| k == key) {
                *slot = String::from(val);
            } else {
                self.store_kv.push((String::from(key), String::from(val)));
            }
        }
        fn disc_count(&self) -> i32 { 2 }
        fn disc_str_at(&self, packed: i32) -> &str {
            let field = (packed >> 16) & 0xFFFF;
            let idx = packed & 0xFFFF;
            match (field, idx) {
                (0, 0) => "Alpha",
                (0, 1) => "Bravo",
                (1, _) => "Direct",
                _ => "",
            }
        }
        fn disc_i32_at(&self, packed: i32) -> i32 {
            let field = (packed >> 16) & 0xFFFF;
            let idx = packed & 0xFFFF;
            match (field, idx) {
                (0, 0) => -70,
                (0, 1) => -90,
                (1, 0) => 85,
                (1, 1) => 40,
                (5, 0) => 70,
                (5, 1) => 30,
                _ => 0,
            }
        }
        fn contact_i32_at(&self, packed: i32) -> i32 {
            let field = (packed >> 16) & 0xFFFF;
            let idx = packed & 0xFFFF;
            match (field, idx) {
                (0, 0) => 1, // role repeater
                (4, 0) => -55,
                (5, 0) => 72,
                _ => 0,
            }
        }
        fn contact_str_at(&self, packed: i32) -> &str {
            let field = (packed >> 16) & 0xFFFF;
            let idx = packed & 0xFFFF;
            match (field, idx) {
                (0, 0) => "Relay-A",
                (1, 0) => "AABBCCDD",
                (2, 0) => "Repeater",
                _ => "",
            }
        }
        fn msg_i32_at(&self, packed: i32) -> i32 {
            let field = (packed >> 16) & 0xFFFF;
            let idx = packed & 0xFFFF;
            match (field, idx) {
                (0, 0) => 0,
                (3, 0) => -80,
                (5, 0) => 1_700_000_100, // unix secs
                (6, 0) => 1,
                _ => 0,
            }
        }
        fn msg_str_at(&self, packed: i32) -> &str {
            let field = (packed >> 16) & 0xFFFF;
            let idx = packed & 0xFFFF;
            match (field, idx) {
                (0, 0) => "Ada",
                (1, 0) => "hello #Public",
                (2, 0) => "12:01",
                (3, 0) => {
                    if self.msg_thread == 0 {
                        "#Public"
                    } else {
                        "#Ops"
                    }
                }
                _ => "",
            }
        }
        fn chan_count(&self) -> i32 { 1 }
        fn chan_i32_at(&self, packed: i32) -> i32 {
            let field = (packed >> 16) & 0xFFFF;
            let idx = packed & 0xFFFF;
            match (field, idx) {
                (0, 0) => 3, // channel id
                _ => 0,
            }
        }
        fn chan_str_at(&self, packed: i32) -> &str {
            let field = (packed >> 16) & 0xFFFF;
            let idx = packed & 0xFFFF;
            match (field, idx) {
                (0, 0) => "#Ops",
                _ => "",
            }
        }
        fn on_msg_set_thread(&mut self, conv_id: i32) {
            self.msg_set_thread = Some(conv_id);
            if conv_id == 0 || conv_id == 3 {
                self.msg_thread = conv_id;
            }
        }
        fn pkt_count(&self) -> i32 { 1 }
        fn pkt_i32_at(&self, packed: i32) -> i32 {
            let field = (packed >> 16) & 0xFFFF;
            let idx = packed & 0xFFFF;
            match (field, idx) {
                (0, 0) => 1, // advert
                (1, 0) => -62,
                (2, 0) => 40,
                (3, 0) => 0,
                (4, 0) => 1_700_000_001,
                (6, 0) => 4, // PayloadType::Advert
                (7, 0) => 0, // Flood
                _ => 0,
            }
        }
        fn pkt_str_at(&self, packed: i32) -> &str {
            let field = (packed >> 16) & 0xFFFF;
            let idx = packed & 0xFFFF;
            match (field, idx) {
                (0, 0) => "NodeX",
                (1, 0) => "11223344",
                (2, 0) => "advert",
                _ => "",
            }
        }
        fn sd_mounted(&self) -> bool { true }
        fn unix_secs(&self) -> i32 { 1_700_000_000 }
        fn ward_probe_due(&self) -> bool { true }
        fn on_disc_scan_now(&mut self) { self.disc_scan = true; }
        fn on_send_advert_mode(&mut self, zero_hop: bool) {
            self.advert_zero = Some(zero_hop);
            self.adverts += 1;
        }
        fn gps_alt_m(&self) -> i32 { 120 }
        fn gps_speed_x10(&self) -> i32 { 45 }
        fn gps_heading_deg(&self) -> i32 { 270 }
        fn on_fxfer_scan(&mut self) { self.fxfer_scanned = true; }
    }

    #[test]
    fn api_v2_version_store_list_and_geo() {
        // STORE_PUT: stack [val_h, key_h] (key on top as ACT_AT arg).
        let mut p = ProgramBuilder::new();
        p.push_str("world");
        p.push_str("hello");
        p.sys_act_at(sys::STORE_PUT);
        p.push_str("hello");
        p.sys_str_at(sys::STORE_GET);
        p.emit_list_row(1, "Alpha", "Direct", "-70", true);
        p.emit_list("Nearby");
        p.push_i32(34_052_200);
        p.store_reg(0);
        p.push_i32(-118_243_700);
        p.store_reg(1);
        p.push_i32(34_052_200);
        p.store_reg(2);
        p.push_i32(-118_243_700);
        p.store_reg(3);
        p.sys_i32(sys::GEO_DISTANCE_M);
        p.store_reg(5);
        p.halt();

        let mut host = mock_host();
        let mut state = VmState::new(perm::STORAGE | perm::GPS);
        let w = run_tick(&p.finish(), &mut state, 0, &mut host).unwrap();
        assert_eq!(host.store_get("hello"), "world");
        assert!(w.iter().any(|x| matches!(
            x,
            HostWidget::List { title, rows } if title == "Nearby" && rows.len() == 1
        )));
        assert_eq!(state.regs[5], 0);

        let mut p2 = ProgramBuilder::new();
        p2.sys_i32(sys::API_VERSION);
        p2.store_reg(6);
        p2.halt();
        let mut st2 = VmState::new(0);
        run_tick(&p2.finish(), &mut st2, 0, &mut host).unwrap();
        assert_eq!(st2.regs[6], i32::from(crate::mapp::CURRENT_OS_API));
    }

    #[test]
    fn api_v2_disc_and_advert_mode() {
        let mut p = ProgramBuilder::new();
        p.sys_act(sys::DISC_SCAN_NOW);
        p.push_i32(1);
        p.sys_act_at(sys::SEND_ADVERT_MODE);
        p.push_i32(0); // field 0 rssi, index 0
        p.sys_i32(sys::DISC_I32_AT);
        p.store_reg(1);
        p.halt();
        let mut host = mock_host();
        let mut state = VmState::new(perm::RADIO_TX | perm::RADIO_RX);
        run_tick(&p.finish(), &mut state, 0, &mut host).unwrap();
        assert!(host.disc_scan);
        assert_eq!(host.advert_zero, Some(true));
        assert_eq!(state.regs[1], -70);
    }

    #[test]
    fn api_v23_fxfer_demo_encodes_under_2kib() {
        extern crate std;
        use crate::mapp::{self, MappManifest, RuntimeKind, CURRENT_OS_API};
        let payload = fxfer_demo_bytecode();
        let mut host = mock_host();
        let perms = perm::BLE_XFER | perm::STORAGE;
        let widgets = run_tick(&payload, &mut VmState::new(perms), 0, &mut host).unwrap();
        assert!(widgets.iter().any(|w| matches!(w, HostWidget::Progress { .. })));
        let manifest = MappManifest {
            id: String::from("fxfer"),
            name: String::from("File Xfer"),
            version: String::from("1.0.0"),
            author: String::from("Metis"),
            description: String::from("API v2.3 BLE_XFER smoke"),
            icon: String::from("transfer"),
            runtime: RuntimeKind::MetisBytecodeV1,
            permissions: perms,
            min_os_api: CURRENT_OS_API,
            signed: false,
        };
        let bytes = mapp::encode(&manifest, &payload, None).expect("encode");
        assert!(bytes.len() < 2048, "FXFER must stay tiny (got {} B)", bytes.len());
    }

    #[test]
    fn api_v23_fxfer_syscalls_require_perm_and_query() {
        let mut p = ProgramBuilder::new();
        p.sys_i32(sys::FXFER_STATE);
        p.store_reg(0);
        p.sys_i32(sys::FXFER_PCT);
        p.store_reg(1);
        p.sys_act(sys::FXFER_SCAN);
        p.halt();
        let code = p.finish();
        let mut host = mock_host();
        // Missing perm → trap
        assert!(run_tick(&code, &mut VmState::new(0), 0, &mut host).is_err());
        let mut st = VmState::new(perm::BLE_XFER);
        run_tick(&code, &mut st, 0, &mut host).unwrap();
        assert_eq!(st.regs[0], 0);
        assert_eq!(st.regs[1], 0);
        assert!(host.fxfer_scanned);
    }

    #[test]
    fn api_v22_contact_msg_pkt_packed_at() {
        let mut p = ProgramBuilder::new();
        // contact name @0
        p.push_i32(0);
        p.sys_str_at(sys::CONTACT_STR_AT);
        p.store_reg(1);
        // contact rssi field 4 @0
        p.push_i32((4 << 16) | 0);
        p.sys_i32(sys::CONTACT_I32_AT);
        p.store_reg(2);
        // msg body field 1 @0
        p.push_i32((1 << 16) | 0);
        p.sys_str_at(sys::MSG_STR_AT);
        p.store_reg(3);
        p.sys_i32(sys::PKT_COUNT);
        p.store_reg(4);
        p.push_i32((1 << 16) | 0); // rssi
        p.sys_i32(sys::PKT_I32_AT);
        p.store_reg(5);
        p.halt();
        let mut host = mock_host();
        let mut state = VmState::new(perm::CONTACTS | perm::RADIO_RX);
        run_tick(&p.finish(), &mut state, 0, &mut host).unwrap();
        assert_eq!(state.regs[2], -55);
        assert_eq!(state.regs[4], 1);
        assert_eq!(state.regs[5], -62);
        // empty out-of-range stays safe zeros / empty (no trap)
        let mut p2 = ProgramBuilder::new();
        p2.push_i32((0 << 16) | 99);
        p2.sys_i32(sys::CONTACT_I32_AT);
        p2.store_reg(0);
        p2.push_i32((0 << 16) | 99);
        p2.sys_str_at(sys::PKT_STR_AT);
        p2.store_reg(1);
        p2.halt();
        let mut st2 = VmState::new(perm::CONTACTS | perm::RADIO_RX);
        run_tick(&p2.finish(), &mut st2, 0, &mut host).unwrap();
        assert_eq!(st2.regs[0], 0);
    }

    #[test]
    fn api_v24_msg_thread_chan_and_pkt_fields() {
        let mut p = ProgramBuilder::new();
        p.sys_i32(sys::CHAN_COUNT);
        p.store_reg(0);
        p.push_i32(0); // field 0 id @ index 0
        p.sys_i32(sys::CHAN_I32_AT);
        p.store_reg(1);
        p.push_i32(0);
        p.sys_str_at(sys::CHAN_STR_AT);
        p.store_reg(2);
        p.push_i32(3);
        p.sys_act_at(sys::MSG_SET_THREAD);
        p.push_i32((5 << 16) | 0); // msg unix
        p.sys_i32(sys::MSG_I32_AT);
        p.store_reg(3);
        p.push_i32((6 << 16) | 0); // pkt payload_type
        p.sys_i32(sys::PKT_I32_AT);
        p.store_reg(4);
        p.push_i32((7 << 16) | 0); // pkt route
        p.sys_i32(sys::PKT_I32_AT);
        p.store_reg(5);
        p.halt();
        let code = p.finish();
        let mut host = mock_host();
        assert!(run_tick(&code, &mut VmState::new(0), 0, &mut host).is_err());
        let mut st = VmState::new(perm::CONTACTS | perm::RADIO_RX);
        run_tick(&code, &mut st, 0, &mut host).unwrap();
        assert_eq!(st.regs[0], 1);
        assert_eq!(st.regs[1], 3);
        assert_eq!(host.msg_set_thread, Some(3));
        assert_eq!(host.msg_thread, 3);
        assert_eq!(st.regs[3], 1_700_000_100);
        assert_eq!(st.regs[4], 4);
        assert_eq!(st.regs[5], 0);
    }

    #[test]
    fn api_v22_list_demo_prefers_contacts() {
        let payload = list_demo_bytecode();
        let mut host = mock_host();
        let mut state = VmState::new(
            perm::STORAGE | perm::RADIO_RX | perm::RADIO_TX | perm::CONTACTS,
        );
        let widgets = run_tick(&payload, &mut state, 0, &mut host).unwrap();
        assert!(host.disc_scan);
        assert!(widgets.iter().any(|w| matches!(
            w,
            HostWidget::List { title, rows }
                if title == "List Demo" && !rows.is_empty()
                    && rows[0].primary == "Relay-A"
        )));
    }

    #[test]
    fn wardrive_bytecode_starts_and_lists() {
        extern crate std;
        use crate::mapp::{self, MappManifest, RuntimeKind, CURRENT_OS_API};

        let payload = wardrive_bytecode();
        let perms = perm::GPS
            | perm::RADIO_RX
            | perm::RADIO_TX
            | perm::STORAGE
            | perm::NETWORK;
        let mut host = mock_host();
        let mut state = VmState::new(perms);
        let widgets = run_tick(&payload, &mut state, 1, &mut host).unwrap();
        assert_eq!(state.regs[15], 1);
        assert!(host.disc_scan);
        assert!(widgets.iter().any(|w| matches!(w, HostWidget::List { title, .. } if title == "Sightings")));
        assert!(widgets.iter().any(|w| matches!(w, HostWidget::SectionHeader { text } if text == "WARDRIVE")));

        let manifest = MappManifest {
            id: String::from("ward"),
            name: String::from("Wardrive"),
            version: String::from("1.1.0"),
            author: String::from("Metis"),
            description: String::from("Wardrive"),
            icon: String::from("discover"),
            runtime: RuntimeKind::MetisBytecodeV1,
            permissions: perms,
            min_os_api: CURRENT_OS_API,
            signed: false,
        };
        let bytes = mapp::encode(&manifest, &payload, None).expect("encode");
        assert!(bytes.len() < 4096, "WARD.MAP should stay lean (got {} B)", bytes.len());
        if let Ok(path) = std::env::var("METIS_WRITE_WARD") {
            std::fs::write(&path, &bytes).unwrap_or_else(|e| panic!("write {path}: {e}"));
        }
    }

    #[test]
    fn emit_textfield_progress_choice_row() {
        let mut p = ProgramBuilder::new();
        p.emit_textfield(9, "Name", "type here", "Ada");
        p.push_i32(150); // clamped to 100
        p.emit_progress("Upload", "sending");
        p.emit_choice_row(2, &[(1, "A"), (2, "B"), (3, "C")]);
        p.halt();
        let mut host = mock_host();
        let mut state = VmState::new(0);
        let widgets = run_tick(&p.finish(), &mut state, 0, &mut host).unwrap();
        assert!(widgets.iter().any(|w| matches!(
            w,
            HostWidget::TextField {
                action_id: 9,
                label,
                placeholder,
                value,
            } if label == "Name" && placeholder == "type here" && value == "Ada"
        )));
        assert!(widgets.iter().any(|w| matches!(
            w,
            HostWidget::Progress {
                label,
                pct: 100,
                caption,
            } if label == "Upload" && caption == "sending"
        )));
        assert!(widgets.iter().any(|w| matches!(
            w,
            HostWidget::ChoiceRow { options, selected: 2 }
                if options.len() == 3 && options[1] == (2, String::from("B"))
        )));

        // Second TextField in one tick must fail.
        let mut p2 = ProgramBuilder::new();
        p2.emit_textfield(1, "A", "", "");
        p2.emit_textfield(2, "B", "", "");
        p2.halt();
        assert!(run_tick(&p2.finish(), &mut VmState::new(0), 0, &mut host).is_err());
    }

    #[test]
    fn api_v2_list_demo_bundle_encodes_under_2kib() {
        extern crate std;
        use crate::mapp::{self, MappManifest, RuntimeKind, CURRENT_OS_API};

        let payload = list_demo_bytecode();
        let mut host = mock_host();
        let perms = perm::STORAGE | perm::RADIO_RX | perm::RADIO_TX | perm::CONTACTS;
        let mut state = VmState::new(perms);
        let widgets = run_tick(&payload, &mut state, 0, &mut host).unwrap();
        assert!(host.disc_scan);
        assert_eq!(host.store_get("demo"), "ok");
        assert!(widgets.iter().any(|w| matches!(w, HostWidget::List { .. })));

        let manifest = MappManifest {
            id: String::from("list_demo"),
            name: String::from("List Demo"),
            version: String::from("1.0.0"),
            author: String::from("Metis"),
            description: String::from("API v2.2 smoke: store, Discover, contacts/pkt list."),
            icon: String::from("discover"),
            runtime: RuntimeKind::MetisBytecodeV1,
            permissions: perms,
            min_os_api: CURRENT_OS_API,
            signed: false,
        };
        let bytes = mapp::encode(&manifest, &payload, None).expect("encode");
        assert!(bytes.len() < 2048, "LISTDEMO must stay tiny (got {} B)", bytes.len());

        if let Ok(path) = std::env::var("METIS_WRITE_LISTDEMO") {
            std::fs::write(&path, &bytes).unwrap_or_else(|e| panic!("write {path}: {e}"));
        }
    }

    #[test]
    fn executes_interactive_counter_and_host_queries() {
        let mut b = ProgramBuilder::new();
        // If event == 1: reg[0] += 1; play chime
        b.load_event();
        b.push_i32(1);
        b.eq();
        let skip = b.jump_if_zero_placeholder();
        b.load_reg(0);
        b.push_i32(1);
        b.add();
        b.store_reg(0);
        b.sys_act(sys::PLAY_CHIME);
        b.patch_jump(skip);

        b.emit_section("NODE DIAGNOSTICS");
        b.push_str("Battery");
        b.sys_i32(sys::BATTERY_PCT);
        b.fmt_int("", "%");
        b.push_str("Taps");
        b.load_reg(0);
        b.fmt_int("", "");
        b.emit_kpi();
        b.emit_button(1, "Ping Chime", "Increment counter & play chime", true);
        b.halt();

        let payload = b.finish();
        let mut state = VmState::new(perm::AUDIO);
        let mut host = mock_host();

        let w0 = run_tick(&payload, &mut state, 0, &mut host).unwrap();
        assert_eq!(host.chimes, 0);
        assert_eq!(w0.len(), 3);
        assert_eq!(
            w0[1],
            HostWidget::KpiRow {
                label1: String::from("Battery"),
                val1: String::from("87%"),
                label2: String::from("Taps"),
                val2: String::from("0"),
            }
        );

        let w1 = run_tick(&payload, &mut state, 1, &mut host).unwrap();
        assert_eq!(host.chimes, 1);
        assert_eq!(
            w1[1],
            HostWidget::KpiRow {
                label1: String::from("Battery"),
                val1: String::from("87%"),
                label2: String::from("Taps"),
                val2: String::from("1"),
            }
        );
    }

    #[test]
    fn xfer_syscalls_dynamic_peer_buttons_and_actions() {
        let mut b = ProgramBuilder::new();
        // Event 101 => send our card to peer (101 - 100) via the parameterised action.
        b.load_event();
        b.push_i32(101);
        b.eq();
        let skip_send = b.jump_if_zero_placeholder();
        b.load_event();
        b.push_i32(100);
        b.sub();
        b.sys_act_at(sys::XFER_SEND_TO);
        b.patch_jump(skip_send);
        // Event 2 => switch to Send mode.
        b.load_event();
        b.push_i32(2);
        b.eq();
        let skip_mode = b.jump_if_zero_placeholder();
        b.push_i32(1);
        b.sys_act_at(sys::XFER_SET_MODE);
        b.patch_jump(skip_mode);

        b.emit_section("CONTACT EXCHANGE");
        // One dynamic button per peer: label, subtitle, action_id = 100 + idx.
        b.push_i32(0);
        b.sys_str_at(sys::XFER_PEER_NAME);
        b.push_i32(0);
        b.sys_str_at(sys::XFER_PEER_DETAIL);
        b.push_i32(100);
        b.emit_button_dyn(true);
        b.push_i32(1);
        b.sys_str_at(sys::XFER_PEER_NAME);
        b.push_i32(1);
        b.sys_str_at(sys::XFER_PEER_DETAIL);
        b.push_i32(101);
        b.emit_button_dyn(false);
        b.push_str("Status");
        b.sys_str(sys::XFER_STATUS);
        b.emit_card();
        b.halt();
        let payload = b.finish();

        let mut host = mock_host();
        let mut state = VmState::new(perm::BLE);
        let widgets = run_tick(&payload, &mut state, 101, &mut host).unwrap();
        assert_eq!(host.sent_to, Some(1));
        assert_eq!(
            widgets[1],
            HostWidget::ActionButton {
                action_id: 100,
                label: String::from("Alpha"),
                subtitle: String::from("-55 dBm"),
                accent: true,
            }
        );
        assert_eq!(
            widgets[2],
            HostWidget::ActionButton {
                action_id: 101,
                label: String::from("Bravo"),
                subtitle: String::from("-70 dBm"),
                accent: false,
            }
        );
        assert_eq!(
            widgets[3],
            HostWidget::InfoCard {
                title: String::from("Status"),
                body: String::from("Advertising — waiting for a contact card"),
            }
        );

        // Mode action delivers its boolean argument.
        let mut host = mock_host();
        let mut state = VmState::new(perm::BLE);
        run_tick(&payload, &mut state, 2, &mut host).unwrap();
        assert_eq!(host.mode_send, Some(true));

        // Without the BLE permission every XFER syscall is denied.
        let mut host = mock_host();
        let mut denied = VmState::new(perm::NONE);
        assert_eq!(
            run_tick(&payload, &mut denied, 0, &mut host),
            Err(VmError::PermissionDenied)
        );
    }

    #[test]
    fn signal_syscalls_render_counters_and_forward_actions() {
        let mut b = ProgramBuilder::new();
        // Event 1 => probe; event 2 => flip auto-discover; event 12 => poll 15 min.
        b.load_event();
        b.push_i32(1);
        b.eq();
        let skip = b.jump_if_zero_placeholder();
        b.sys_act(sys::SIG_PROBE);
        b.patch_jump(skip);
        b.load_event();
        b.push_i32(2);
        b.eq();
        let skip = b.jump_if_zero_placeholder();
        b.push_i32(1);
        b.sys_i32(sys::SIG_AUTO_DISCOVER);
        b.sub();
        b.sys_act_at(sys::SIG_SET_AUTO);
        b.patch_jump(skip);
        b.load_event();
        b.push_i32(12);
        b.eq();
        let skip = b.jump_if_zero_placeholder();
        b.push_i32(15);
        b.sys_act_at(sys::SIG_SET_POLL);
        b.patch_jump(skip);

        b.emit_section("SIGNAL");
        b.push_str("SNR");
        b.sys_str(sys::SIG_SNR_STR);
        b.push_str("Bars");
        b.sys_i32(sys::SIG_BARS);
        b.fmt_int("", " / 5");
        b.emit_kpi();
        b.push_str("Sent Flood");
        b.sys_i32(sys::SIG_SENT_FLOOD);
        b.fmt_int("", "");
        b.push_str("Recv Direct");
        b.sys_i32(sys::SIG_RECV_DIRECT);
        b.fmt_int("", "");
        b.emit_kpi();
        b.sys_i32(sys::SIG_AUTO_DISCOVER);
        b.emit_toggle(2, "Auto-Discover", "Ping nearby repeaters");
        b.halt();
        let payload = b.finish();

        let mut host = mock_host();
        let mut state = VmState::new(perm::RADIO_RX | perm::RADIO_TX);
        let w = run_tick(&payload, &mut state, 0, &mut host).unwrap();
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::KpiRow { label1, val1, label2, val2 }
            if label1 == "SNR" && val1 == "+7.5 dB" && label2 == "Bars" && val2 == "4 / 5")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::ToggleRow { action_id: 2, checked: false, .. })));

        // Probe + toggle-flip + poll interval reach the host.
        run_tick(&payload, &mut state, 1, &mut host).unwrap();
        assert!(host.probed);
        run_tick(&payload, &mut state, 2, &mut host).unwrap();
        assert_eq!(host.set_auto, Some(true));
        run_tick(&payload, &mut state, 12, &mut host).unwrap();
        assert_eq!(host.set_poll, Some(15));

        // Without RADIO_RX the metric queries are denied.
        let mut host = mock_host();
        let mut denied = VmState::new(perm::RADIO_TX);
        assert_eq!(
            run_tick(&payload, &mut denied, 0, &mut host),
            Err(VmError::PermissionDenied)
        );
    }

    #[test]
    fn rfd_syscalls_read_snapshot_and_gate_controls() {
        // Event 1 => self-test, 2 => abort, 3 => apply fix 6. Render: floor + graph.
        let build = |event_only: bool| {
            let mut b = ProgramBuilder::new();
            for (ev, act) in [(1, sys::RFD_SELFTEST), (2, sys::RFD_ABORT)] {
                b.load_event();
                b.push_i32(ev);
                b.eq();
                let skip = b.jump_if_zero_placeholder();
                b.sys_act(act);
                b.patch_jump(skip);
            }
            b.load_event();
            b.push_i32(3);
            b.eq();
            let skip = b.jump_if_zero_placeholder();
            b.push_i32(6);
            b.sys_act_at(sys::RFD_APPLY);
            b.patch_jump(skip);
            if !event_only {
                b.push_str("Floor");
                b.push_i32(1);
                b.sys_i32(sys::RFD_I32_AT);
                b.fmt_int("", " dBm");
                b.push_str("Finding");
                b.push_i32((3 << 16) | 0);
                b.sys_i32(sys::RFD_I32_AT);
                b.fmt_int("#", "");
                b.emit_kpi();
                b.push_str("Noise floor");
                b.sys_str(sys::RFD_GRAPH_PATH);
                b.push_str("-90");
                b.push_str("-130");
                b.emit_line_graph();
            }
            b.halt();
            b.finish()
        };
        let payload = build(false);
        let mut host = mock_host();
        let all = perm::RADIO_RX | perm::RADIO_CFG;
        let mut state = VmState::new(all);
        let w = run_tick(&payload, &mut state, 0, &mut host).unwrap();
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::KpiRow { val1, val2, .. } if val1 == "-117 dBm" && val2 == "#6")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::LineGraph { svg_path, .. } if svg_path == "M 0 30 L 264 22")));
        for ev in 1..=3 {
            run_tick(&payload, &mut state, ev, &mut host).unwrap();
        }
        assert_eq!((host.rfd_selftests, host.rfd_aborts, host.rfd_applied), (1, 1, Some(6)));

        // Reading needs RADIO_RX.
        let mut denied = VmState::new(perm::RADIO_CFG);
        assert_eq!(run_tick(&payload, &mut denied, 0, &mut mock_host()), Err(VmError::PermissionDenied));
        // Self-test and Apply need RADIO_CFG; Abort only RADIO_RX (always safe to stop).
        let controls = build(true);
        let mut rx_only = VmState::new(perm::RADIO_RX);
        let mut host = mock_host();
        assert_eq!(run_tick(&controls, &mut rx_only, 1, &mut host), Err(VmError::PermissionDenied));
        assert_eq!(run_tick(&controls, &mut rx_only, 3, &mut host), Err(VmError::PermissionDenied));
        run_tick(&controls, &mut rx_only, 2, &mut host).unwrap();
        assert_eq!((host.rfd_selftests, host.rfd_aborts, host.rfd_applied), (0, 1, None));
    }

    #[test]
    fn spectrum_syscalls_render_waterfall_and_forward_controls() {
        let mut b = ProgramBuilder::new();
        // Event 1 => scan toggle; event 12 => width 2; event 21 => Band view.
        b.load_event();
        b.push_i32(1);
        b.eq();
        let skip = b.jump_if_zero_placeholder();
        b.sys_act(sys::SPEC_SCAN);
        b.patch_jump(skip);
        b.load_event();
        b.push_i32(12);
        b.eq();
        let skip = b.jump_if_zero_placeholder();
        b.push_i32(2);
        b.sys_act_at(sys::SPEC_SET_WIDTH);
        b.patch_jump(skip);
        b.load_event();
        b.push_i32(21);
        b.eq();
        let skip = b.jump_if_zero_placeholder();
        b.push_i32(1);
        b.sys_act_at(sys::SPEC_SET_VIEW);
        b.patch_jump(skip);

        b.emit_section("SPECTRUM");
        // Width button row: accents computed from the host's current width.
        for w in 0..3i32 {
            b.sys_i32(sys::SPEC_WIDTH);
            b.push_i32(w);
            b.eq();
        }
        b.emit_button_row(&[(10, "Full"), (11, "+/-2M"), (12, "125k")]);
        b.push_str("Waterfall");
        b.sys_str(sys::SPEC_AXIS_L);
        b.sys_str(sys::SPEC_AXIS_C);
        b.sys_str(sys::SPEC_AXIS_R);
        b.emit_waterfall();
        b.push_str("State");
        b.sys_str(sys::SPEC_STATUS);
        b.push_str("Peak");
        b.sys_str(sys::SPEC_PEAK_STR);
        b.emit_kpi();
        b.push_str("Scanning");
        b.sys_i32(sys::SPEC_SCANNING);
        b.fmt_int("", "");
        b.push_str("Width");
        b.sys_i32(sys::SPEC_WIDTH);
        b.fmt_int("", "");
        b.emit_kpi();
        b.halt();
        let payload = b.finish();

        let mut host = mock_host();
        let mut state = VmState::new(perm::RADIO_RX);
        let w = run_tick(&payload, &mut state, 0, &mut host).unwrap();
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::Waterfall { title, left_label, center_label, right_label }
            if title == "Waterfall" && left_label == "903" && center_label == "915" && right_label == "927 MHz")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::KpiRow { label1, val1, .. }
            if label1 == "State" && val1 == "Mesh paused while scanning")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::KpiRow { label1, val1, label2, val2 }
            if label1 == "Scanning" && val1 == "1" && label2 == "Width" && val2 == "0")));
        // Button row carries per-button accents from the stack (width 0 active).
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::ButtonRow { buttons }
            if buttons.len() == 3
                && buttons[0] == (10, String::from("Full"), true)
                && buttons[1] == (11, String::from("+/-2M"), false)
                && buttons[2] == (12, String::from("125k"), false))));

        // Scan toggle + width/view selection reach the host.
        run_tick(&payload, &mut state, 1, &mut host).unwrap();
        assert_eq!(host.scan_toggles, 1);
        assert!(!host.scanning);
        run_tick(&payload, &mut state, 12, &mut host).unwrap();
        assert_eq!(host.set_width, Some(2));
        run_tick(&payload, &mut state, 21, &mut host).unwrap();
        assert_eq!(host.set_view, Some(1));

        // Without RADIO_RX the waterfall emit is denied.
        let mut denied = VmState::new(perm::NONE);
        assert_eq!(
            run_tick(&payload, &mut denied, 0, &mut host),
            Err(VmError::PermissionDenied)
        );
    }

    #[test]
    fn airtime_syscalls_render_badge_kpis_and_graph() {
        let mut b = ProgramBuilder::new();
        b.push_str("Load");
        b.sys_str(sys::AIR_STATUS_STR);
        b.push_i32(1);
        b.sys_i32(sys::AIR_HIGH_LOAD);
        b.sub();
        b.emit_badge();
        b.emit_section("UTILIZATION");
        b.push_str("Average");
        b.sys_str(sys::AIR_AVG_STR);
        b.push_str("Peak");
        b.sys_str(sys::AIR_PEAK_STR);
        b.emit_kpi();
        b.push_str("60s");
        b.sys_str(sys::AIR_GRAPH_PATH);
        b.push_str("25%");
        b.push_str("0%");
        b.emit_line_graph();
        b.push_str("Air Split");
        b.sys_str(sys::AIR_SPLIT_STR);
        b.emit_card();
        b.push_str("Remaining");
        b.sys_str(sys::AIR_BUDGET_STR);
        b.push_str("Errors");
        b.sys_str(sys::AIR_BUDGET_ERR_STR);
        b.emit_kpi();
        b.halt();
        let payload = b.finish();

        let mut host = mock_host();
        let mut state = VmState::new(perm::RADIO_RX);
        let w = run_tick(&payload, &mut state, 0, &mut host).unwrap();
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::StatusBadge { label, value, good: true }
            if label == "Load" && value == "Healthy")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::KpiRow { label1, val1, label2, val2 }
            if label1 == "Average" && val1 == "3.2%" && label2 == "Peak" && val2 == "12.0%")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::LineGraph { title, svg_path, max_label, min_label }
            if title == "60s"
                && svg_path == "M 0 44 L 132 22 L 264 30"
                && max_label == "25%"
                && min_label == "0%")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::InfoCard { title, body }
            if title == "Air Split" && body == "RX 84% · TX 16%")));
        assert!(w.iter().any(|x| matches!(x,
            HostWidget::KpiRow { label1, val1, label2, val2 }
            if label1 == "Remaining" && val1 == "96.8%" && label2 == "Errors" && val2 == "2")));

        let mut denied = VmState::new(perm::NONE);
        assert_eq!(
            run_tick(&payload, &mut denied, 0, &mut host),
            Err(VmError::PermissionDenied)
        );
    }

    #[test]
    fn enforces_permissions_and_step_budget() {
        // Permission check: GPS query without PERM_GPS fails.
        let mut b = ProgramBuilder::new();
        b.sys_i32(sys::GPS_SATS);
        b.halt();
        let mut state = VmState::new(perm::NONE);
        let mut host = mock_host();
        assert_eq!(run_tick(&b.finish(), &mut state, 0, &mut host), Err(VmError::PermissionDenied));

        // Infinite loop traps cleanly on MAX_STEPS.
        let loop_payload = [0u8, 0, op::JUMP, 0, 0];
        assert_eq!(run_tick(&loop_payload, &mut state, 0, &mut host), Err(VmError::StepLimitExceeded));
    }

    #[test]
    fn gnss_and_spectrum_syscalls_enforce_permissions_and_return_values() {
        let mut b = ProgramBuilder::new();
        b.push_str("Fix");
        b.sys_str(sys::GPS_FIX_TYPE);
        b.push_str("Noise");
        b.sys_i32(sys::LORA_NOISE_FLOOR_DBM);
        b.fmt_int("", " dBm");
        b.emit_kpi();
        b.halt();
        let payload = b.finish();

        let mut host = mock_host();
        let mut denied = VmState::new(perm::GPS);
        assert_eq!(run_tick(&payload, &mut denied, 0, &mut host), Err(VmError::PermissionDenied));

        let mut allowed = VmState::new(perm::GPS | perm::RADIO_RX);
        let widgets = run_tick(&payload, &mut allowed, 0, &mut host).unwrap();
        assert_eq!(
            widgets[0],
            HostWidget::KpiRow {
                label1: String::from("Fix"),
                val1: String::from("Searching..."),
                label2: String::from("Noise"),
                val2: String::from("-116 dBm"),
            }
        );
    }
}
