//! RF Doctor host engine (`RF.MAP`): idle noise-floor sampling, the self-noise
//! A/B test, the Discover-based repeater reach check, and one-tap fixes.
//!
//! Runs only while the RF Doctor app is open. It never retunes the radio and
//! never re-initialises it: a missing or unresponsive SX1262 becomes the
//! "radio not responding" finding. Self-noise switches hardware directly (not
//! through Settings) and always switches it back on close, abort, or error.
//! Fixes go through the UI settings properties, so the settings loop applies
//! them live and saves them with the usual debounce.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use embassy_time::{Duration, Instant};
use metis_mesh_core::meshcore::{preset_for_location, region_label_from_preset, RadioConfig};
use metis_mesh_core::rf_diag::{
    self as rd, fix, key, test_state, ChargerCompare, FloorWindow, Inputs, NoiseResult,
    ReachSample, ReachSummary, RfdSnapshot, SelfNoiseTest, Source, Toggle, NO_VALUE,
};
use metis_mesh_core::gps::GpsFix;
use metis_mesh_ui::MetisMeshWindow;
use slint::SharedString;

use crate::discover::DiscoverEntry;
use crate::keyboard::{self, BacklightMode};
use crate::radio::{AirtimeTracker, Sx1262Radio, FLOOR_SAMPLE_IDLE_MS};
use crate::show_toast;

/// Market id of the RF Doctor app.
pub const APP_ID: &str = "rf_doctor";
/// Idle RSSI sample period while the app is open (~20 Hz).
const SAMPLE_MS: u32 = 50;
/// Consecutive failed RSSI reads before the radio counts as not responding.
const DEAD_STREAK: u8 = 3;
/// Floor history needed before floor-based findings are shown.
const MIN_FLOOR_SECS: usize = 5;
/// Seconds on one power source before its floor is recorded.
const CHARGER_SETTLE_SECS: usize = 10;

/// Main-loop state the engine reads (and the hardware it may switch).
pub struct RfdEnv<'a> {
    pub ui: &'a MetisMeshWindow,
    pub cfg: RadioConfig,
    pub airtime: &'a AirtimeTracker,
    pub discover_scanning: bool,
    pub discover_results: &'a [DiscoverEntry],
    pub gps_fix: Option<GpsFix>,
    /// Persisted GNSS power mode (`0` = off) to restore after the test.
    pub gps_power_mode: u8,
    /// User LCD brightness to restore after the test.
    pub brightness: u8,
    pub screen_asleep: bool,
    pub set_backlight: &'a mut dyn FnMut(u8),
}

#[derive(Default)]
struct Intents {
    selftest: bool,
    abort: bool,
    apply: Option<i32>,
}

pub struct RfDiagEngine {
    pub open: bool,
    window: FloorWindow,
    last_roll: Instant,
    epoch: Instant,
    test: Option<SelfNoiseTest>,
    noise: Vec<NoiseResult>,
    test_state: i32,
    charger: ChargerCompare,
    charging: bool,
    reach_state: i32,
    reach_seen_scan: bool,
    reach: Option<ReachSummary>,
    radio_ok: bool,
    /// Airtime counters at open, so LBT stats cover this session only.
    base_defers: u32,
    base_wait_ms: u64,
    base_tx_pkts: u32,
    intents: Intents,
    /// Snapshot the app reads; rebuilt once a second and after events.
    pub snap: RfdSnapshot,
    dirty: bool,
}

impl RfDiagEngine {
    pub fn new(cfg: RadioConfig) -> Self {
        Self {
            open: false,
            window: FloorWindow::new(),
            last_roll: Instant::now(),
            epoch: Instant::now(),
            test: None,
            noise: Vec::new(),
            test_state: test_state::IDLE,
            charger: ChargerCompare::default(),
            charging: false,
            reach_state: 0,
            reach_seen_scan: false,
            reach: None,
            radio_ok: true,
            base_defers: 0,
            base_wait_ms: 0,
            base_tx_pkts: 0,
            intents: Intents::default(),
            snap: RfdSnapshot::idle(cfg.sf, cfg.bw_hz),
            dirty: true,
        }
    }

    /// Queues the app's requests; they run on the next [`Self::step`].
    pub fn queue_intents(&mut self, selftest: bool, abort: bool, apply: Option<i32>) {
        self.intents.selftest |= selftest;
        self.intents.abort |= abort;
        if apply.is_some() {
            self.intents.apply = apply;
        }
    }

    /// True while the app is open: the caller keeps the radio in continuous RX
    /// so instantaneous RSSI is valid.
    pub fn wants_continuous_rx(&self) -> bool {
        self.open
    }

    /// Per-frame step. Cheap when closed (one comparison).
    #[inline(never)]
    pub fn step(
        &mut self,
        running: bool,
        env: &mut RfdEnv<'_>,
        radio: &mut Option<Sx1262Radio<'_, '_>>,
    ) {
        if running && !self.open {
            self.on_open(env, radio);
        } else if !running && self.open {
            self.on_close(env, radio);
            return;
        }
        if !self.open {
            return;
        }

        let sample = radio.as_mut().and_then(|r| r.take_floor_sample());
        let ok = radio.as_ref().is_some_and(|r| r.floor_err_streak() <= DEAD_STREAK);
        if ok != self.radio_ok {
            self.radio_ok = ok;
            self.dirty = true;
            if !ok {
                self.stop_test(env, true);
            }
        }
        if let Some(s) = sample {
            self.window.push(s);
        }

        if env.screen_asleep && self.test.is_some() {
            // The LCD timed out: stop rather than flash the backlight back on.
            self.stop_test(env, true);
        }
        self.run_intents(env);
        self.tick_test(env, sample);
        self.track_reach(env);

        if self.last_roll.elapsed() >= Duration::from_secs(1) {
            self.last_roll = Instant::now();
            self.window.roll_second();
            self.track_charger(env);
            self.dirty = true;
        }
        if self.dirty {
            self.dirty = false;
            self.refresh(env);
        }
    }

    fn on_open(&mut self, env: &mut RfdEnv<'_>, radio: &mut Option<Sx1262Radio<'_, '_>>) {
        self.open = true;
        self.window.reset();
        self.last_roll = Instant::now();
        self.epoch = Instant::now();
        self.test = None;
        self.noise.clear();
        self.test_state = test_state::IDLE;
        self.charger = ChargerCompare::default();
        self.charging = env.ui.get_battery_charging();
        self.reach_state = 0;
        self.reach_seen_scan = false;
        self.reach = None;
        self.base_defers = env.airtime.lbt_defers();
        self.base_wait_ms = env.airtime.lbt_wait_ms();
        self.base_tx_pkts = env.airtime.tx_pkts();
        self.intents = Intents::default();
        self.radio_ok = radio.is_some();
        if let Some(r) = radio.as_mut() {
            r.set_floor_sample_ms(SAMPLE_MS);
            let _ = r.take_floor_sample();
        }
        self.dirty = true;
        self.refresh(env);
    }

    fn on_close(&mut self, env: &mut RfdEnv<'_>, radio: &mut Option<Sx1262Radio<'_, '_>>) {
        self.stop_test(env, true);
        self.open = false;
        self.intents = Intents::default();
        if let Some(r) = radio.as_mut() {
            r.set_floor_sample_ms(FLOOR_SAMPLE_IDLE_MS);
        }
        // Free the history; the next open starts fresh.
        self.window.reset();
        self.snap = RfdSnapshot::idle(env.cfg.sf, env.cfg.bw_hz);
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis()
    }

    fn run_intents(&mut self, env: &mut RfdEnv<'_>) {
        let intents = core::mem::take(&mut self.intents);
        if intents.abort {
            self.stop_test(env, true);
        }
        if intents.selftest && self.test.is_none() {
            self.start_test(env);
        }
        if let Some(code) = intents.apply {
            self.apply_fix(env, code);
        }
    }

    fn start_test(&mut self, env: &mut RfdEnv<'_>) {
        if !self.radio_ok {
            show_toast(env.ui, "error", "RF Doctor", "Radio not responding");
            return;
        }
        let mut sources = Vec::with_capacity(5);
        if env.brightness > 0 {
            sources.push(Source::Backlight);
        }
        if keyboard::backlight_mode() != BacklightMode::Off {
            sources.push(Source::KbLight);
        }
        if env.ui.get_wifi_on() {
            sources.push(Source::Wifi);
        }
        if env.ui.get_bt_on() {
            sources.push(Source::Bluetooth);
        }
        if env.ui.get_gps_on() && env.gps_power_mode != 0 {
            sources.push(Source::Gps);
        }
        self.noise.clear();
        self.test = Some(SelfNoiseTest::new(&sources, self.now_ms()));
        self.test_state = test_state::RUNNING;
        self.dirty = true;
    }

    /// Ends the test, switching back on whatever it had switched off.
    fn stop_test(&mut self, env: &mut RfdEnv<'_>, aborted: bool) {
        let Some(mut t) = self.test.take() else { return };
        if let Some(restore) = t.abort() {
            switch_source(env, restore);
        }
        self.noise = t.results().to_vec();
        self.test_state = if aborted { test_state::ABORTED } else { test_state::DONE };
        self.dirty = true;
    }

    fn tick_test(&mut self, env: &mut RfdEnv<'_>, sample: Option<i16>) {
        let now = self.now_ms();
        let Some(t) = self.test.as_mut() else { return };
        let before = (t.progress_pct(), t.results().len());
        if let Some(toggle) = t.tick(now, sample) {
            switch_source(env, toggle);
        }
        let finished = t.is_done();
        if before != (t.progress_pct(), t.results().len()) {
            self.noise = t.results().to_vec();
            self.dirty = true;
        }
        if finished {
            self.test = None;
            self.test_state = test_state::DONE;
            self.dirty = true;
        }
    }

    /// A Discover scan that starts and ends while the app is open becomes the
    /// two-way reach result (repeater replies carry how well they heard us).
    fn track_reach(&mut self, env: &RfdEnv<'_>) {
        if env.discover_scanning && !self.reach_seen_scan {
            self.reach_seen_scan = true;
            self.reach_state = 1;
            self.dirty = true;
        } else if !env.discover_scanning && self.reach_seen_scan {
            self.reach_seen_scan = false;
            let samples: Vec<ReachSample> = env
                .discover_results
                .iter()
                .filter(|e| e.role == 1)
                .map(|e| ReachSample {
                    remote_snr_x10: e.remote_snr_db.map(|d| d.saturating_mul(10)),
                    local_snr_x10: i32::from(e.local_snr_x10),
                    local_rssi: i32::from(e.rssi_dbm),
                })
                .collect();
            self.reach = Some(rd::summarize_reach(&samples));
            self.reach_state = 2;
            self.dirty = true;
        }
    }

    /// The charger cannot be switched from software, so the floor is compared
    /// across plug / unplug. History restarts on each change so the floor
    /// reflects one power source only.
    fn track_charger(&mut self, env: &RfdEnv<'_>) {
        let charging = env.ui.get_battery_charging();
        if charging != self.charging {
            self.charging = charging;
            if self.test.is_none() {
                self.window.reset();
            }
            return;
        }
        if self.window.seconds() >= CHARGER_SETTLE_SECS {
            if let Some(f) = self.window.floor_dbm() {
                self.charger.record(charging, f);
            }
        }
    }

    fn region_preset(&self, env: &RfdEnv<'_>) -> Option<metis_mesh_core::meshcore::CommunityPreset> {
        let f = env.gps_fix.filter(|f| f.has_fix)?;
        preset_for_location(f.lat_deg, f.lon_deg)
    }

    #[inline(never)]
    fn refresh(&mut self, env: &RfdEnv<'_>) {
        let cfg = env.cfg;
        let snap = &mut self.snap;
        snap.fill_floor(&self.window, cfg.sf, cfg.bw_hz);
        let defers = env.airtime.lbt_defers().saturating_sub(self.base_defers);
        let wait_ms = env.airtime.lbt_wait_ms().saturating_sub(self.base_wait_ms);
        let tx_pkts = env.airtime.tx_pkts().saturating_sub(self.base_tx_pkts);
        snap.set(key::LBT_DEFERS, defers.min(i32::MAX as u32) as i32);
        snap.set(key::LBT_WAIT_MS, wait_ms.min(i32::MAX as u64) as i32);
        snap.set(key::TEST_STATE, self.test_state);
        let (pct, src) = self.test.as_ref().map_or((0, 0), |t| {
            (i32::from(t.progress_pct()), t.current().map_or(0, |s| s as i32))
        });
        snap.set(key::TEST_PCT, if self.test_state == test_state::DONE { 100 } else { pct });
        snap.set(key::TEST_SOURCE, src);
        snap.set(key::RADIO_OK, i32::from(self.radio_ok));
        snap.set(key::CHARGING, i32::from(self.charging));
        snap.set(key::CHARGER_DELTA, self.charger.delta_db().map_or(NO_VALUE, i32::from));
        snap.set(key::REACH_STATE, self.reach_state);
        snap.set(key::REACH_REPLIES, self.reach.map_or(0, |r| i32::from(r.replies)));
        snap.set(key::REACH_GAP, self.reach.map_or(NO_VALUE, |r| {
            if r.replies == 0 { NO_VALUE } else { r.median_gap_x10 }
        }));
        snap.set_noise(&self.noise);

        // Sources already switched off (e.g. by an applied fix) are no longer findings.
        let still_on: Vec<NoiseResult> = self
            .noise
            .iter()
            .copied()
            .filter(|n| match n.source {
                Source::Wifi => env.ui.get_wifi_on(),
                Source::Bluetooth => env.ui.get_bt_on(),
                Source::Gps => env.ui.get_gps_on(),
                Source::KbLight => keyboard::backlight_mode() != BacklightMode::Off,
                Source::Backlight => true,
            })
            .collect();
        let preset_name = env.ui.get_lora_preset();
        let region_mismatch = env
            .gps_fix
            .filter(|f| f.has_fix)
            .and_then(|f| preset_for_location(f.lat_deg, f.lon_deg))
            .is_some_and(|p| p.name != preset_name.as_str().trim());
        let inputs = Inputs {
            radio_ok: self.radio_ok,
            floor_dbm: self.window.floor_dbm().filter(|_| self.window.seconds() >= MIN_FLOOR_SECS),
            busy_pct: self.window.busy_pct(),
            bw_hz: cfg.bw_hz,
            sf: cfg.sf,
            cr: cfg.cr,
            tx_dbm: cfg.tx_dbm,
            max_tx_dbm: rd::max_tx_dbm(preset_name.as_str(), cfg.freq_hz),
            lbt_defers: defers,
            tx_pkts,
            noise: &still_on,
            charger_delta_db: self.charger.delta_db(),
            reach: self.reach.filter(|_| self.reach_state == 2),
            region_mismatch,
            preset_locked: env.ui.get_lora_preset_locked(),
        };
        let findings = rd::evaluate(&inputs);
        snap.set_findings(findings);
    }

    /// Applies a fix the current findings offer, through the settings
    /// properties (live apply + debounced save in the settings loop).
    #[inline(never)]
    fn apply_fix(&mut self, env: &mut RfdEnv<'_>, code: i32) {
        let ui = env.ui;
        if !self.snap.offers_fix(code) {
            show_toast(ui, "warn", "RF Doctor", "That fix no longer applies");
            return;
        }
        if self.test.is_some() {
            show_toast(ui, "info", "RF Doctor", "Wait for the self-noise test");
            return;
        }
        let Ok(code) = u8::try_from(code) else { return };
        let msg: String = match code {
            fix::TX_MAX => {
                let max = rd::max_tx_dbm(ui.get_lora_preset().as_str(), env.cfg.freq_hz);
                ui.set_tx_dbm_str(SharedString::from(format!("{max}").as_str()));
                format!("TX power {max} dBm")
            }
            fix::WIFI_OFF => {
                ui.set_wifi_on(false);
                String::from("Wi-Fi off")
            }
            fix::BT_OFF => {
                ui.set_bt_on(false);
                String::from("Bluetooth off")
            }
            fix::GPS_OFF => {
                ui.set_gps_power_mode(SharedString::from(
                    metis_mesh_core::settings::gps_power_mode_label(0),
                ));
                ui.set_gps_on(false);
                String::from("GPS off")
            }
            fix::KBLIGHT_OFF => {
                keyboard::set_backlight_mode(BacklightMode::Off);
                ui.set_kb_light_label(SharedString::from(BacklightMode::Off.label()));
                String::from("Keyboard light off")
            }
            fix::CR_4_8 => {
                ui.set_cr_val(SharedString::from("8"));
                String::from("Coding rate 4/8")
            }
            fix::REGION_PRESET => {
                let Some(p) = self.region_preset(env) else {
                    show_toast(ui, "warn", "RF Doctor", "No GPS fix");
                    return;
                };
                ui.set_lora_preset(SharedString::from(p.name));
                ui.set_freq_mhz(SharedString::from(p.freq_mhz));
                ui.set_bw_khz(SharedString::from(p.bw_khz));
                ui.set_sf_val(SharedString::from(p.sf_val));
                ui.set_cr_val(SharedString::from(p.cr_val));
                ui.set_tx_dbm_str(SharedString::from(p.tx_dbm_str));
                ui.set_lora_preset_locked(true);
                ui.set_region_label(SharedString::from(region_label_from_preset(p.name)));
                format!("Preset {}", p.name)
            }
            _ => return,
        };
        show_toast(ui, "success", "Fix applied", &msg);
        // Floor and LBT history were measured under the old settings.
        if matches!(code, fix::REGION_PRESET) {
            self.window.reset();
        }
        self.dirty = true;
    }
}

/// Switches one self-noise source directly (Settings are left untouched).
fn switch_source(env: &mut RfdEnv<'_>, toggle: Toggle) {
    let (src, on) = match toggle {
        Toggle::Off(s) => (s, false),
        Toggle::On(s) => (s, true),
    };
    match src {
        Source::Backlight => (env.set_backlight)(if on { env.brightness.max(1) } else { 0 }),
        Source::KbLight => keyboard::set_force_backlight_off(!on || env.screen_asleep),
        Source::Wifi => crate::wireless::send_cmd(crate::wireless::WirelessCmd::SetWifiEnabled {
            enabled: on,
            saved_ssid: String::from(env.ui.get_wifi_ssid().as_str()),
            saved_passphrase: String::from(env.ui.get_wifi_saved_passphrase().as_str()),
        }),
        Source::Bluetooth => crate::wireless::send_cmd(crate::wireless::WirelessCmd::SetBtEnabled {
            enabled: on,
            companion_ble: env.ui.get_bt_companion_ble(),
            device_name: String::from(env.ui.get_node_name().as_str()),
        }),
        Source::Gps => crate::gps::GPS_POWER_CMD.signal(if on { env.gps_power_mode } else { 0 }),
    }
}
